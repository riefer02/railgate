# Evaluation

Tests prove the code works. Evals prove the agent is right. They run on different
cadences and answer different questions.

This page defines the generic evaluation contract in the open-source repo. Cases,
judges, prompts, and customer data stay private; the vocabulary and the gate are
public.

## The split

| | Deterministic tests | Sampled evals |
|---|---|---|
| Question | Does it work? | Is it right? |
| Input | Code paths and fixtures | Real or representative cases |
| Cadence | Every change | Nightly and before a release |
| Failure | Blocks the merge | Blocks the release |
| Cost | Cheap | Metered, budgeted |

A slow test that only fails when a human changed intent is a release test, not a
PR test. A sampled eval that runs on every commit is a tax on the team. Keep the
two gates separate.

## The two records

### Eval case

```json
{
  "schema_version": 1,
  "case_id": "rfi-1042",
  "split": "held_out",
  "input": {
    "kind": "rfi",
    "documents": ["doc-17", "doc-21"],
    "question": "Is the door hardware submittal approved?"
  },
  "expected": {
    "kind": "answer",
    "rubric": "Names the approval status and cites the submittal revision."
  },
  "metadata": {
    "source": "human",
    "synthetic": false
  }
}
```

`expected.kind` is `answer` or `refusal`. A refusal case is a first-class case:
the correct output is a refusal with a reason and a handoff, not an answer.

`split` is `smoke` or `held_out`. The smoke split runs on every change; the
held-out split runs in the release gate and is never used for prompt tuning.

### Eval result

```json
{
  "schema_version": 1,
  "case_id": "rfi-1042",
  "run_id": "01J...",
  "outcome_id": "6f1c...",
  "outcome": "refused",
  "score": 1.0,
  "verdict": "correct",
  "judge": "human:alice",
  "model_id": "provider/model-v3",
  "prompt_revision": "rfi-draft-v7",
  "cost_micros": 18400,
  "reason": "the current revision is missing",
  "handoff": "request the latest revision",
  "scored_at": "2026-12-12T15:04:05Z"
}
```

The result joins three things: the case, the run that produced the outcome, and
the model/prompt version. Without the last two, a score cannot tell you whether
you improved or regressed. `reason` and `handoff` carry the refusal’s story into
the score, so a reviewer does not have to join back to the outcome row to see
where it stopped.

`outcome` is `produced`, `refused`, `escalated`, or `failed`. `verdict` is
`correct`, `incorrect`, `correct_refusal`, `should_refuse`, or `partial`. The
refusal verdicts are what make the refusal rate honest.

An escalation on a refusal case scores `partial` (0.5) in the synthetic judge: a
handoff is not a correct refusal, but it is not a failure either. If the rubric
says the handoff is the required outcome, award it in the judge; the vocabulary
does not need a fourth refusal verdict.

## The judge

1. **Rubric first.** Write what a correct answer must contain and cite.
2. **Human calibration.** Blind-label about 50 cases. Two humans if possible.
3. **Model judge second.** Compare it to the human labels; report agreement.
4. **Gate on the human ceiling.** If the judge disagrees with humans more than
   the humans disagree with each other, the judge is not ready to gate a release.

The judge is a model, a prompt, and a version. Record all three.

## The release gate

- Freeze a baseline: the previous release's pass rate on the held-out split.
- Run the candidate on the same cases.
- Compare with a paired bootstrap; block only when the regression is real.
- Require the held-out split to be unchanged for the comparison.
- Require at least 10 held-out cases. Below that the interval is noise. The
  synthetic demo uses 3 and says so.
- Require the same judge on both sides. If the judge changed, re-score the
  baseline; a new judge is a new measurement.
- Reject a result that contradicts its case: a refusal verdict on an answer
  case, an answer verdict on a refusal case, or a score that disagrees with
  `correct` / `incorrect`.
- A model or prompt change is a release, not a config edit.

The gate is allowed to be slow. The PR gate is not.

## The correction path

Every human edit, override, or review is a labelled pair:

- The agent's draft.
- The human's answer.
- The reason for the change.

That pair goes into the held-out set after review. The boundary moves from
production evidence instead of someone guessing at it.

## What the OSS repo implements

- The case and result vocabulary.
- The split and the verdicts.
- A runner trait and a judge trait.
- A gate that compares a candidate to a frozen baseline.
- A synthetic example set with no customer data.

Try it:

```bash
just eval-demo
# or:
api-gateway eval gate --cases cases.json --baseline baseline.json --candidate candidate.json
```

Pass `--min-cases` when the held-out set is smaller than the default 10; the
demo uses 3 and calls the comparison directly. The demo prints the per-case
verdicts and the held-out gate. It is synthetic on purpose: real cases belong to
the private integration.

## What stays private

- The real cases and the customer's data.
- The prompts, the tools, and the run configuration.
- The judge prompt, the human labels, and the acceptance threshold.
- The cost model and the decision to charge.

The contract crosses the boundary. The data does not.
