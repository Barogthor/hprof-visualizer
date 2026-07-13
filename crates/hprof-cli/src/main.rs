//! Binary entry point, CLI argument parsing, and
//! frontend selection.
//!
//! After argument parsing the binary opens the hprof
//! file with a live progress bar, then launches the TUI.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use hprof_api::ParseProgressObserver;
use hprof_engine::EngineMetrics;
use hprof_tui::keymap::KeymapPreset;
use indicatif::MultiProgress;

mod config;
mod progress;
mod splash;

/// Visualize Java hprof heap dumps in the terminal.
#[derive(Parser, Debug)]
#[command(name = "hprof-visualizer", version)]
struct Cli {
    /// Path to the .hprof heap dump file.
    file: PathBuf,

    /// Memory budget override (e.g. "8G", "512M").
    ///
    /// Binary units: 1G = 1024^3. Supported suffixes:
    /// K, M, G, T (case-insensitive). Without this flag
    /// the budget is auto-calculated as 50% of total RAM.
    #[arg(long = "memory-limit")]
    memory_limit: Option<String>,

    /// Keyboard layout preset. Accepted values: `azerty`, `qwerty`.
    /// Overrides the `keymap` setting in config.toml.
    #[arg(long = "keymap")]
    keymap: Option<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr().lock(), "{err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), CliError> {
    #[cfg(feature = "dev-profiling")]
    let _guard = init_profiling();

    let cli = Cli::parse();
    splash::print_splash();

    let app_config = config::load(std::env::current_exe().ok().as_deref());

    // Validate cheap inputs (keymap, budget) before the expensive dump load.
    let keymap = resolve_keymap_preset(&cli, &app_config)?;
    let budget_bytes = resolve_budget(&cli, &app_config)?;

    let engine = load_engine(&cli.file, budget_bytes)?;

    // Snapshot before `run_tui` takes ownership of the engine. The recap prints
    // whether or not the TUI succeeded — a crash is exactly when the scrollback
    // trace matters, and the terminal has already been restored by then.
    let load_warnings: Vec<String> = engine.warnings().to_vec();

    let tui_result = hprof_tui::run_tui(engine, cli.file.display().to_string(), keymap.build());

    if !load_warnings.is_empty() {
        eprintln!("{} warning(s) during load:", load_warnings.len());
        for w in &load_warnings {
            eprintln!("  [load] {w}");
        }
    }
    tui_result.map_err(CliError::TuiFailed)
}

/// Initializes `tracing-chrome` + rolling file logging for the `dev-profiling`
/// feature.
///
/// Artifacts are written under `{temp_dir}/hprof-visualizer/` rather than the
/// current working directory. Returns the [`tracing_chrome::FlushGuard`] that
/// must be held for the process lifetime, otherwise the trace file is
/// truncated on drop.
#[cfg(feature = "dev-profiling")]
fn init_profiling() -> tracing_chrome::FlushGuard {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{EnvFilter, fmt};

    let base = std::env::temp_dir().join("hprof-visualizer");
    let logs = base.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let trace_path = base.join("trace.json");

    let (chrome_layer, guard) = tracing_chrome::ChromeLayerBuilder::new()
        .file(trace_path.to_string_lossy().into_owned())
        .build();
    let file_appender = tracing_appender::rolling::never(&logs, "hprof-debug.log");
    let file_layer = fmt::layer()
        .with_writer(file_appender)
        .with_ansi(false)
        .with_target(true);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("debug"));
    tracing_subscriber::registry()
        .with(filter)
        .with(chrome_layer)
        .with(file_layer)
        .init();
    tracing::debug!("profiling artifacts under {}", base.display());
    guard
}

/// Resolves the keymap preset applying source-aware policy: an invalid CLI flag
/// aborts; an invalid config value warns and falls back to `azerty`; absence of
/// both yields `azerty`.
///
/// Warnings are written to stderr. See [`resolve_keymap_preset_with`] for a
/// version taking an injectable warning sink.
fn resolve_keymap_preset(cli: &Cli, config: &config::AppConfig) -> Result<KeymapPreset, CliError> {
    resolve_keymap_preset_with(cli, config, |m| eprintln!("{m}"))
}

