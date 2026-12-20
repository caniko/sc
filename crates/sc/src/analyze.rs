//! Post-hoc trace, `thinkfan` journal, and counterfactual policy analyzer (`sc analyze`).

use anyhow::{ensure, Context, Result};
use clap::Args;
use sc_core::analysis::{
    analyze_thinkfan_journal, analyze_trace, simulate_config, AnalysisOptions, SimulationReport,
    ThinkfanJournalReport, TraceReport,
};
use sc_core::trace::read_trace;
use serde::Serialize;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct AnalyzeArgs {
    /// JSONL trace recorded by `sc observe`
    #[arg(long)]
    pub trace: Option<PathBuf>,

    /// `journalctl -u thinkfan.service -o short-unix` export to audit
    #[arg(long)]
    pub thinkfan_journal: Option<PathBuf>,

    /// Candidate SmartCool Pkl config(s) to simulate against `--trace` (repeatable)
    #[arg(long = "config")]
    pub configs: Vec<PathBuf>,

    /// Maximum PWM counted as quiet
    #[arg(long, default_value_t = 100)]
    pub quiet_pwm_threshold: u8,

    /// Minimum PWM counted as loud
    #[arg(long, default_value_t = 160)]
    pub loud_pwm_threshold: u8,

    /// CPU excursion / ramp-lag temperature threshold in °C
    #[arg(long, default_value_t = 80.0)]
    pub spike_threshold_c: f64,

    /// Uniform °C offset added to simulated sensor temperatures (thermal-soak sensitivity)
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    pub temp_offset_c: f64,

    /// Emit machine-readable JSON instead of tables
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
struct CombinedReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    trace: Option<TraceReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    simulations: Vec<SimulationReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinkfan_journal: Option<ThinkfanJournalReport>,
}

pub fn run(args: AnalyzeArgs) -> Result<()> {
    ensure!(
        args.trace.is_some() || args.thinkfan_journal.is_some(),
        "provide at least one of --trace or --thinkfan-journal"
    );
    ensure!(
        args.configs.is_empty() || args.trace.is_some(),
        "--config simulation requires --trace"
    );

    let opts = AnalysisOptions {
        quiet_pwm_threshold: args.quiet_pwm_threshold,
        loud_pwm_threshold: args.loud_pwm_threshold,
        spike_threshold_c: args.spike_threshold_c,
        temp_offset_c: args.temp_offset_c,
        ..AnalysisOptions::default()
    };

    let mut trace_report: Option<TraceReport> = None;
    let mut simulations: Vec<SimulationReport> = Vec::new();

    if let Some(trace_path) = &args.trace {
        let file = File::open(trace_path)
            .with_context(|| format!("failed to open trace {}", trace_path.display()))?;
        let (header, samples) = read_trace(BufReader::new(file))?;
        trace_report = Some(analyze_trace(header.as_ref(), &samples, &opts)?);

        for cfg_path in &args.configs {
            let cfg = sc_core::config::load(cfg_path).with_context(|| {
                format!("failed to load candidate config {}", cfg_path.display())
            })?;
            let label = cfg_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| cfg_path.display().to_string());
            simulations.push(simulate_config(
                label,
                header.as_ref(),
                &samples,
                &cfg,
                &opts,
            )?);
        }
    }

    let thinkfan_journal = match &args.thinkfan_journal {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read thinkfan journal {}", path.display()))?;
            Some(analyze_thinkfan_journal(&text)?)
        }
        None => None,
    };

    let combined = CombinedReport {
        trace: trace_report,
        simulations,
        thinkfan_journal,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&combined)?);
        return Ok(());
    }

    print_human(&combined, &opts);
    Ok(())
}

