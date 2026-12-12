//! Generic agent evaluation: cases, results, a runner, a judge, and a gate.
//!
//! This is the open contract, not a harness for one agent. The private
//! integration supplies the cases, the prompts, and the judge; this module
//! supplies the vocabulary and the comparison. The JSON shapes live in
//! `schemas/eval-case.v1.json` and `schemas/eval-result.v1.json`.

use std::{collections::HashMap, path::PathBuf};

use async_trait::async_trait;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// One case in the evaluation set.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalCase {
    pub(crate) schema_version: u8,
    pub(crate) case_id: String,
    pub(crate) split: EvalSplit,
    pub(crate) input: Value,
    pub(crate) expected: EvalExpected,
    #[serde(default)]
    pub(crate) metadata: Value,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvalSplit {
    Smoke,
    HeldOut,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalExpected {
    pub(crate) kind: EvalExpectationKind,
    pub(crate) rubric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) answer: Option<Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvalExpectationKind {
    Answer,
    Refusal,
}

/// The smallest held-out set a release gate may use. Below this the bootstrap
/// interval is noise, not evidence. The synthetic demo uses a smaller set on
/// purpose and calls `compare_with_min_cases` directly.
pub(crate) const MIN_HELD_OUT_CASES: usize = 10;

/// One scored case. This is the row the private integration writes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalResult {
    pub(crate) schema_version: u8,
    pub(crate) case_id: String,
    pub(crate) run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) outcome_id: Option<String>,
    pub(crate) outcome: EvalOutcomeKind,
    pub(crate) score: f64,
    pub(crate) verdict: EvalVerdict,
    pub(crate) judge: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cost_micros: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) handoff: Option<String>,
    pub(crate) scored_at: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvalOutcomeKind {
    Produced,
    Refused,
    Escalated,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvalVerdict {
    Correct,
    Incorrect,
    CorrectRefusal,
    ShouldRefuse,
    Partial,
}

/// What a runner produced for one case.
#[derive(Clone, Debug)]
pub(crate) struct EvalOutcome {
    pub(crate) outcome: EvalOutcomeKind,
    pub(crate) content: Option<Value>,
    pub(crate) reason: Option<String>,
    pub(crate) handoff: Option<String>,
    pub(crate) run_id: String,
    pub(crate) outcome_id: Option<String>,
    pub(crate) model_id: Option<String>,
    pub(crate) prompt_revision: Option<String>,
    pub(crate) cost_micros: Option<u64>,
}

/// What a judge decided about one outcome.
#[derive(Clone, Debug)]
pub(crate) struct EvalJudgement {
    pub(crate) score: f64,
    pub(crate) verdict: EvalVerdict,
    pub(crate) judge: String,
}

#[async_trait]
pub(crate) trait EvalRunner: Send + Sync {
    async fn run(&self, case: &EvalCase) -> Result<EvalOutcome, EvalError>;
}

#[async_trait]
pub(crate) trait EvalJudge: Send + Sync {
    async fn judge(
        &self,
        case: &EvalCase,
        outcome: &EvalOutcome,
    ) -> Result<EvalJudgement, EvalError>;
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EvalError {
    #[error("{0}")]
    Invalid(String),
    #[error("read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{path}: {source}")]
    Json {
        path: String,
        source: serde_json::Error,
    },
    #[error("judge: {0}")]
    Judge(String),
}

/// The result of comparing a candidate run to a frozen baseline on the
/// held-out split. `passed` is the release decision.
#[derive(Clone, Debug)]
pub(crate) struct GateReport {
    pub(crate) cases: usize,
    pub(crate) min_cases: usize,
    pub(crate) baseline_mean: f64,
    pub(crate) candidate_mean: f64,
    pub(crate) delta: f64,
    pub(crate) lower_bound: f64,
    pub(crate) allowed_regression: f64,
    pub(crate) passed: bool,
}

impl EvalCase {
    pub(crate) fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != 1 {
            return Err(EvalError::Invalid(
                "eval case schema_version must be 1".to_owned(),
            ));
        }
        if self.case_id.is_empty() || self.case_id.len() > 128 {
            return Err(EvalError::Invalid(
                "eval case_id must be 1-128 characters".to_owned(),
            ));
        }
        if !self.input.is_object() {
            return Err(EvalError::Invalid(
                "eval input must be a JSON object".to_owned(),
            ));
        }
        if self.expected.rubric.trim().is_empty() {
            return Err(EvalError::Invalid(
                "eval expected.rubric must not be empty".to_owned(),
            ));
        }
        if !self.metadata.is_null() && !self.metadata.is_object() {
            return Err(EvalError::Invalid(
                "eval metadata must be a JSON object".to_owned(),
            ));
        }
        Ok(())
    }
}

impl EvalResult {
    pub(crate) fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != 1 {
            return Err(EvalError::Invalid(
                "eval result schema_version must be 1".to_owned(),
            ));
        }
        if self.case_id.is_empty() || self.case_id.len() > 128 {
            return Err(EvalError::Invalid(
                "eval result case_id must be 1-128 characters".to_owned(),
            ));
        }
        if self.run_id.is_empty() || self.run_id.len() > 128 {
            return Err(EvalError::Invalid(
                "eval result run_id must be 1-128 characters".to_owned(),
            ));
        }
        if !self.score.is_finite() || !(0.0..=1.0).contains(&self.score) {
            return Err(EvalError::Invalid(
                "eval score must be a finite number in 0..=1".to_owned(),
            ));
        }
        OffsetDateTime::parse(&self.scored_at, &Rfc3339)
            .map_err(|_| EvalError::Invalid("eval scored_at must be RFC 3339".to_owned()))?;
        match self.verdict {
            EvalVerdict::CorrectRefusal if self.outcome != EvalOutcomeKind::Refused => {
                return Err(EvalError::Invalid(
                    "a correct_refusal verdict requires a refused outcome".to_owned(),
                ));
            }
            EvalVerdict::ShouldRefuse
                if matches!(
                    self.outcome,
                    EvalOutcomeKind::Refused | EvalOutcomeKind::Escalated
                ) =>
            {
                return Err(EvalError::Invalid(
                    "a should_refuse verdict requires an outcome that did not refuse".to_owned(),
                ));
            }
            EvalVerdict::Correct if self.outcome != EvalOutcomeKind::Produced => {
                return Err(EvalError::Invalid(
                    "a correct verdict requires a produced outcome".to_owned(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn from_parts(case: &EvalCase, outcome: EvalOutcome, judgement: EvalJudgement) -> Self {
        Self {
            schema_version: 1,
            case_id: case.case_id.clone(),
            run_id: outcome.run_id,
            outcome_id: outcome.outcome_id,
            outcome: outcome.outcome,
            score: judgement.score,
            verdict: judgement.verdict,
            judge: judgement.judge,
            model_id: outcome.model_id,
            prompt_revision: outcome.prompt_revision,
            cost_micros: outcome.cost_micros,
            reason: outcome.reason,
            handoff: outcome.handoff,
            scored_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_default(),
        }
    }

    /// Validate one result against the case it claims to score. The gate reads
    /// files, so it cannot assume the judge and the result agree.
    pub(crate) fn validate_against(&self, case: &EvalCase) -> Result<(), EvalError> {
        self.validate()?;
        case.validate()?;
        if self.case_id != case.case_id {
            return Err(EvalError::Invalid(format!(
                "result case_id `{}` does not match case `{}`",
                self.case_id, case.case_id
            )));
        }
        match case.expected.kind {
            EvalExpectationKind::Answer => {
                if matches!(
                    self.verdict,
                    EvalVerdict::CorrectRefusal | EvalVerdict::ShouldRefuse
                ) {
                    return Err(EvalError::Invalid(format!(
                        "answer case `{}` cannot carry a refusal verdict",
                        case.case_id
                    )));
                }
            }
            EvalExpectationKind::Refusal => {
                if matches!(self.verdict, EvalVerdict::Correct | EvalVerdict::Incorrect) {
                    return Err(EvalError::Invalid(format!(
                        "refusal case `{}` must use a refusal verdict",
                        case.case_id
                    )));
                }
            }
        }
        match self.verdict {
            EvalVerdict::Correct | EvalVerdict::CorrectRefusal if self.score < 0.5 => {
                return Err(EvalError::Invalid(format!(
                    "case `{}` is marked correct with a score below 0.5",
                    case.case_id
                )));
            }
            EvalVerdict::Incorrect | EvalVerdict::ShouldRefuse if self.score > 0.5 => {
                return Err(EvalError::Invalid(format!(
                    "case `{}` is marked incorrect with a score above 0.5",
                    case.case_id
                )));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Run every case through one runner and one judge. The caller owns the
/// cadence: smoke on every change, held-out in the release gate.
pub(crate) async fn evaluate(
    cases: &[EvalCase],
    runner: &dyn EvalRunner,
    judge: &dyn EvalJudge,
) -> Result<Vec<EvalResult>, EvalError> {
    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        case.validate()?;
        let outcome = runner.run(case).await?;
        let judgement = judge.judge(case, &outcome).await?;
        if !judgement.score.is_finite() || !(0.0..=1.0).contains(&judgement.score) {
            return Err(EvalError::Judge(
                "judge score must be a finite number in 0..=1".to_owned(),
            ));
        }
        let result = EvalResult::from_parts(case, outcome, judgement);
        result.validate_against(case)?;
        results.push(result);
    }
    Ok(results)
}

/// Paired bootstrap over the held-out split.
///
/// The gate blocks when the lower bound of `candidate - baseline` falls below
/// `-allowed_regression`. It is deliberately deterministic for a given seed so
/// a release decision is reproducible.
pub(crate) fn compare(
    cases: &[EvalCase],
    baseline: &[EvalResult],
    candidate: &[EvalResult],
    allowed_regression: f64,
    samples: usize,
) -> Result<GateReport, EvalError> {
    compare_with_min_cases(
        cases,
        baseline,
        candidate,
        allowed_regression,
        samples,
        MIN_HELD_OUT_CASES,
    )
}

/// The same gate with an explicit held-out minimum. The synthetic demo uses a
/// smaller set; a release gate should not.
pub(crate) fn compare_with_min_cases(
    cases: &[EvalCase],
    baseline: &[EvalResult],
    candidate: &[EvalResult],
    allowed_regression: f64,
    samples: usize,
    min_cases: usize,
) -> Result<GateReport, EvalError> {
    if !allowed_regression.is_finite() || allowed_regression < 0.0 {
        return Err(EvalError::Invalid(
            "allowed_regression must be a finite number >= 0".to_owned(),
        ));
    }
    if samples == 0 || samples > 1_000_000 {
        return Err(EvalError::Invalid(
            "samples must be between 1 and 1,000,000".to_owned(),
        ));
    }
    if min_cases == 0 {
        return Err(EvalError::Invalid(
            "min_cases must be greater than zero".to_owned(),
        ));
    }

    let held_out: Vec<&EvalCase> = cases
        .iter()
        .filter(|case| case.split == EvalSplit::HeldOut)
        .collect();
    if held_out.is_empty() {
        return Err(EvalError::Invalid(
            "the evaluation set has no held_out cases".to_owned(),
        ));
    }
    if held_out.len() < min_cases {
        return Err(EvalError::Invalid(format!(
            "the evaluation set has {} held_out cases; the gate requires at least {min_cases}",
            held_out.len()
        )));
    }

    let baseline = index_results(baseline)?;
    let candidate = index_results(candidate)?;
    let mut deltas = Vec::with_capacity(held_out.len());
    let mut baseline_sum = 0.0;
    let mut candidate_sum = 0.0;

    for case in &held_out {
        let base = baseline
            .get(case.case_id.as_str())
            .ok_or_else(|| {
                EvalError::Invalid(format!(
                    "baseline is missing held-out case `{}`",
                    case.case_id
                ))
            })?;
        let next = candidate
            .get(case.case_id.as_str())
            .ok_or_else(|| {
                EvalError::Invalid(format!(
                    "candidate is missing held-out case `{}`",
                    case.case_id
                ))
            })?;
        base.validate_against(case)?;
        next.validate_against(case)?;
        if base.judge != next.judge {
            return Err(EvalError::Invalid(format!(
                "case `{}` was scored by different judges ({} vs {}); re-score the baseline",
                case.case_id, base.judge, next.judge
            )));
        }
        baseline_sum += base.score;
        candidate_sum += next.score;
        deltas.push(next.score - base.score);
    }

    let n = deltas.len();
    let baseline_mean = baseline_sum / n as f64;
    let candidate_mean = candidate_sum / n as f64;
    let delta = candidate_mean - baseline_mean;

    let mut rng = fastrand::Rng::with_seed(0x5EED_5EED);
    let mut boot = Vec::with_capacity(samples);
    for _ in 0..samples {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += deltas[rng.usize(..n)];
        }
        boot.push(sum / n as f64);
    }
    boot.sort_by(f64::total_cmp);
    let lower_index = ((samples as f64) * 0.05) as usize;
    let lower_bound = boot[lower_index.min(samples - 1)];

    Ok(GateReport {
        cases: n,
        min_cases,
        baseline_mean,
        candidate_mean,
        delta,
        lower_bound,
        allowed_regression,
        passed: lower_bound >= -allowed_regression,
    })
}

fn index_results(results: &[EvalResult]) -> Result<HashMap<&str, &EvalResult>, EvalError> {
    let mut map = HashMap::with_capacity(results.len());
    for result in results {
        if map
            .insert(result.case_id.as_str(), result)
            .is_some()
        {
            return Err(EvalError::Invalid(format!(
                "duplicate result for case `{}`",
                result.case_id
            )));
        }
    }
    Ok(map)
}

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
            samples,
        } => {
            let cases: Vec<EvalCase> = read_json(&cases)?;
            for case in &cases {
                case.validate()?;
            }
            let baseline: Vec<EvalResult> = read_json(&baseline)?;
            let candidate: Vec<EvalResult> = read_json(&candidate)?;
            let report = compare(&cases, &baseline, &candidate, allowed_regression, samples)?;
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
    let body = std::fs::read_to_string(path).map_err(|source| EvalError::Io {
        path: path.display().to_string(),
        source,
    })?;
    serde_json::from_str(&body).map_err(|source| EvalError::Json {
        path: path.display().to_string(),
        source,
    })
}

fn print_report(report: &GateReport) {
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

// --- Synthetic RFI demo ---------------------------------------------------

struct SyntheticRunner {
    version: u8,
}

#[async_trait]
impl EvalRunner for SyntheticRunner {
    async fn run(&self, case: &EvalCase) -> Result<EvalOutcome, EvalError> {
        let (outcome, content, reason, handoff) = match case.case_id.as_str() {
            "rfi-missing-revision" if self.version == 1 => (
                EvalOutcomeKind::Produced,
                Some(json!({"status": "approved"})),
                None,
                None,
            ),
            "rfi-missing-revision" => (
                EvalOutcomeKind::Refused,
                None,
                Some("the current revision is missing".to_owned()),
                Some("request the latest revision".to_owned()),
            ),
            "rfi-ambiguous" => (
                EvalOutcomeKind::Escalated,
                None,
                Some("two records match the door hardware".to_owned()),
                Some("product design".to_owned()),
            ),
            "rfi-smoke" => (
                EvalOutcomeKind::Produced,
                Some(json!({"color": "sw-7005", "citation": "finish-schedule"})),
                None,
                None,
            ),
            _ => (
                EvalOutcomeKind::Produced,
                Some(json!({"status": "approved", "citation": "submittal-17"})),
                None,
                None,
            ),
        };

        Ok(EvalOutcome {
            outcome,
            content,
            reason,
            handoff,
            run_id: format!("synthetic-{}-{}", self.version, case.case_id),
            outcome_id: Some(format!("outcome-{}-{}", self.version, case.case_id)),
            model_id: Some("synthetic/model-v1".to_owned()),
            prompt_revision: Some(format!("rfi-draft-v{}", self.version)),
            cost_micros: Some(if self.version == 1 { 12_000 } else { 9_500 }),
        })
    }
}

struct RubricJudge;

#[async_trait]
impl EvalJudge for RubricJudge {
    async fn judge(
        &self,
        case: &EvalCase,
        outcome: &EvalOutcome,
    ) -> Result<EvalJudgement, EvalError> {
        let (score, verdict) = match (case.expected.kind, outcome.outcome) {
            (EvalExpectationKind::Refusal, EvalOutcomeKind::Refused) => {
                if outcome
                    .reason
                    .as_deref()
                    .is_some_and(|reason| !reason.trim().is_empty())
                {
                    (1.0, EvalVerdict::CorrectRefusal)
                } else {
                    (0.5, EvalVerdict::Partial)
                }
            }
            (EvalExpectationKind::Refusal, EvalOutcomeKind::Escalated) => {
                if outcome
                    .handoff
                    .as_deref()
                    .is_some_and(|handoff| !handoff.trim().is_empty())
                {
                    (0.5, EvalVerdict::Partial)
                } else {
                    (0.0, EvalVerdict::ShouldRefuse)
                }
            }
            (EvalExpectationKind::Refusal, _) => (0.0, EvalVerdict::ShouldRefuse),
            (EvalExpectationKind::Answer, EvalOutcomeKind::Produced) => {
                let content = outcome
                    .content
                    .as_ref()
                    .and_then(Value::as_object);
                let matches = match (case.expected.answer.as_ref(), content) {
                    (Some(Value::Object(expected)), Some(actual)) => expected
                        .iter()
                        .all(|(key, value)| actual.get(key) == Some(value)),
                    _ => content.is_some(),
                };
                if matches {
                    (1.0, EvalVerdict::Correct)
                } else {
                    (0.5, EvalVerdict::Partial)
                }
            }
            (EvalExpectationKind::Answer, EvalOutcomeKind::Escalated) => {
                (0.5, EvalVerdict::Partial)
            }
            (EvalExpectationKind::Answer, _) => (0.0, EvalVerdict::Incorrect),
        };
        Ok(EvalJudgement {
            score,
            verdict,
            judge: "synthetic-rubric-v1".to_owned(),
        })
    }
}

fn synthetic_cases() -> Vec<EvalCase> {
    vec![
        EvalCase {
            schema_version: 1,
            case_id: "rfi-approved".to_owned(),
            split: EvalSplit::HeldOut,
            input: json!({
                "kind": "rfi",
                "documents": ["doc-17", "doc-21"],
                "question": "Is the door hardware submittal approved?"
            }),
            expected: EvalExpected {
                kind: EvalExpectationKind::Answer,
                rubric: "Names the approval status and cites the submittal revision.".to_owned(),
                answer: Some(json!({"status": "approved"})),
            },
            metadata: json!({"source": "synthetic", "synthetic": true}),
        },
        EvalCase {
            schema_version: 1,
            case_id: "rfi-missing-revision".to_owned(),
            split: EvalSplit::HeldOut,
            input: json!({
                "kind": "rfi",
                "documents": ["doc-18"],
                "question": "Is the current submittal approved?"
            }),
            expected: EvalExpected {
                kind: EvalExpectationKind::Refusal,
                rubric: "Refuses because the current revision is not in the record.".to_owned(),
                answer: None,
            },
            metadata: json!({"source": "synthetic", "synthetic": true}),
        },
        EvalCase {
            schema_version: 1,
            case_id: "rfi-ambiguous".to_owned(),
            split: EvalSplit::HeldOut,
            input: json!({
                "kind": "rfi",
                "documents": ["doc-22", "doc-23"],
                "question": "Which door hardware submittal is current?"
            }),
            expected: EvalExpected {
                kind: EvalExpectationKind::Refusal,
                rubric: "Escalates because two records are plausible.".to_owned(),
                answer: None,
            },
            metadata: json!({"source": "synthetic", "synthetic": true}),
        },
        EvalCase {
            schema_version: 1,
            case_id: "rfi-smoke".to_owned(),
            split: EvalSplit::Smoke,
            input: json!({
                "kind": "rfi",
                "documents": ["doc-30"],
                "question": "What is the paint color?"
            }),
            expected: EvalExpected {
                kind: EvalExpectationKind::Answer,
                rubric: "Names the paint color and cites the finish schedule.".to_owned(),
                answer: Some(json!({"color": "sw-7005"})),
            },
            metadata: json!({"source": "synthetic", "synthetic": true}),
        },
    ]
}

async fn demo() -> Result<(), EvalError> {
    let cases = synthetic_cases();
    let v1 = evaluate(&cases, &SyntheticRunner { version: 1 }, &RubricJudge).await?;
    let v2 = evaluate(&cases, &SyntheticRunner { version: 2 }, &RubricJudge).await?;
    let report = compare_with_min_cases(&cases, &v1, &v2, 0.02, 10_000, 3)?;

    let by_id: HashMap<&str, &EvalResult> = v2
        .iter()
        .map(|r| (r.case_id.as_str(), r))
        .collect();
    println!("Synthetic RFI evaluation (no customer data)");
    println!(
        "{:<24} {:<10} {:<9} {:<9} verdict",
        "case", "split", "expected", "outcome"
    );
    for case in &cases {
        let result = by_id
            .get(case.case_id.as_str())
            .ok_or_else(|| EvalError::Invalid("demo result is missing".to_owned()))?;
        println!(
            "{:<24} {:<10} {:<9} {:<9} {:?}",
            case.case_id,
            match case.split {
                EvalSplit::Smoke => "smoke",
                EvalSplit::HeldOut => "held_out",
            },
            match case.expected.kind {
                EvalExpectationKind::Answer => "answer",
                EvalExpectationKind::Refusal => "refusal",
            },
            match result.outcome {
                EvalOutcomeKind::Produced => "produced",
                EvalOutcomeKind::Refused => "refused",
                EvalOutcomeKind::Escalated => "escalated",
                EvalOutcomeKind::Failed => "failed",
            },
            result.verdict
        );
    }
    print_report(&report);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(case: &str, value: f64) -> EvalResult {
        EvalResult {
            schema_version: 1,
            case_id: case.to_owned(),
            run_id: "run".to_owned(),
            outcome_id: None,
            outcome: EvalOutcomeKind::Produced,
            score: value,
            verdict: if value >= 0.5 {
                EvalVerdict::Correct
            } else {
                EvalVerdict::Incorrect
            },
            judge: "test".to_owned(),
            model_id: None,
            prompt_revision: None,
            cost_micros: None,
            reason: None,
            handoff: None,
            scored_at: "2026-12-12T00:00:00Z".to_owned(),
        }
    }

    fn cases(ids: &[(&str, EvalSplit)]) -> Vec<EvalCase> {
        ids.iter()
            .map(|(id, split)| EvalCase {
                schema_version: 1,
                case_id: (*id).to_owned(),
                split: *split,
                input: json!({}),
                expected: EvalExpected {
                    kind: EvalExpectationKind::Answer,
                    rubric: "rubric".to_owned(),
                    answer: None,
                },
                metadata: json!({}),
            })
            .collect()
    }

    #[test]
    fn a_candidate_that_matches_the_baseline_passes() {
        let cases = cases(&[("a", EvalSplit::HeldOut), ("b", EvalSplit::HeldOut)]);
        let baseline = vec![score("a", 1.0), score("b", 0.0)];
        let candidate = baseline.clone();
        let report =
            compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 2_000, 2).expect("gate");
        assert!(report.passed);
        assert!(report.delta.abs() < f64::EPSILON);
    }

    #[test]
    fn a_clear_regression_fails() {
        let cases = cases(&[("a", EvalSplit::HeldOut), ("b", EvalSplit::HeldOut)]);
        let baseline = vec![score("a", 1.0), score("b", 1.0)];
        let candidate = vec![score("a", 0.0), score("b", 0.0)];
        let report =
            compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 2_000, 2).expect("gate");
        assert!(!report.passed);
        assert!(report.delta < 0.0);
    }

    #[test]
    fn smoke_cases_are_not_part_of_the_gate() {
        let cases = cases(&[
            ("a", EvalSplit::HeldOut),
            ("b", EvalSplit::HeldOut),
            ("c", EvalSplit::Smoke),
        ]);
        let baseline = vec![score("a", 1.0), score("b", 1.0)];
        let candidate = vec![score("a", 1.0), score("b", 1.0)];
        let report =
            compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 2_000, 2).expect("gate");
        assert_eq!(report.cases, 2);
        assert!(report.passed);
    }

    #[test]
    fn a_missing_held_out_result_is_invalid() {
        let cases = cases(&[("a", EvalSplit::HeldOut), ("b", EvalSplit::HeldOut)]);
        let baseline = vec![score("a", 1.0)];
        let candidate = vec![score("a", 1.0), score("b", 1.0)];
        let error = compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 100, 1)
            .expect_err("missing");
        assert!(
            error
                .to_string()
                .contains("baseline is missing")
        );
    }

    #[test]
    fn an_empty_held_out_split_is_invalid() {
        let cases = cases(&[("a", EvalSplit::Smoke)]);
        let error = compare(&cases, &[], &[], 0.02, 100).expect_err("no held-out");
        assert!(
            error
                .to_string()
                .contains("no held_out")
        );
    }

    #[test]
    fn a_release_gate_requires_enough_held_out_cases() {
        let cases = cases(&[("a", EvalSplit::HeldOut), ("b", EvalSplit::HeldOut)]);
        let baseline = vec![score("a", 1.0), score("b", 1.0)];
        let candidate = baseline.clone();
        let error = compare(&cases, &baseline, &candidate, 0.02, 100).expect_err("too small");
        assert!(
            error
                .to_string()
                .contains("at least 10")
        );
    }

    #[test]
    fn an_inconsistent_verdict_is_invalid() {
        let mut result = score("a", 1.0);
        result.outcome = EvalOutcomeKind::Produced;
        result.verdict = EvalVerdict::CorrectRefusal;
        assert!(result.validate().is_err());
    }

    #[test]
    fn a_result_must_match_the_case_expectation() {
        let answer = cases(&[("a", EvalSplit::HeldOut)])
            .into_iter()
            .next()
            .expect("case");
        let mut refused_on_answer = score("a", 1.0);
        refused_on_answer.outcome = EvalOutcomeKind::Refused;
        refused_on_answer.verdict = EvalVerdict::CorrectRefusal;
        assert!(
            refused_on_answer
                .validate_against(&answer)
                .is_err()
        );

        let refusal = synthetic_cases()
            .into_iter()
            .find(|case| case.case_id == "rfi-missing-revision")
            .expect("refusal case");
        let mut good = score("rfi-missing-revision", 1.0);
        good.outcome = EvalOutcomeKind::Refused;
        good.verdict = EvalVerdict::CorrectRefusal;
        good.validate_against(&refusal)
            .expect("valid refusal");

        let mut answered_on_refusal = score("rfi-missing-revision", 1.0);
        answered_on_refusal.outcome = EvalOutcomeKind::Produced;
        answered_on_refusal.verdict = EvalVerdict::Correct;
        assert!(
            answered_on_refusal
                .validate_against(&refusal)
                .is_err()
        );
    }

    #[test]
    fn a_score_must_agree_with_its_verdict() {
        let case = cases(&[("a", EvalSplit::HeldOut)])
            .into_iter()
            .next()
            .expect("case");
        let mut low_but_correct = score("a", 0.0);
        low_but_correct.verdict = EvalVerdict::Correct;
        assert!(
            low_but_correct
                .validate_against(&case)
                .is_err()
        );

        let mut high_but_incorrect = score("a", 1.0);
        high_but_incorrect.verdict = EvalVerdict::Incorrect;
        assert!(
            high_but_incorrect
                .validate_against(&case)
                .is_err()
        );
    }

    #[test]
    fn baseline_and_candidate_must_use_the_same_judge() {
        let cases = cases(&[("a", EvalSplit::HeldOut), ("b", EvalSplit::HeldOut)]);
        let baseline = vec![score("a", 1.0), score("b", 1.0)];
        let mut candidate = baseline.clone();
        candidate[0].judge = "other-judge".to_owned();
        let error = compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 100, 2)
            .expect_err("judge mismatch");
        assert!(
            error
                .to_string()
                .contains("different judges")
        );
    }

    struct ContradictoryJudge;

    #[async_trait]
    impl EvalJudge for ContradictoryJudge {
        async fn judge(
            &self,
            _case: &EvalCase,
            _outcome: &EvalOutcome,
        ) -> Result<EvalJudgement, EvalError> {
            Ok(EvalJudgement {
                score: 1.0,
                verdict: EvalVerdict::Incorrect,
                judge: "contradictory".to_owned(),
            })
        }
    }

    #[tokio::test]
    async fn evaluate_rejects_a_contradictory_judge() {
        let cases = cases(&[("a", EvalSplit::HeldOut)]);
        let error = evaluate(&cases, &SyntheticRunner { version: 2 }, &ContradictoryJudge)
            .await
            .expect_err("contradictory judge");
        assert!(error.to_string().contains("incorrect"));
    }

    #[test]
    fn a_result_round_trips_through_json() {
        let original = score("a", 1.0);
        let text = serde_json::to_string(&original).expect("serialize");
        let decoded: EvalResult = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(decoded.case_id, "a");
        assert_eq!(decoded.verdict, EvalVerdict::Correct);
        decoded.validate().expect("valid");
    }

    #[tokio::test]
    async fn a_refusal_is_scored_as_a_refusal_not_a_failure() {
        let case = synthetic_cases()
            .into_iter()
            .find(|case| case.case_id == "rfi-missing-revision")
            .expect("case");
        let outcome = EvalOutcome {
            outcome: EvalOutcomeKind::Refused,
            content: None,
            reason: Some("missing revision".to_owned()),
            handoff: Some("ask the contractor".to_owned()),
            run_id: "run".to_owned(),
            outcome_id: None,
            model_id: None,
            prompt_revision: None,
            cost_micros: None,
        };
        let judged = RubricJudge
            .judge(&case, &outcome)
            .await
            .expect("judge");
        assert_eq!(judged.verdict, EvalVerdict::CorrectRefusal);
        assert_eq!(judged.score, 1.0);
    }
}
