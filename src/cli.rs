use std::path::PathBuf;

use clap::Parser;

/// Keyboard-driven mouse pointer tool for Wayland with multi-monitor support.
///
/// Without options, a session starts on all outputs with the modes from the configuration.
/// Type the label of a tile to select it; Esc cancels and never clicks.
#[derive(Debug, Parser)]
#[command(name = "hintpoint", version, about)]
pub struct Cli {
    /// Path to a TOML configuration file.
    #[arg(short = 'c', long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Override a configuration option (key=value). May be passed multiple times.
    #[arg(short = 'o', long = "option", value_name = "KEY=VALUE")]
    pub overrides: Vec<String>,

    /// Where selection starts: all, cursor, or an output name.
    #[arg(long, value_name = "SCOPE")]
    pub scope: Option<String>,

    /// How the cursor is moved: auto, per-output or layout-absolute.
    #[arg(long, value_name = "STRATEGY")]
    pub warp_strategy: Option<String>,

    /// Select a target and print it instead of moving the pointer or clicking.
    #[arg(long)]
    pub print_only: bool,

    /// Click at the current cursor position and exit. No selection, no overlays.
    #[arg(long)]
    pub click: bool,

    /// Detect selectable regions on screen (spec §5) and feed them to floating mode.
    #[arg(long)]
    pub detect: bool,

    /// Detect clickable buttons (small uniform rectangles on a contrasting background) and
    /// feed them to floating mode.
    #[arg(long)]
    pub detect_buttons: bool,

    /// Detect regions on every output, print them as WxH+X+Y lines, and exit.
    #[arg(long)]
    pub detect_regions: bool,

    /// Hold the button on the first selection and release it on the second (text selection).
    #[arg(short = 'd', long)]
    pub drag: bool,

    /// Check the configuration, the compositor's protocols and the outputs, then exit.
    #[arg(long)]
    pub dry_run: bool,

    /// Print the configuration keys with their defaults and exit.
    #[arg(long)]
    pub help_config: bool,

    /// Log Wayland events and warp verification to stderr.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// List Wayland globals advertised by the compositor and exit.
    #[arg(long)]
    pub list_globals: bool,

    /// List the outputs with their geometry, then exit.
    #[arg(long)]
    pub list_outputs: bool,

    /// Watch for output layout changes for N seconds, then exit.
    #[arg(long, value_name = "SECONDS")]
    pub watch_outputs: Option<u64>,

    /// Run the CPU renderer benchmark and exit.
    #[arg(long)]
    pub bench_render: bool,
}

impl Cli {
    /// The `-o` overrides followed by the dedicated flags, in the order they take effect.
    pub fn overrides(&self) -> Result<Vec<(String, String)>, String> {
        let mut overrides = Vec::new();
        for arg in &self.overrides {
            let (key, value) = arg
                .split_once('=')
                .ok_or_else(|| format!("override '{arg}' must be written key=value"))?;
            overrides.push((key.trim().to_string(), value.trim().to_string()));
        }
        if let Some(scope) = &self.scope {
            overrides.push(("general.start_scope".to_string(), scope.clone()));
        }
        if let Some(strategy) = &self.warp_strategy {
            overrides.push(("general.warp_strategy".to_string(), strategy.clone()));
        }
        if self.verbose {
            overrides.push(("general.debug".to_string(), "true".to_string()));
        }
        Ok(overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn overrides_end_with_the_dedicated_flags() {
        let cli = Cli::try_parse_from([
            "hintpoint",
            "-o",
            "mode_tile.tile_size=300",
            "--scope",
            "cursor",
            "-v",
        ])
        .unwrap();
        assert_eq!(
            cli.overrides().unwrap(),
            vec![
                ("mode_tile.tile_size".to_string(), "300".to_string()),
                ("general.start_scope".to_string(), "cursor".to_string()),
                ("general.debug".to_string(), "true".to_string()),
            ]
        );
        let cli = Cli::try_parse_from(["hintpoint", "-o", "broken"]).unwrap();
        assert!(cli.overrides().is_err());
    }

    #[test]
    fn every_documented_key_and_default_is_valid() {
        for key in crate::config::KEYS {
            let mut cfg =
                crate::config::Config::load(None as Option<&std::path::Path>, &[]).unwrap();
            let result = cfg.apply_override(key.key, key.default);
            assert!(
                result.is_ok(),
                "{} = {:?} is rejected: {:?}",
                key.key,
                key.default,
                result.err()
            );
        }
    }

    #[test]
    fn the_command_line_parses() {
        Cli::command().debug_assert();
    }
}
