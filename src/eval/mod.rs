//! Generic agent evaluation: cases, results, a runner, a judge, and a gate.
//!
//! This is the open contract, not a harness for one agent. The private
//! integration supplies the cases, the prompts, and the judge; this module
//! supplies the vocabulary and the comparison. The JSON shapes live in
//! `schemas/eval-case.v1.json` and `schemas/eval-result.v1.json`.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

mod cli;
mod demo;
#[cfg(test)]
mod tests;

pub(crate) use cli::{EvalArgs, run};

/// One case in the evaluation set.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvalCase {
    pub(crate) schema_version: u8,
    pub(crate) case_id: String,
    pub(crate) split: EvalSplit,
    pub(crate) input: Value,
    pub(crate) expected: EvalExpected,
    #[serde(default = "empty_object")]
    pub(crate) metadata: Value,
}

fn empty_object() -> Value {
    json!({})
}

fn is_bounded_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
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
        if self.expected.rubric.chars().count() > 4_096 {
            return Err(EvalError::Invalid(
                "eval expected.rubric must be at most 4096 characters".to_owned(),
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
        if !is_bounded_text(&self.judge, 128) {
            return Err(EvalError::Invalid(
                "eval judge must be 1-128 printable characters".to_owned(),
            ));
        }
        for (name, value, max) in [
            ("outcome_id", self.outcome_id.as_deref(), 128),
            ("model_id", self.model_id.as_deref(), 128),
            ("prompt_revision", self.prompt_revision.as_deref(), 128),
            ("reason", self.reason.as_deref(), 512),
            ("handoff", self.handoff.as_deref(), 512),
        ] {
            if let Some(value) = value
                && !is_bounded_text(value, max)
            {
                return Err(EvalError::Invalid(format!(
                    "eval {name} must be 1-{max} printable characters"
                )));
            }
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
