use serde_json::{Value, json};

/// The reference connector stores summaries as text and field selections as
/// JSON objects. Both adapters cite the allowed attempts for the source read.
pub(crate) enum OutputAdapter {
    Summary,
    Extraction,
}

impl OutputAdapter {
    pub(crate) fn for_outcome(outcome: &str) -> Self {
        Self::for_extraction(outcome.starts_with('{'))
    }

    pub(crate) fn for_extraction(is_extraction: bool) -> Self {
        if is_extraction {
            Self::Extraction
        } else {
            Self::Summary
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Extraction => "extraction",
        }
    }

    /// Project the answer into the daily rule contract. A malformed extraction
    /// still gets a rules verdict and remains billable as a delivered output.
    pub(super) fn answer(&self, outcome: &str) -> Value {
        match self {
            Self::Summary => json!({"summary": outcome}),
            Self::Extraction => serde_json::from_str::<Value>(outcome)
                .ok()
                .filter(|value| value.get("fields").is_some())
                .unwrap_or_else(|| json!({"fields": null})),
        }
    }

    pub(super) fn observation(&self, outcome: &str, source: &Value) -> Value {
        json!({
            "artifact_id": source["artifact_id"],
            "output": self.answer(outcome),
            "evidence_refs": source["evidence_refs"],
        })
    }
}
