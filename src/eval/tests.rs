use super::demo::{RubricJudge, SyntheticRunner, synthetic_cases};
use super::*;
use async_trait::async_trait;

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
    let error =
        compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 100, 1).expect_err("missing");
    assert!(
        error
            .to_string()
            .contains("baseline is missing")
    );
}

#[test]
fn an_empty_held_out_split_is_invalid() {
    let cases = cases(&[("a", EvalSplit::Smoke)]);
    let error = compare_with_min_cases(&cases, &[], &[], 0.02, 100, 10).expect_err("no held-out");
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
    let error = compare_with_min_cases(&cases, &baseline, &candidate, 0.02, 100, 10)
        .expect_err("too small");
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

#[test]
fn a_rubric_and_result_fields_are_bounded() {
    let mut case = cases(&[("a", EvalSplit::HeldOut)])
        .into_iter()
        .next()
        .expect("case");
    case.expected.rubric = "x".repeat(4_097);
    assert!(case.validate().is_err());

    let mut result = score("a", 1.0);
    result.judge = "x".repeat(129);
    assert!(result.validate().is_err());

    let mut result = score("a", 1.0);
    result.reason = Some("x".repeat(513));
    assert!(result.validate().is_err());
}

#[test]
fn metadata_defaults_to_an_object() {
    let case: EvalCase = serde_json::from_str(
        r#"{
            "schema_version": 1,
            "case_id": "a",
            "split": "held_out",
            "input": {},
            "expected": {"kind": "answer", "rubric": "rubric"}
        }"#,
    )
    .expect("case");
    assert!(case.metadata.is_object());
}
