//! The inputs and receipt of the single record-note operation.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use super::approval::{ActionIntent, hex};

pub const JOB_TYPE: &str = "records.note.create";
pub const SCOPE: &str = "records:note:write";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordNote {
    pub record_id: Uuid,
    pub note_id: Uuid,
    pub text: String,
}

impl RecordNote {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let note = Self::deserialize(value).ok()?;
        (!note.record_id.is_nil()
            && !note.note_id.is_nil()
            && !note.text.trim().is_empty()
            && note.text.len() <= 2_048
            && !note.text.contains('\0'))
        .then_some(note)
    }

    pub fn text_hash(&self) -> String {
        hex(&Sha256::digest(self.text.as_bytes()).into())
    }
}

/// The committed target result. This carries identifiers and digests only.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NoteReceipt {
    pub note_id: Uuid,
    pub record_id: Uuid,
    pub tenant_id: String,
    pub customer_id: String,
    pub subject: String,
    pub job_id: Uuid,
    pub action_id: String,
    pub payload_hash: String,
    pub text_hash: String,
    #[serde(with = "time::serde::rfc3339")]
    pub committed_at: OffsetDateTime,
}

impl NoteReceipt {
    pub fn matches(
        &self,
        action: &ActionIntent,
        tenant: &str,
        customer: &str,
        subject: &str,
    ) -> bool {
        action.tool_name == JOB_TYPE
            && self.job_id == action.job_id
            && self.action_id == action.id.as_str()
            && self.payload_hash == hex(&action.payload_hash)
            && self.tenant_id == tenant
            && self.customer_id == customer
            && self.subject == subject
            && RecordNote::parse(&action.arguments).is_some_and(|note| {
                self.record_id == note.record_id
                    && self.note_id == note.note_id
                    && self.text_hash == note.text_hash()
            })
    }
}
