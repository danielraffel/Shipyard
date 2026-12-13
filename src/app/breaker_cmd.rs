use clap::{Args, Subcommand, ValueEnum};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub(crate) enum BreakerCommand {
    Check(BreakerCheckArgs),
    List,
    Clear(BreakerClearArgs),
}
#[derive(Debug, Args)]
pub(crate) struct BreakerCheckArgs {
    #[arg(long)]
    pub alerts: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = BreakerMode::Shadow)]
    pub mode: BreakerMode,
    #[arg(long, default_value = "repeated action signature")]
    pub reason: String,
}
#[derive(Debug, Args)]
pub(crate) struct BreakerClearArgs {
    pub signature: String,
    #[arg(long, default_value = "")]
    pub scope: String,
    #[arg(long)]
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum BreakerMode {
    Shadow,
    Enforce,
}

pub(crate) fn command(
    command: BreakerCommand,
    state_root: &Path,
    json: bool,
    out: &mut impl Write,
) -> Result<u8, String> {
    match command {
        BreakerCommand::Check(args) => {
            let alerts = args
                .alerts
                .unwrap_or_else(|| state_root.join(crate::breaker::DEFAULT_ALERTS_FILE));
            let rows = crate::breaker::parse_alerts(&alerts)?;
            let mode = match args.mode {
                BreakerMode::Shadow => crate::breaker::Mode::Shadow,
                BreakerMode::Enforce => crate::breaker::Mode::Enforce,
            };
            let states = crate::breaker::evaluate(&rows, chrono::Utc::now(), mode, &args.reason);
            crate::breaker::persist(state_root, &states)?;
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&states).map_err(|e| e.to_string())?
                )
                .map_err(|e| e.to_string())?;
            } else {
                for s in &states {
                    writeln!(
                        out,
                        "{} scope={} count_24h={} count_7d={} prs={} mode={}",
                        s.signature, s.scope, s.count_24h, s.count_7d, s.unrelated_prs, s.mode
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            Ok(
                if states.is_empty() || matches!(mode, crate::breaker::Mode::Shadow) {
                    0
                } else {
                    3
                },
            )
        }
        BreakerCommand::List => {
            let states = crate::breaker::list(state_root)?;
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&states).map_err(|e| e.to_string())?
                )
                .map_err(|e| e.to_string())?;
            } else {
                for s in states {
                    writeln!(out, "{} scope={} mode={}", s.signature, s.scope, s.mode)
                        .map_err(|e| e.to_string())?;
                }
            }
            Ok(0)
        }
        BreakerCommand::Clear(args) => {
            let removed = crate::breaker::clear(state_root, &args.signature, &args.scope)?;
            if !removed {
                return Err(format!(
                    "breaker not open for signature '{}' scope '{}'",
                    args.signature, args.scope
                ));
            }
            writeln!(out, "cleared {}", args.signature).map_err(|e| e.to_string())?;
            Ok(0)
        }
    }
}
