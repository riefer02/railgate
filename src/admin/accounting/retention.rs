use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    admin::{Actor, AdminError, AdminService, audit},
    audit::is_provenance_id,
    canonical::canonical_json,
};

impl AdminService {
    pub(super) async fn record_invoice_coverage(
        &self,
        actor: &Actor,
        tenant: &str,
        from: &str,
        evidence_ref: &str,
    ) -> Result<Value, AdminError> {
        let first_day =
            time::Date::parse(from, &time::format_description::well_known::Iso8601::DATE).map_err(
                |_| AdminError::Invalid("use a coverage date in YYYY-MM-DD format".to_owned()),
            )?;
        if !is_provenance_id(evidence_ref) {
            return Err(AdminError::Invalid(
                "enter a valid coverage evidence identifier".to_owned(),
            ));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        super::lock_artifact_period(&mut tx, tenant, true).await?;
        sqlx::query(
            "INSERT INTO call_invoice_coverage (tenant_id, first_day) VALUES ($1, $2)
             ON CONFLICT (tenant_id) DO UPDATE SET first_day = EXCLUDED.first_day",
        )
        .bind(tenant)
        .bind(first_day)
        .execute(&mut *tx)
        .await
        .map_err(AdminError::Store)?;
        audit::insert(
            &mut tx,
            actor,
            "invoice.record_coverage",
            tenant,
            &json!({
                "first_day": first_day.to_string(), "evidence_ref": evidence_ref,
            }),
        )
        .await
        .map_err(AdminError::Store)?;
        tx.commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(json!({"tenant_id": tenant, "first_complete_day": first_day.to_string()}))
    }

    pub(super) async fn set_ledger_retention(
        &self,
        actor: &Actor,
        tenant: &str,
        days: i32,
    ) -> Result<Value, AdminError> {
        if !(30..=36_500).contains(&days) {
            return Err(AdminError::Invalid(
                "retention must be 30 through 36500 days".to_owned(),
            ));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        sqlx::query(
            "INSERT INTO tenant_ledger_retention (tenant_id, days) VALUES ($1, $2)
             ON CONFLICT (tenant_id) DO UPDATE SET days = EXCLUDED.days",
        )
        .bind(tenant)
        .bind(days)
        .execute(&mut *tx)
        .await
        .map_err(AdminError::Store)?;
        audit::insert(
            &mut tx,
            actor,
            "retention.set",
            tenant,
            &json!({"days": days}),
        )
        .await
        .map_err(AdminError::Store)?;
        tx.commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(json!({"tenant_id": tenant, "retention_days": days}))
    }

    pub(crate) async fn export_invoice_inputs(
        &self,
        actor: &Actor,
        tenant: &str,
        principal: &str,
        run: &str,
    ) -> Result<Value, AdminError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(AdminError::Store)?;
        let (last_seq, last_hash): (i64, Vec<u8>) = sqlx::query_as(
            "SELECT last_seq, last_hash FROM run_state
             WHERE tenant_id = $1 AND principal = $2 AND run_id = $3 FOR UPDATE",
        )
        .bind(tenant)
        .bind(principal)
        .bind(run)
        .fetch_optional(&mut *tx)
        .await
        .map_err(AdminError::Store)?
        .ok_or_else(|| AdminError::NotFound {
            entity: "run",
            id: run.to_owned(),
        })?;
        let existing = sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object('manifest_id', id, 'exported_at', exported_at,
                'sha256', encode(payload_sha256, 'hex'), 'payload', payload)
             FROM invoice_input_exports
             WHERE tenant_id = $1 AND principal = $2 AND run_id = $3 AND last_hash = $4",
        )
        .bind(tenant)
        .bind(principal)
        .bind(run)
        .bind(&last_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(AdminError::Store)?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
        let payload: Value = sqlx::query_scalar(include_str!("invoice-input-export.sql"))
            .bind(tenant)
            .bind(principal)
            .bind(run)
            .bind(last_seq)
            .bind(&last_hash)
            .fetch_optional(&mut *tx)
            .await
            .map_err(AdminError::Store)?
            .ok_or_else(|| AdminError::Conflict {
                message: "ledger facts do not match the current run head".to_owned(),
            })?;
        let manifest: Value = sqlx::query_scalar(
            "INSERT INTO invoice_input_exports (tenant_id, principal, run_id, last_hash, payload, payload_sha256)
             VALUES ($1, $2, $3, $4, $5, sha256(convert_to($5, 'UTF8')))
             RETURNING jsonb_build_object('manifest_id', id, 'exported_at', exported_at,
                'sha256', encode(payload_sha256, 'hex'), 'payload', payload)",
        )
        .bind(tenant).bind(principal).bind(run).bind(last_hash).bind(canonical_json(&payload))
        .fetch_one(&mut *tx).await.map_err(AdminError::Store)?;
        audit::insert(
            &mut tx,
            actor,
            "invoice.export_inputs",
            run,
            &json!({
            "tenant_id": tenant, "manifest_id": manifest["manifest_id"], "sha256": manifest["sha256"],
            }),
        )
        .await
        .map_err(AdminError::Store)?;
        tx.commit()
            .await
            .map_err(AdminError::Store)?;
        Ok(manifest)
    }

    pub(super) async fn invoice_input_export(&self, manifest: Uuid) -> Result<Value, AdminError> {
        sqlx::query_scalar(
            "SELECT jsonb_build_object('manifest_id', id, 'exported_at', exported_at,
                'sha256', encode(payload_sha256, 'hex'), 'payload', payload)
             FROM invoice_input_exports WHERE id = $1::text::uuid",
        )
        .bind(manifest.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(AdminError::Store)?
        .ok_or_else(|| AdminError::NotFound {
            entity: "export manifest",
            id: manifest.to_string(),
        })
    }
}