/// [`resolve_keymap_preset`] with an injectable warning sink.
///
/// `warn` receives one `String` per non-fatal diagnostic (currently only the
/// invalid-config-value fallback).
fn resolve_keymap_preset_with<F: FnMut(String)>(
    cli: &Cli,
    config: &config::AppConfig,
    mut warn: F,
) -> Result<KeymapPreset, CliError> {
    if let Some(k) = cli.keymap.as_deref() {
        return k
            .parse::<KeymapPreset>()
            .map_err(|e| CliError::InvalidKeymap(format!("--keymap: {e}")));
    }
    if let Some(k) = config.keymap.as_deref() {
        return match k.parse::<KeymapPreset>() {
            Ok(preset) => Ok(preset),
            Err(e) => {
                warn(format!(
                    "[warn] config file keymap: {e}; falling back to azerty"
                ));
                Ok(KeymapPreset::default())
            }
        };
    }
    Ok(KeymapPreset::default())
}

/// Minimum accepted memory budget. Below this the parser thrashes evicting
/// immediately; reject at the boundary rather than pass a degenerate value.
const MIN_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

/// Resolves the effective memory budget in bytes from CLI > config > none.
///
/// Returns `Ok(None)` when neither source sets a limit (engine auto-calculates).
/// On a parse error the message names the source (`--memory-limit` vs
/// `config file memory_limit`). Values below [`MIN_BUDGET_BYTES`] are rejected.
fn resolve_budget(cli: &Cli, config: &config::AppConfig) -> Result<Option<u64>, CliError> {
    let (val, source) = match (cli.memory_limit.as_deref(), config.memory_limit.as_deref()) {
        (Some(v), _) => (v, "--memory-limit"),
        (None, Some(v)) => (v, "config file memory_limit"),
        (None, None) => return Ok(None),
    };
    let bytes = parse_memory_size(val)
        .map_err(|e| CliError::InvalidMemoryLimit(format!("{source}: {e}")))?;
    if bytes < MIN_BUDGET_BYTES {
        return Err(CliError::InvalidMemoryLimit(format!(
            "{source}: minimum is 64M, got {val}"
        )));
    }
    Ok(Some(bytes))
}

/// Opens the heap dump with a live progress bar and returns the ready engine.
///
/// `budget_bytes` of `None` lets the engine auto-calculate its memory budget.
fn load_engine(path: &Path, budget_bytes: Option<u64>) -> Result<hprof_engine::Engine, CliError> {
    let file_len = std::fs::metadata(path)
        .map_err(|source| CliError::MetadataFailed {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    let mp = MultiProgress::new();
    let mut observer = progress::CliProgressObserver::new(&mp, file_len);
    let config = hprof_engine::EngineConfig {
        budget_bytes,
        ..Default::default()
    };
    let engine = hprof_engine::Engine::from_file_with_progress(
        path,
        &config,
        &mut observer as &mut dyn ParseProgressObserver,
    )
    .map_err(|source| CliError::OpenFailed {
        path: path.to_path_buf(),
        source,
    })?;
    observer.finish();
    Ok(engine)
}

/// Parses a human-readable memory size string into bytes.
///
/// Supports suffixes `K`, `M`, `G`, `T` (case-insensitive,
/// binary: 1G = 1024^3). A plain number is treated as bytes.
///
/// Uses `checked_mul` for overflow safety.
fn parse_memory_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty memory size".to_string());
    }
    let (num_str, multiplier) = match s.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&s[..s.len() - 1], 1024u64),
        Some(b'm' | b'M') => (&s[..s.len() - 1], 1024u64 * 1024),
        Some(b'g' | b'G') => (&s[..s.len() - 1], 1024u64 * 1024 * 1024),
        Some(b't' | b'T') => (&s[..s.len() - 1], 1024u64.pow(4)),
        _ => (s, 1u64),
    };
    let num: u64 = num_str
        .trim()
        .parse()
        .map_err(|e| format!("invalid number: {e}"))?;
    num.checked_mul(multiplier)
        .ok_or_else(|| format!("overflow: {s}"))
}

