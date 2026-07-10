//! TOML configuration loading with a CWD-first, binary-directory-fallback
//! lookup strategy.
//!
//! The public entry point is [`load`]. Tests should call [`load_from`]
//! directly to inject explicit paths and avoid reading an ambient
//! `config.toml` from the real process working directory.

use std::io::ErrorKind;
use std::path::Path;

/// Application-level configuration loaded from a `config.toml` file.
///
/// Unknown keys are silently ignored (serde default — satisfies AC6).
/// `Default` yields all-`None` fields, which acts as the silent built-in
/// default when no config file is found (AC3).
#[derive(Debug, Default, serde::Deserialize)]
pub struct AppConfig {
    pub memory_limit: Option<String>,
    /// Keyboard layout preset. Accepted values: `azerty`, `qwerty`.
    /// Defaults to `azerty` when absent.
    pub keymap: Option<String>,
}

/// Loads configuration from the first `config.toml` found in the standard
/// lookup order: CWD → binary directory → built-in defaults.
///
/// `binary_path` should be `std::env::current_exe().ok().as_deref()`. When it
/// is `None` the binary-directory candidate is skipped.
pub fn load(binary_path: Option<&Path>) -> AppConfig {
    let cwd = std::env::current_dir().unwrap_or_default();
    load_from(&cwd, binary_path)
}

/// The sink carries `[warn]` **and** `[info]` lines, hence `emit` not `warn`.
fn load_from_with<F>(cwd: &Path, binary_path: Option<&Path>, mut emit: F) -> AppConfig
where
    F: FnMut(String),
{
    let bin_dir_config = binary_path.and_then(|p| {
        let resolved = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        resolved.parent().map(|parent| parent.join("config.toml"))
    });
    let candidates = [Some(cwd.join("config.toml")), bin_dir_config];

    for path in candidates.into_iter().flatten() {
        let content = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                emit(format!("[warn] config: {}: {err}", path.display()));
                continue;
            }
        };
        return match toml::from_str::<AppConfig>(&content) {
            Ok(cfg) => {
                emit(format!("[info] config: loaded {}", path.display()));
                cfg
            }
            // Malformed TOML: the intended file exists — warn and default,
            // do NOT route to another candidate.
            Err(err) => {
                emit(format!("[warn] config: {}: {err}", path.display()));
                AppConfig::default()
            }
        };
    }

    AppConfig::default()
}

/// Testable core: resolves config with explicitly injected `cwd` and
/// optional `binary_path`.
///
/// Lookup order (early-return on first successful parse):
/// 1. `cwd/config.toml` (AC1)
/// 2. `parent(canonicalize(binary_path))/config.toml`, skipped when
///    `binary_path` is `None` (AC2)
/// 3. `AppConfig::default()` silently (AC3)
///
/// A candidate that cannot be read for any reason other than `NotFound` emits
/// a warning and falls through to the next candidate. A candidate that exists
/// but contains malformed TOML emits a warning and yields defaults (AC4).
pub(crate) fn load_from(cwd: &Path, binary_path: Option<&Path>) -> AppConfig {
    load_from_with(cwd, binary_path, |msg| eprintln!("{msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_config(dir: &std::path::Path, content: &str) {
        let mut f = std::fs::File::create(dir.join("config.toml")).unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn no_file_returns_defaults() {
        let cfg = load_from(
            std::path::Path::new("/nonexistent/cwd"),
            Some(std::path::Path::new("/nonexistent/bin")),
        );
        assert!(cfg.memory_limit.is_none());
    }

    #[test]
    fn config_loaded_from_cwd() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), r#"memory_limit = "4G""#);
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert_eq!(cfg.memory_limit.as_deref(), Some("4G"));
    }

    #[test]
    fn config_loaded_from_binary_dir() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), r#"memory_limit = "4G""#);
        // bin path does not need to exist; canonicalize() fails → fallback to raw
        // → parent() = dir
        let cfg = load_from(
            std::path::Path::new("/nonexistent/cwd"),
            Some(&dir.path().join("bin")),
        );
        assert_eq!(cfg.memory_limit.as_deref(), Some("4G"));
    }

    #[test]
    fn cwd_takes_priority_over_binary_dir() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        write_config(cwd_dir.path(), r#"memory_limit = "2G""#);
        write_config(bin_dir.path(), r#"memory_limit = "8G""#);
        let cfg = load_from(cwd_dir.path(), Some(&bin_dir.path().join("bin")));
        assert_eq!(cfg.memory_limit.as_deref(), Some("2G"));
    }

    #[test]
    fn malformed_toml_returns_defaults() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "not valid toml !!!");
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert!(cfg.memory_limit.is_none());
    }

    #[test]
    fn malformed_toml_emits_warning() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "not valid toml !!!");
        let mut warnings = Vec::new();

        let cfg = load_from_with(
            dir.path(),
            Some(std::path::Path::new("/nonexistent/bin")),
            |msg| warnings.push(msg),
        );

        assert!(cfg.memory_limit.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("[warn] config:"));
    }

    #[test]
    fn unreadable_cwd_config_falls_through_to_binary_dir() {
        let cwd = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        // A *directory* named config.toml in CWD → read_to_string fails (IsADirectory).
        std::fs::create_dir(cwd.path().join("config.toml")).unwrap();
        write_config(bin.path(), r#"memory_limit = "8G""#);
        let mut warnings = Vec::new();

        let cfg = load_from_with(cwd.path(), Some(&bin.path().join("bin")), |m| {
            warnings.push(m)
        });

        assert_eq!(cfg.memory_limit.as_deref(), Some("8G"));
        // Two messages through the sink: the [warn] for the unreadable CWD
        // candidate, then the [info] for the bin-dir file that won.
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("[warn] config:"));
        assert!(warnings[1].contains("[info] config: loaded"));
    }

    #[test]
    fn no_binary_path_still_loads_from_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        write_config(cwd.path(), r#"memory_limit = "2G""#);
        let cfg = load_from(cwd.path(), None);
        assert_eq!(cfg.memory_limit.as_deref(), Some("2G"));
    }

    #[test]
    fn unknown_key_ignored() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "unknown_key = 42\nmemory_limit = \"2G\"");
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert_eq!(cfg.memory_limit.as_deref(), Some("2G"));
    }

    #[test]
    fn keymap_azerty_deserializes() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), r#"keymap = "azerty""#);
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert_eq!(cfg.keymap.as_deref(), Some("azerty"));
    }

    #[test]
    fn keymap_qwerty_deserializes() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), r#"keymap = "qwerty""#);
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert_eq!(cfg.keymap.as_deref(), Some("qwerty"));
    }

    #[test]
    fn keymap_absent_is_none() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), r#"memory_limit = "2G""#);
        let cfg = load_from(dir.path(), Some(std::path::Path::new("/nonexistent/bin")));
        assert!(cfg.keymap.is_none());
    }
}
