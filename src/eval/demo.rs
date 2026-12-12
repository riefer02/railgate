use std::collections::HashMap;

use async_trait::async_trait;
use serde_json::json;

use super::cli::print_report;
use super::*;

// --- Synthetic RFI demo ---------------------------------------------------

pub(super) struct SyntheticRunner {
    pub(super) version: u8,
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

pub(super) struct RubricJudge;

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

pub(super) fn synthetic_cases() -> Vec<EvalCase> {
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

pub(super) async fn demo() -> Result<(), EvalError> {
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
