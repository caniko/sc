mod acoustic;
mod analyze;
mod asusd;
mod controller;
mod display;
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
        Command::Nvidia { command } => nvidia::run(command),
    }
}
