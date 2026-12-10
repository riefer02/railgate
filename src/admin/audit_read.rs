use crate::audit::DataAuditEntry;
use sqlx::{PgPool, Row as _};
use time::OffsetDateTime;

use super::{
    AdminError, AdminService, AuditEntry, CursorKind, Page, PageRequest, audit,
    decode_timestamp_cursor, encode_timestamp_cursor, finish_page, invalid_cursor,
};

/// Rows deleted per statement. Each batch releases and re-acquires the chain
/// lock, so a large retention pass does not monopolise it.
const AUDIT_PRUNE_BATCH: i64 = 10_000;

/// Deletes audit rows older than the retention window. Called at boot and
/// on a timer; a zero window means "keep everything".
pub(crate) async fn prune_audit(
    pool: &PgPool,
    retention: std::time::Duration,
) -> Result<u64, AdminError> {
    if retention.is_zero() {
        return Ok(0);
    }

    let seconds = i64::try_from(
        retention
            .as_secs()
            .min(100 * 365 * 86_400),
    )
    .unwrap_or(100 * 365 * 86_400);
    let cutoff = OffsetDateTime::now_utc() - time::Duration::seconds(seconds);

    // Prune under the chain lock and only as a strict id prefix: everything
    // before the oldest row that is still inside the window. Deleting by
    // `occurred_at` alone can remove a middle row if a replica's clock (or an
    // outbox replay) ordered timestamps differently from ids, and a hole in
    // the chain is indistinguishable from tampering to `verify`. Batches
    // release the advisory lock between statements: an unbounded DELETE held
    // it for the whole range and blocked every audit write.
    let mut removed = 0_u64;

    loop {
        let mut transaction = pool
            .begin()
            .await
            .map_err(AdminError::Store)?;

        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(audit::AUDIT_CHAIN_LOCK)
            .execute(&mut *transaction)
            .await
            .map_err(AdminError::Store)?;

        let result = sqlx::query(
            "DELETE FROM audit_events
             WHERE id IN (
                 SELECT id FROM audit_events
                 WHERE id < COALESCE(
                     (SELECT MIN(id) FROM audit_events WHERE occurred_at >= $1),
                     (SELECT MAX(id) + 1 FROM audit_events)
                 )
                 ORDER BY id
                 LIMIT $2
             )",
        )
        .bind(cutoff)
        .bind(AUDIT_PRUNE_BATCH)
        .execute(&mut *transaction)
        .await
        .map_err(AdminError::Store)?;

        let deleted = result.rows_affected();
        removed += deleted;

        transaction
            .commit()
            .await
            .map_err(AdminError::Store)?;

        if deleted < AUDIT_PRUNE_BATCH as u64 {
            break;
        }
    }

    Ok(removed)
}

impl AdminService {
    pub(crate) async fn list_audit(
        &self,
        page: PageRequest,
    ) -> Result<Page<AuditEntry>, AdminError> {
        let (after_at, after_id) = match page.cursor() {
            Some(cursor) => {
                let (at, id) = decode_timestamp_cursor(CursorKind::Audit, cursor)?;
                let id = id
                    .parse::<i64>()
                    .map_err(|_| invalid_cursor())?;
                (Some(at), Some(id))
            }
            None => (None, None),
        };

        let rows = sqlx::query(
            "SELECT id, occurred_at, actor, action, subject, source_ip, request_id
             FROM audit_events
             WHERE ($1::timestamptz IS NULL OR (occurred_at, id) < ($1, $2))
             ORDER BY occurred_at DESC, id DESC
             LIMIT $3",
        )
        .bind(after_at)
        .bind(after_id)
        .bind(i64::from(page.limit.saturating_add(1)))
        .fetch_all(&self.pool)
        .await
        .map_err(AdminError::Store)?;

        let entries = rows
            .into_iter()
            .map(|row| {
                Ok(AuditEntry {
                    occurred_at: row
                        .try_get("occurred_at")
                        .map_err(AdminError::Store)?,
                    id: row
                        .try_get("id")
                        .map_err(AdminError::Store)?,
                    actor: row
                        .try_get("actor")
                        .map_err(AdminError::Store)?,
                    action: row
                        .try_get("action")
                        .map_err(AdminError::Store)?,
                    subject: row
                        .try_get("subject")
                        .map_err(AdminError::Store)?,
                    source_ip: row
                        .try_get("source_ip")
                        .map_err(AdminError::Store)?,
                    request_id: row
                        .try_get("request_id")
                        .map_err(AdminError::Store)?,
                })
            })
            .collect::<Result<Vec<_>, AdminError>>()?;

        Ok(finish_page(entries, page.limit, |entry| {
            encode_timestamp_cursor(CursorKind::Audit, entry.occurred_at, &entry.id.to_string())
        }))
    }

    pub(crate) async fn list_data_audit(
        &self,
        page: PageRequest,
        since: Option<OffsetDateTime>,
        tenant_id: Option<&str>,
    ) -> Result<Page<DataAuditEntry>, AdminError> {
        let (after_at, after_id) = match page.cursor() {
            Some(cursor) => {
                let (at, id) = decode_timestamp_cursor(CursorKind::DataAudit, cursor)?;
                let id = id
                    .parse::<i64>()
                    .map_err(|_| invalid_cursor())?;
                (Some(at), Some(id))
            }
            None => (None, None),
        };

        let rows = sqlx::query(
            "SELECT id, occurred_at, tenant_id, subject, assistant, auth_method, mcp_method,
                    route_id, tool_name, decision, status, latency_ms, request_id, token_id,
                    run_id, sequence_rule, trace_id, span_id, detail
             FROM data_audit_events
             WHERE ($1::timestamptz IS NULL OR (occurred_at, id) < ($1, $2))
               AND ($3::timestamptz IS NULL OR occurred_at >= $3)
               AND ($4::text IS NULL OR tenant_id = $4)
             ORDER BY occurred_at DESC, id DESC
             LIMIT $5",
        )
        .bind(after_at)
        .bind(after_id)
        .bind(since)
        .bind(tenant_id)
        .bind(i64::from(page.limit.saturating_add(1)))
        .fetch_all(&self.pool)
        .await
        .map_err(AdminError::Store)?;

        let entries = rows
            .into_iter()
            .map(|row| DataAuditEntry::from_row(row).map_err(AdminError::Store))
            .collect::<Result<Vec<_>, AdminError>>()?;

        Ok(finish_page(entries, page.limit, |entry| {
            encode_timestamp_cursor(
                CursorKind::DataAudit,
                entry.event.occurred_at,
                &entry.id.to_string(),
            )
        }))
    }
}