/// Fatal errors surfaced by [`run`] and rendered to stderr by [`main`].
#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("invalid memory limit: {0}")]
    InvalidMemoryLimit(String),
    #[error("invalid keymap: {0}")]
    InvalidKeymap(String),
    #[error("failed to read file metadata for '{path}': {source}")]
    MetadataFailed {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to open heap dump '{path}': {source}")]
    OpenFailed {
        path: PathBuf,
        source: hprof_engine::HprofError,
    },
    #[error("TUI error: {0}")]
    TuiFailed(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_memory_size tests ---

    #[test]
    fn parse_memory_size_kilobytes() {
        assert_eq!(parse_memory_size("100K").unwrap(), 102_400);
        assert_eq!(parse_memory_size("100k").unwrap(), 102_400);
    }

    #[test]
    fn parse_memory_size_megabytes() {
        assert_eq!(parse_memory_size("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_memory_size("512m").unwrap(), 512 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_gigabytes() {
        assert_eq!(parse_memory_size("8G").unwrap(), 8 * 1024 * 1024 * 1024);
        assert_eq!(parse_memory_size("8g").unwrap(), 8 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_memory_size_terabytes() {
        assert_eq!(parse_memory_size("1T").unwrap(), 1024u64.pow(4));
    }

    #[test]
    fn parse_memory_size_plain_bytes() {
        assert_eq!(parse_memory_size("1048576").unwrap(), 1_048_576);
    }

    #[test]
    fn parse_memory_size_empty_is_error() {
        assert!(parse_memory_size("").is_err());
    }

    #[test]
    fn parse_memory_size_invalid_is_error() {
        assert!(parse_memory_size("abc").is_err());
        assert!(parse_memory_size("G").is_err());
    }

    #[test]
    fn parse_memory_size_overflow_is_error() {
        assert!(parse_memory_size("99999999999999T").is_err());
    }

    #[test]
    fn parse_memory_size_zero() {
        assert_eq!(parse_memory_size("0").unwrap(), 0);
        assert_eq!(parse_memory_size("0G").unwrap(), 0);
    }

    // --- Cli::try_parse_from tests ---

    #[test]
    fn cli_parse_file_only() {
        let cli = Cli::try_parse_from(["hprof-visualizer", "heap.hprof"]).unwrap();
        assert_eq!(cli.file, PathBuf::from("heap.hprof"));
        assert!(cli.memory_limit.is_none());
        assert!(cli.keymap.is_none());
    }

    #[test]
    fn cli_parse_with_memory_limit() {
        let cli = Cli::try_parse_from(["hprof-visualizer", "--memory-limit", "8G", "heap.hprof"])
            .unwrap();
        assert_eq!(cli.file, PathBuf::from("heap.hprof"));
        assert_eq!(cli.memory_limit.as_deref(), Some("8G"));
    }

    #[test]
    fn cli_parse_missing_file_is_error() {
        assert!(Cli::try_parse_from(["hprof-visualizer"]).is_err());
    }

    #[test]
    fn cli_version_flag_recognized() {
        let err = Cli::try_parse_from(["hprof-visualizer", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn cli_parse_extra_positional_is_error() {
        assert!(Cli::try_parse_from(["hprof-visualizer", "a.hprof", "b.hprof",]).is_err());
    }

    // --- CLI / config precedence tests (AC5) ---

    fn cli_from(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    fn cfg_with(memory_limit: Option<&str>, keymap: Option<&str>) -> config::AppConfig {
        config::AppConfig {
            memory_limit: memory_limit.map(str::to_string),
            keymap: keymap.map(str::to_string),
        }
    }

    #[test]
    fn resolve_budget_cli_overrides_config() {
        let cli = cli_from(["hprof-visualizer", "--memory-limit", "8G", "h.hprof"].as_ref());
        let cfg = cfg_with(Some("4G"), None);
        assert_eq!(
            resolve_budget(&cli, &cfg).unwrap(),
            Some(8 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn resolve_budget_uses_config_when_cli_absent() {
        let cli = cli_from(["hprof-visualizer", "h.hprof"].as_ref());
        let cfg = cfg_with(Some("4G"), None);
        assert_eq!(
            resolve_budget(&cli, &cfg).unwrap(),
            Some(4 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn resolve_budget_none_when_both_absent() {
        let cli = cli_from(["hprof-visualizer", "h.hprof"].as_ref());
        let cfg = cfg_with(None, None);
        assert_eq!(resolve_budget(&cli, &cfg).unwrap(), None);
    }

    #[test]
    fn resolve_budget_bad_config_value_names_source() {
        let cli = cli_from(["hprof-visualizer", "h.hprof"].as_ref());
        let cfg = cfg_with(Some("not-a-size"), None);
        let err = resolve_budget(&cli, &cfg).unwrap_err().to_string();
        assert!(err.contains("config file memory_limit"), "got: {err}");
    }

    #[test]
    fn resolve_budget_rejects_below_floor() {
        let cli = cli_from(["hprof-visualizer", "--memory-limit", "1K", "h.hprof"].as_ref());
        let cfg = cfg_with(None, None);
        let err = resolve_budget(&cli, &cfg).unwrap_err().to_string();
        assert!(err.contains("minimum is 64M"), "got: {err}");
    }

    #[test]
    fn resolve_budget_zero_rejected() {
        let cli = cli_from(["hprof-visualizer", "--memory-limit", "0", "h.hprof"].as_ref());
        let cfg = cfg_with(None, None);
        assert!(resolve_budget(&cli, &cfg).is_err());
    }

    #[test]
    fn resolve_budget_accepts_floor_exactly() {
        let cli = cli_from(["hprof-visualizer", "--memory-limit", "64M", "h.hprof"].as_ref());
        let cfg = cfg_with(None, None);
        assert_eq!(resolve_budget(&cli, &cfg).unwrap(), Some(64 * 1024 * 1024));
    }

    #[test]
    fn cli_parse_with_keymap_flag() {
        let cli =
            Cli::try_parse_from(["hprof-visualizer", "--keymap", "qwerty", "heap.hprof"]).unwrap();
        assert_eq!(cli.keymap.as_deref(), Some("qwerty"));
    }

    #[test]
    fn cli_keymap_azerty_parses_to_preset() {
        "azerty"
            .parse::<KeymapPreset>()
            .expect("azerty must be a valid preset");
    }

    #[test]
    fn cli_keymap_bogus_is_rejected() {
        assert!("bogus".parse::<KeymapPreset>().is_err());
    }

    #[test]
    fn resolve_keymap_cli_overrides_config() {
        let cli = cli_from(["hprof-visualizer", "--keymap", "qwerty", "h.hprof"].as_ref());
        let cfg = cfg_with(None, Some("azerty"));
        assert_eq!(
            resolve_keymap_preset(&cli, &cfg).unwrap(),
            KeymapPreset::Qwerty
        );
    }

    #[test]
    fn resolve_keymap_config_used_when_cli_absent() {
        let cli = cli_from(["hprof-visualizer", "h.hprof"].as_ref());
        let cfg = cfg_with(None, Some("qwerty"));
        assert_eq!(
            resolve_keymap_preset(&cli, &cfg).unwrap(),
            KeymapPreset::Qwerty
        );
    }

    #[test]
    fn resolve_keymap_defaults_to_azerty() {
        let cli = cli_from(["hprof-visualizer", "h.hprof"].as_ref());
        let cfg = cfg_with(None, None);
        assert_eq!(
            resolve_keymap_preset(&cli, &cfg).unwrap(),
            KeymapPreset::Azerty
        );
    }

    // --- keymap source policy matrix (CLI-06) ---

    fn resolve_keymap_collecting(
        cli_kmap: Option<&str>,
        cfg_kmap: Option<&str>,
    ) -> (Result<KeymapPreset, CliError>, Vec<String>) {
        let mut args = vec!["hprof-visualizer"];
        if let Some(k) = cli_kmap {
            args.push("--keymap");
            args.push(k);
        }
        args.push("h.hprof");
        let cli = cli_from(&args);
        let cfg = cfg_with(None, cfg_kmap);
        let mut warns = Vec::new();
        let res = resolve_keymap_preset_with(&cli, &cfg, |m| warns.push(m));
        (res, warns)
    }

    #[test]
    fn keymap_cli_invalid_aborts_naming_source() {
        let (res, warns) = resolve_keymap_collecting(Some("querty"), None);
        let err = res.unwrap_err().to_string();
        assert!(err.contains("--keymap"), "got: {err}");
        assert!(warns.is_empty());
    }

    #[test]
    fn keymap_config_invalid_warns_and_defaults() {
        let (res, warns) = resolve_keymap_collecting(None, Some("querty"));
        assert_eq!(res.unwrap(), KeymapPreset::Azerty);
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("config file keymap"), "got: {}", warns[0]);
    }

    #[test]
    fn keymap_cli_valid_overrides_invalid_config() {
        let (res, warns) = resolve_keymap_collecting(Some("qwerty"), Some("querty"));
        assert_eq!(res.unwrap(), KeymapPreset::Qwerty);
        assert!(warns.is_empty());
    }

    #[test]
    fn keymap_config_valid_used_when_cli_absent() {
        let (res, warns) = resolve_keymap_collecting(None, Some("qwerty"));
        assert_eq!(res.unwrap(), KeymapPreset::Qwerty);
        assert!(warns.is_empty());
    }

    #[test]
    fn keymap_both_absent_defaults_silently() {
        let (res, warns) = resolve_keymap_collecting(None, None);
        assert_eq!(res.unwrap(), KeymapPreset::Azerty);
        assert!(warns.is_empty());
    }

    #[test]
    fn keymap_cli_valid_alone_wins_silently() {
        let (res, warns) = resolve_keymap_collecting(Some("qwerty"), None);
        assert_eq!(res.unwrap(), KeymapPreset::Qwerty);
        assert!(warns.is_empty());
    }

    /// A valid config value must NOT rescue an invalid CLI flag: the user's
    /// typo has to surface, not be silently overridden by the file.
    #[test]
    fn keymap_cli_invalid_not_rescued_by_valid_config() {
        let (res, warns) = resolve_keymap_collecting(Some("querty"), Some("qwerty"));
        let err = res.unwrap_err().to_string();
        assert!(err.contains("--keymap"), "got: {err}");
        assert!(warns.is_empty());
    }

    #[test]
    fn keymap_both_invalid_aborts_on_cli() {
        let (res, warns) = resolve_keymap_collecting(Some("querty"), Some("azrty"));
        let err = res.unwrap_err().to_string();
        assert!(err.contains("--keymap"), "got: {err}");
        // The config value is never reached, so it must not warn.
        assert!(warns.is_empty());
    }

    #[test]
    fn cli_memory_limit_wires_to_engine_config_budget() {
        // AC2: --memory-limit 8G → EngineConfig budget = 8 GiB
        let cli = Cli::try_parse_from(["hprof-visualizer", "--memory-limit", "8G", "heap.hprof"])
            .unwrap();
        let budget_bytes = cli
            .memory_limit
            .as_deref()
            .map(parse_memory_size)
            .transpose()
            .unwrap();
        let config = hprof_engine::EngineConfig {
            budget_bytes,
            ..Default::default()
        };
        assert_eq!(config.effective_budget().0, 8 * 1024 * 1024 * 1024);
    }
}
