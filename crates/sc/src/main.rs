mod acoustic;
mod analyze;
mod asusd;
mod controller;
mod display;
mod intel_dg2;
mod ipc_server;
mod nvidia;
mod observe;
mod process;
mod thermal;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "sc", about = "SmartCool — intelligent fan control daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Observe raw microphone levels or analyze an acoustic benchmark report
    Acoustic {
        #[command(subcommand)]
        command: acoustic::Command,
    },
    /// Record read-only hwmon temperatures, fan PWMs/RPMs, and load as JSONL
    Observe(observe::ObserveArgs),
    /// Analyze hwmon traces, thinkfan journals, and simulate candidate configs
    Analyze(analyze::AnalyzeArgs),
    /// Run the fan control daemon
    Daemon {
        /// Path to configuration file (Pkl format)
        #[arg(short, long, default_value = "/etc/smartcool/config.pkl")]
        config: PathBuf,
    },
    /// Query current sensor and fan status
    Status,
    /// Show thermal integral data
    Tuning,
    /// Validate a configuration file
    Config {
        /// Path to configuration file to validate
        #[arg(long)]
        validate: PathBuf,
    },
    /// Inspect or manage firmware fan curves through asusd
    Asusd {
        #[command(subcommand)]
        command: asusd::Command,
    },
    /// Inspect or supervise a board-qualified i915 DG2 fan table
    IntelDg2 {
        #[command(subcommand)]
        command: intel_dg2::Command,
    },
    /// Inspect or identify NVIDIA GPU fans through NVML
    Nvidia {
        #[command(subcommand)]
        command: nvidia::Command,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Acoustic { command } => acoustic::run(command),
        Command::Observe(args) => observe::run(args),
        Command::Analyze(args) => analyze::run(args),
        Command::Daemon {
            config: config_path,
        } => controller::run_daemon(&config_path),
        Command::Status => {
            let response = sc_core::ipc::query(sc_core::ipc::Request::Status)?;
            display::print_status(&response);
            Ok(())
        }
        Command::Tuning => {
            let response = sc_core::ipc::query(sc_core::ipc::Request::Tuning)?;
            display::print_tuning(&response);
            Ok(())
        }
        Command::Config { validate } => {
            let cfg = sc_core::config::load(&validate)?;
            println!(
                "Configuration valid: {} sensors, {} fans, {} nvidia devices",
                cfg.sensors.len(),
                cfg.fans.len(),
                cfg.nvidia.len()
            );
            Ok(())
        }
        Command::Asusd { command } => asusd::run(command),
        Command::IntelDg2 { command } => intel_dg2::run(command, acoustic::interrupt),
        Command::Nvidia { command } => nvidia::run(command),
    }
}

#[cfg(test)]
mod intel_dg2_cli {
    use super::*;

    #[test]
    fn service_and_attended_commands_require_a_target() {
        for action in ["status", "validate", "apply", "stock", "supervise"] {
            let args = ["sc", "intel-dg2", action];
            assert!(Cli::try_parse_from(args).is_err());
            let command = args
                .into_iter()
                .chain(["--config", "/etc/smartcool/intel-dg2.pkl"]);
            assert!(Cli::try_parse_from(command.clone()).is_ok());
            assert!(Cli::try_parse_from(command.clone().chain(["--json"])).is_ok());
            assert_eq!(
                Cli::try_parse_from(command.chain(["--offline"])).is_ok(),
                action == "validate"
            );
        }
    }
}
