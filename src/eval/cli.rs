use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde::Deserialize;

use super::demo::demo;
use super::*;

// --- CLI -----------------------------------------------------------------

#[derive(Debug, Args)]
pub(crate) struct EvalArgs {
    #[command(subcommand)]
    pub(crate) command: EvalCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum EvalCommand {
    /// Compare a candidate run to a frozen baseline on the held-out split
    Gate {
        #[arg(long)]
        cases: PathBuf,
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        /// Allowed mean regression; the lower bootstrap bound must stay above
        /// `-allowed_regression`.
        #[arg(long, default_value_t = 0.02)]
        allowed_regression: f64,
        #[arg(long, default_value_t = MIN_HELD_OUT_CASES)]
        min_cases: usize,
        #[arg(long, default_value_t = 10_000)]
        samples: usize,
    },
    /// Run the synthetic RFI loop and print the cockpit summary
    Demo,
}

pub(crate) async fn run(args: EvalArgs) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match args.command {
        EvalCommand::Gate {
            cases,
            baseline,
            candidate,
            allowed_regression,
            min_cases,
            samples,
        } => {
            let cases: Vec<EvalCase> = read_json(&cases)?;
            for case in &cases {
                case.validate()?;
            }
            let baseline: Vec<EvalResult> = read_json(&baseline)?;
            let candidate: Vec<EvalResult> = read_json(&candidate)?;
            let report = compare_with_min_cases(
                &cases,
                &baseline,
                &candidate,
                allowed_regression,
                samples,
                min_cases,
            )?;
            print_report(&report);
            if !report.passed {
                return Err("evaluation gate failed".into());
            }
        }
        EvalCommand::Demo => demo().await?,
    }
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &PathBuf) -> Result<T, EvalError> {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let metadata = std::fs::metadata(path).map_err(|source| EvalError::Io {
        path: path.display().to_string(),
        source,
    })?;
    if metadata.len() > MAX_BYTES {
        return Err(EvalError::Invalid(format!(
            "{} is larger than the 64 MiB evaluation limit",
            path.display()
        )));
    }
    let body = std::fs::read_to_string(path).map_err(|source| EvalError::Io {
        path: path.display().to_string(),
        source,
    })?;
    serde_json::from_str(&body).map_err(|source| EvalError::Json {
        path: path.display().to_string(),
        source,
    })
}

pub(super) fn print_report(report: &GateReport) {
    println!(
        "held-out cases: {} (minimum {}) | baseline {:.3} | candidate {:.3} | delta {:+.3}",
        report.cases, report.min_cases, report.baseline_mean, report.candidate_mean, report.delta
    );
    println!(
        "gate: {} (5th percentile {:+.3}, allowed regression {:.3})",
        if report.passed { "PASS" } else { "FAIL" },
        report.lower_bound,
        report.allowed_regression
    );
}
