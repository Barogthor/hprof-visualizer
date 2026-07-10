//! Binary entry point, CLI argument parsing, and
//! frontend selection.
//!
//! After argument parsing the binary opens the hprof
//! file with a live progress bar, then launches the TUI.

use std::fmt;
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
#[command(name = "hprof-visualizer")]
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

    let binary_path = std::env::current_exe().unwrap_or_default();
    let app_config = config::load(&binary_path);

    // Validate cheap inputs (keymap, budget) before the expensive dump load.
    let keymap = resolve_keymap_preset(&cli, &app_config)?;
    let budget_bytes = resolve_budget(&cli, &app_config)?;

    let engine = load_engine(&cli.file, budget_bytes)?;

    for w in engine.warnings() {
        eprintln!("[warn] {w}");
    }

    hprof_tui::run_tui(engine, cli.file.display().to_string(), keymap.build())
        .map_err(CliError::TuiFailed)
}

/// Initializes `tracing-chrome` + rolling file logging for the `dev-profiling`
/// feature.
///
/// Returns the [`tracing_chrome::FlushGuard`] that must be held for the
/// process lifetime, otherwise the trace file is truncated on drop.
#[cfg(feature = "dev-profiling")]
fn init_profiling() -> tracing_chrome::FlushGuard {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{EnvFilter, fmt};

    let (chrome_layer, guard) = tracing_chrome::ChromeLayerBuilder::new()
        .file("trace.json")
        .build();
    let file_appender = tracing_appender::rolling::never(".", "logs/hprof-debug.log");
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
    tracing::debug!("=== hprof-debug logging active ===");
    guard
}

/// Resolves the effective keymap preset using CLI > config > default (`azerty`).
///
/// Returns `Err(CliError::InvalidKeymap)` if the chosen name is not a valid preset.
fn resolve_keymap_preset(cli: &Cli, config: &config::AppConfig) -> Result<KeymapPreset, CliError> {
    let name = cli
        .keymap
        .as_deref()
        .or(config.keymap.as_deref())
        .unwrap_or("azerty");
    name.parse::<KeymapPreset>()
        .map_err(CliError::InvalidKeymap)
}

/// Resolves the effective memory budget in bytes from CLI > config > none.
///
/// Returns `Ok(None)` when neither source sets a limit (engine auto-calculates).
/// On a parse error the message names the source (`--memory-limit` vs
/// `config file memory_limit`).
fn resolve_budget(cli: &Cli, config: &config::AppConfig) -> Result<Option<u64>, CliError> {
    let (val, source) = match (cli.memory_limit.as_deref(), config.memory_limit.as_deref()) {
        (Some(v), _) => (v, "--memory-limit"),
        (None, Some(v)) => (v, "config file memory_limit"),
        (None, None) => return Ok(None),
    };
    let bytes = parse_memory_size(val)
        .map_err(|e| CliError::InvalidMemoryLimit(format!("{source}: {e}")))?;
    Ok(Some(bytes))
}

/// Opens the heap dump with a live progress bar and returns the ready engine.
///
/// `budget_bytes` of `None` lets the engine auto-calculate its memory budget.
fn load_engine(path: &Path, budget_bytes: Option<u64>) -> Result<hprof_engine::Engine, CliError> {
    let file_len = std::fs::metadata(path)
        .map_err(CliError::MetadataFailed)?
        .len();
    let mp = MultiProgress::new();
    let mut observer = progress::CliProgressObserver::new(&mp, file_len);
    let config = hprof_engine::EngineConfig { budget_bytes };
    let engine = hprof_engine::Engine::from_file_with_progress(
        path,
        &config,
        &mut observer as &mut dyn ParseProgressObserver,
    )
    .map_err(CliError::OpenFailed)?;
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

#[derive(Debug)]
enum CliError {
    InvalidMemoryLimit(String),
    InvalidKeymap(String),
    MetadataFailed(std::io::Error),
    OpenFailed(hprof_engine::HprofError),
    TuiFailed(std::io::Error),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMemoryLimit(msg) => {
                write!(f, "invalid memory limit: {msg}")
            }
            Self::InvalidKeymap(msg) => {
                write!(f, "invalid keymap: {msg}")
            }
            Self::MetadataFailed(err) => {
                write!(f, "failed to read file metadata: {err}")
            }
            Self::OpenFailed(err) => {
                write!(f, "failed to open heap dump: {err}")
            }
            Self::TuiFailed(err) => {
                write!(f, "TUI error: {err}")
            }
        }
    }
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
        let config = hprof_engine::EngineConfig { budget_bytes };
        assert_eq!(config.effective_budget(), 8 * 1024 * 1024 * 1024);
    }
}