fn print_human(report: &CombinedReport, opts: &AnalysisOptions) {
    if let Some(t) = &report.trace {
        println!(
            "=== Trace Analysis ({} samples, {:.1}s) ===",
            t.sample_count, t.duration_s
        );
        println!(
            "  {:<18} {:>5} {:>5} {:>5} {:>5} {:>5} {:>7} {:>7} {:>8}",
            "Sensor", "Min", "p50", "p95", "p99", "Max", "Jit95", "JitMax", "Bursts<=60s"
        );
        for s in &t.sensors {
            println!(
                "  {:<18} {:>5.1} {:>5.1} {:>5.1} {:>5.1} {:>5.1} {:>7.2} {:>7.2} {:>4}/{:<4}",
                s.name,
                s.min_c,
                s.p50_c,
                s.p95_c,
                s.p99_c,
                s.max_c,
                s.step_jitter_p95_c,
                s.step_jitter_max_c,
                s.excursion_buckets.le_60s(),
                s.excursion_count
            );
        }

        if !t.thermal_mass_pairs.is_empty() {
            println!("\nDie vs Thermal-Mass Pairs:");
            println!(
                "  {:<16} {:<18} {:>8} {:>10} {:>10}",
                "Fast", "Slow", "Pearson", "Mean dT", "p95 dT"
            );
            for p in &t.thermal_mass_pairs {
                println!(
                    "  {:<16} {:<18} {:>+8.2} {:>+10.1} {:>+10.1}",
                    p.fast_sensor, p.slow_sensor, p.pearson_r, p.mean_delta_c, p.p95_delta_c
                );
            }
        }

        if !t.fans.is_empty() {
            println!(
                "\nObserved Fans (quiet <= {} PWM, loud >= {} PWM):",
                opts.quiet_pwm_threshold, opts.loud_pwm_threshold
            );
            println!(
                "  {:<12} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7} {:>8} {:>10}",
                "Fan", "p50", "p90", "Max", "Stop%", "Quiet%", "Loud%", "Trans/h", "ShortLoud%"
            );
            for f in &t.fans {
                println!(
                    "  {:<12} {:>5} {:>5} {:>5} {:>6.1}% {:>6.1}% {:>6.1}% {:>8.1} {:>9.1}%",
                    f.name,
                    f.p50_pwm,
                    f.p90_pwm,
                    f.max_pwm,
                    f.pct_stopped,
                    f.pct_quiet,
                    f.pct_loud,
                    f.transitions_per_hour,
                    f.short_burst_loud_pct
                );
            }
        }

        if !t.tach_only_fans.is_empty() {
            println!("\nObserved Tach-Only Fans (PWM unavailable):");
            println!(
                "  {:<24} {:>7} {:>7} {:>7} {:>7} {:>12}",
                "Fan", "MinRPM", "p50RPM", "MaxRPM", "Stop%", "StartStop/h"
            );
            for f in &t.tach_only_fans {
                let fmt_rpm = |r: Option<u32>| {
                    r.map(|v| format!("{v:>7}"))
                        .unwrap_or_else(|| format!("{:>7}", "n/a"))
                };
                println!(
                    "  {:<24} {} {} {} {:>6.1}% {:>12.1}",
                    f.name,
                    fmt_rpm(f.min_rpm),
                    fmt_rpm(f.p50_rpm),
                    fmt_rpm(f.max_rpm),
                    f.pct_stopped,
                    f.start_stop_transitions_per_hour
                );
            }
        }
    }

    for sim in &report.simulations {
        println!(
            "\n=== Counterfactual Simulation: {} (temp offset {:+.1} C) ===",
            sim.label, sim.temp_offset_c
        );
        println!("  Note: {}", sim.fan_law_note);
        println!(
            "  Aggregate: quiet {:.1}%, loud {:.1}%, transitions {:.1}/h",
            sim.aggregate_pct_quiet, sim.aggregate_pct_loud, sim.aggregate_transitions_per_hour
        );
        println!(
            "  {:<12} {:>5} {:>5} {:>7} {:>7} {:>7} {:>8} {:>6} {:>6} {:>7} {:>8}",
            "Fan",
            "p50",
            "Max",
            "Stop%",
            "Quiet%",
            "Loud%",
            "Trans/h",
            "Dwell",
            "Emerg",
            "MaxLag",
            "Rel dB"
        );
        for f in &sim.fans {
            let db = f
                .relative_acoustic_db_vs_observed
                .map(|v| format!("{v:>+7.1}"))
                .unwrap_or_else(|| format!("{:>7}", "n/a"));
            println!(
                "  {:<12} {:>5} {:>5} {:>6.1}% {:>6.1}% {:>6.1}% {:>8.1} {:>6} {:>6} {:>6.1}s {}",
                f.behavior.name,
                f.behavior.p50_pwm,
                f.behavior.max_pwm,
                f.behavior.pct_stopped,
                f.behavior.pct_quiet,
                f.behavior.pct_loud,
                f.behavior.transitions_per_hour,
                f.dwell_held_ticks,
                f.emergency_bypass_ticks,
                f.max_ramp_lag_s,
                db
            );
            if f.fail_safe_ticks > 0 {
                println!(
                    "    WARNING: {} had {} fail-safe ticks (unmatched or unreadable sensor)",
                    f.behavior.name, f.fail_safe_ticks
                );
            }
        }
    }

    if let Some(j) = &report.thinkfan_journal {
        println!(
            "\n=== Thinkfan Journal Audit ({} entries, {:.2}h tracked, min {}C, max {}C, {:.1} trans/h) ===",
            j.entries,
            j.total_tracked_secs / 3600.0,
            j.min_temp_c,
            j.max_temp_c,
            j.transitions_per_hour
        );
        println!(
            "  {:<16} {:>7} {:>7} {:>7} {:>6} {:>6} {:>6} {:>6} {:>6}",
            "State", "Hours", "Pct", "Visits", "<=10s", "11-30s", "31-60s", "1-3m", ">3m"
        );
        for s in &j.states {
            println!(
                "  {:<16} {:>7.2} {:>6.1}% {:>7} {:>6} {:>6} {:>6} {:>6} {:>6}",
                s.state,
                s.total_secs / 3600.0,
                s.pct_time,
                s.visits,
                s.buckets.le_10s,
                s.buckets.s11_30,
                s.buckets.s31_60,
                s.buckets.s61_180,
                s.buckets.s181_600 + s.buckets.gt_600s
            );
        }
    }
}
