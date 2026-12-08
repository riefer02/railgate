//! The durable `runtime.job.*` event vocabulary.
//!
//! These strings are written into the append-only evidence record, so they are
//! a wire contract: rename one only with a migration, and never construct one
//! with `format!` from a free-form state. The envelope carries
//! `schema_version`; this module is the Rust-side registry for the event name.

pub const JOB_ACCEPTED: &str = "runtime.job.accepted";
pub const JOB_STARTED: &str = "runtime.job.started";
pub const JOB_PROGRESS: &str = "runtime.job.progress";
pub const JOB_RETRY: &str = "runtime.job.retry";
pub const JOB_SUCCEEDED: &str = "runtime.job.succeeded";
pub const JOB_FAILED: &str = "runtime.job.failed";
pub const JOB_CANCELLED: &str = "runtime.job.cancelled";

pub const APPROVAL_REQUESTED: &str = "runtime.job.approval_requested";
pub const APPROVAL_CONSUMED: &str = "runtime.job.approval_consumed";
pub const APPROVAL_OUTCOME: &str = "runtime.job.approval_outcome";
pub const APPROVAL_EXPIRED: &str = "runtime.job.approval_expired";
pub const APPROVAL_GRANTED: &str = "runtime.job.approval_granted";
pub const APPROVAL_DENIED: &str = "runtime.job.approval_denied";
pub const APPROVAL_ITEM_GRANTED: &str = "runtime.job.approval_item_granted";
pub const APPROVAL_ITEM_DENIED: &str = "runtime.job.approval_item_denied";
pub const APPROVAL_REVOKED: &str = "runtime.job.approval_revoked";

/// The terminal event for a job outcome. Anything not recognised is a failure,
/// which is the safe side of the evidence record.
pub fn for_outcome(outcome: &str) -> &'static str {
    match outcome {
        "succeeded" => JOB_SUCCEEDED,
        "cancelled" => JOB_CANCELLED,
        _ => JOB_FAILED,
    }
}
