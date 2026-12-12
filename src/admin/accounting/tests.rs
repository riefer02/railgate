use super::*;
use crate::{
    ledger::{self, LedgerCall, LedgerContext, RunKey},
    mcp::SequencePolicy,
};

#[test]
fn attribution_bounds_default_to_the_configured_window() {
    let (from, to) = attribution_bounds(None, None, 90).expect("default window");
    let from = from.expect("lower bound");
    let to = to.expect("upper bound");
    assert_eq!(to - from, time::Duration::days(90));

    let (from, to) = attribution_bounds(None, None, 0).expect("unbounded");
    assert!(from.is_none());
    assert!(to.is_some(), "the upper bound is still now");
}

#[test]
fn attribution_bounds_require_a_forward_pair() {
    assert!(
        attribution_bounds(Some("2026-01-01T00:00:00Z"), None, 90).is_err(),
        "a lone lower bound is ambiguous"
    );
    assert!(
        attribution_bounds(
            Some("2026-02-01T00:00:00Z"),
            Some("2026-01-01T00:00:00Z"),
            90
        )
        .is_err(),
        "the window must move forward"
    );

    let (from, to) = attribution_bounds(
        Some("2026-01-01T00:00:00Z"),
        Some("2026-02-01T00:00:00Z"),
        90,
    )
    .expect("explicit pair");
    assert!(from.is_some() && to.is_some());
}

pub(super) async fn fixture() -> Option<(sqlx::PgPool, AdminService, Actor, BatchKey)> {
    let pool = crate::testing::pg_pool().await?;
    let service = AdminService::new(
        pool.clone(),
        std::sync::Arc::new(crate::auth::KeyVerifier::new(
            crate::config::SecretString::new("pepper"),
        )),
        crate::routing::test_routing(),
        std::sync::Arc::new(crate::auth::store::InMemoryApiKeyStore::default()),
        std::time::Duration::from_secs(30),
        false,
    );
    let actor = Actor::local("operator-test");
    let tenant = crate::testing::unique("accounting");
    service
        .create_tenant(&actor, &tenant)
        .await
        .unwrap();
    Some((
        pool,
        service,
        actor,
        BatchKey {
            tenant,
            principal: "oauth:fixture".to_owned(),
            batch: "batch".to_owned(),
        },
    ))
}

pub(super) fn call_context(key: &BatchKey, run: &str) -> LedgerContext {
    LedgerContext {
        run: RunKey::new(&key.tenant, &key.principal, run),
        subject: Some("fixture".to_owned()),
        assistant: None,
        auth_method: "oauth".to_owned(),
        route_id: "fixture".to_owned(),
        request_id: Some("request-1".to_owned()),
        token_id: None,
        detail: json!({}),
        request_bytes: Some(12),
    }
}

pub(super) fn call(cost_micros: u64) -> LedgerCall {
    LedgerCall {
        tool_name: "lookup".to_owned(),
        cost_micros,
    }
}

fn artifact(kind: &str, status: ArtifactStatus) -> NewArtifact<'_> {
    NewArtifact {
        kind,
        status,
        billing_unit: None,
        reason: None,
        handoff: None,
        external_ref: None,
        job_id: None,
    }
}

#[tokio::test]
async fn attribution_counts_each_attempt_once_and_links_the_artifact_after_retention() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use std::{sync::Arc, time::Duration};
    use tower::ServiceExt;

    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let mut context = call_context(&key, "provenance");
    context.detail = json!({"provenance": {
        "source": "asserted", "model_id": "reference/model-v1",
        "prompt_revision": "summary-v2", "policy_version": "tools-v3",
    }});
    ledger::record_calls(
        &pool,
        &SequencePolicy::default(),
        &context,
        &[call(60), call(40)],
    )
    .await
    .unwrap();
    let artifact = service
        .register_artifact(&actor, &key, artifact("summary", ArtifactStatus::Produced))
        .await
        .unwrap()
        .parse()
        .unwrap();
    service
        .record_artifact_attempt(&actor, &key, "provenance", 1, Some(artifact))
        .await
        .unwrap();
    context.detail = json!({});
    ledger::record_calls(&pool, &SequencePolicy::default(), &context, &[call(5)])
        .await
        .unwrap();

    let service = Arc::new(service);
    let system = Arc::new(
        crate::admin::health::SystemHealth::new(
            crate::testing::empty_state(),
            Arc::clone(&service),
            time::OffsetDateTime::now_utc(),
            crate::config::AppEnvironment::Development,
            None,
            None,
            false,
        )
        .expect("system health"),
    );
    let app = super::super::http::router(
        service,
        system,
        Arc::new(vec![crate::config::AdminToken {
            name: "auditor".to_owned(),
            token: crate::config::SecretString::new("auditor-token-0123"),
            scopes: ["audit:read".to_owned()].into(),
        }]),
        Duration::from_secs(5),
        Arc::new(crate::net::TrustedProxies::default()),
        0,
        90,
    );
    let uri = format!("/v1/accounting/attribution?tenant={}", key.tenant);
    let get = |uri: String| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer auditor-token-0123")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let response = get(format!("{uri}&limit=1")).await;
    assert_eq!(
        response["items"],
        json!([{
            "model_id": null, "prompt_revision": null,
            "attempts": 1, "artifacts": 0, "cost_micros": "5",
        }]),
    );
    let cursor = response["next_cursor"]
        .as_str()
        .unwrap();
    let response = get(format!("{uri}&limit=1&cursor={cursor}")).await;
    assert_eq!(
        response,
        json!({"items": [{
            "model_id": "reference/model-v1", "prompt_revision": "summary-v2",
            "attempts": 2, "artifacts": 1, "cost_micros": "100",
        }], "next_cursor": null})
    );

    let expected = (
        "reference/model-v1".to_owned(),
        "summary-v2".to_owned(),
        "tools-v3".to_owned(),
    );
    for query in [
        "SELECT model_id, prompt_revision, policy_version FROM call_ledger WHERE tenant_id = $1 AND seq = 1",
        "SELECT model_id, prompt_revision, policy_version FROM artifact_attempts WHERE tenant_id = $1 AND seq = 1",
    ] {
        let fields: (String, String, String) = sqlx::query_as(query)
            .bind(&key.tenant)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fields, expected);
    }
    let invalid = sqlx::query(
        "UPDATE artifact_attempts SET policy_version = 'bad version' WHERE tenant_id = $1",
    )
    .bind(&key.tenant)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        invalid
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23514"),
    );
    let source: String = sqlx::query_scalar(
        "SELECT detail->>'provenance_source' FROM audit_events
         WHERE action = 'artifact.record_attempt' AND detail->>'tenant_id' = $1",
    )
    .bind(&key.tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(source, "asserted");

    ledger::delete_run_for_test(&pool, &key.tenant, "provenance").await;
    let response = get(format!("{uri}&artifact={artifact}")).await;
    assert_eq!(
        response,
        json!({"items": [{
            "model_id": "reference/model-v1", "prompt_revision": "summary-v2",
            "attempts": 1, "artifacts": 1, "cost_micros": "60",
        }], "next_cursor": null})
    );
    println!("Seeded attribution tenant: {}", key.tenant);
}

#[tokio::test]
async fn artifacts_preserve_attempt_gaps_and_known_cost_after_ledger_retention() {
    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let context = call_context(&key, "first");
    let policy = SequencePolicy {
        max_calls: Some(1),
        ..Default::default()
    };
    ledger::record_calls(&pool, &policy, &context, &[call(60), call(90)])
        .await
        .unwrap();
    ledger::record_calls(&pool, &policy, &call_context(&key, "retry"), &[call(40)])
        .await
        .unwrap();
    let a = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                external_ref: Some("result-a"),
                ..artifact("summary", ArtifactStatus::Produced)
            },
        )
        .await
        .unwrap()
        .parse()
        .unwrap();
    let b = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                external_ref: Some("result-b"),
                ..artifact("summary", ArtifactStatus::Produced)
            },
        )
        .await
        .unwrap()
        .parse()
        .unwrap();
    service
        .record_artifact_attempt(&actor, &key, "first", 1, Some(a))
        .await
        .unwrap();
    service
        .record_artifact_attempt(&actor, &key, "first", 2, Some(a))
        .await
        .unwrap();
    service
        .record_artifact_attempt(&actor, &key, "retry", 1, Some(b))
        .await
        .unwrap();
    assert!(
        service
            .record_artifact_attempt(&actor, &key, "retry", 1, Some(b))
            .await
            .is_err()
    );
    let report = service
        .artifact_report(&key)
        .await
        .unwrap();
    assert_eq!(report["totals"]["attempts"], 3);
    assert_eq!(report["totals"]["artifacts"], 2);
    assert_eq!(report["totals"]["attempt_gap"], 1);
    assert_eq!(report["totals"]["cost_micros"], "100");
    assert!(
        report["totals"]["cost_per_artifact_micros"]
            .as_str()
            .unwrap()
            .starts_with("50.")
    );
    let first = report["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == a.to_string())
        .unwrap();
    assert_eq!(first["attempts"], 2);
    assert_eq!(first["cost_micros"], "60");
    sqlx::query("DELETE FROM call_ledger WHERE tenant_id = $1")
        .bind(&key.tenant)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        service
            .artifact_report(&key)
            .await
            .unwrap(),
        report
    );
}

#[tokio::test]
async fn concurrent_runs_share_a_principal_ceiling_and_keep_the_run_policy() {
    let Some((pool, _, _, key)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO principal_spend_limits VALUES ($1, $2, (now() AT TIME ZONE 'UTC')::date, 10)",
    )
    .bind(&key.tenant)
    .bind(&key.principal)
    .execute(&pool)
    .await
    .unwrap();
    let first = call_context(&key, "first");
    let second = call_context(&key, "second");
    let policy = SequencePolicy {
        max_calls: Some(1),
        ..Default::default()
    };
    let calls = [call(7)];
    let (a, b) = tokio::join!(
        ledger::record_calls(&pool, &policy, &first, &calls),
        ledger::record_calls(&pool, &policy, &second, &calls)
    );
    assert_ne!(
        a.is_ok(),
        b.is_ok(),
        "exactly one competing run can spend seven"
    );
    let winning_run = if a.is_ok() { first } else { second };
    let second_decision = ledger::record_calls(&pool, &policy, &winning_run, &calls)
        .await
        .unwrap();
    assert!(!second_decision[0].is_allowed());
    assert!(
        ledger::record_calls(&pool, &policy, &call_context(&key, "third"), &[call(4)])
            .await
            .is_err()
    );
    assert!(
        ledger::record_calls(&pool, &policy, &call_context(&key, "fourth"), &[call(3)])
            .await
            .unwrap()[0]
            .is_allowed()
    );
    let charged: i64 =
        sqlx::query_scalar("SELECT spent_micros FROM principal_daily_spend WHERE tenant_id=$1")
            .bind(&key.tenant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(charged, 10);
}

#[tokio::test]
async fn adding_an_effective_price_keeps_closed_invoices_and_chains_reproducible() {
    let Some((pool, service, _, key)) = fixture().await else {
        return;
    };
    let context = call_context(&key, "current");
    ledger::record_calls(&pool, &SequencePolicy::default(), &context, &[call(27)])
        .await
        .unwrap();
    let before = ledger::verify_run(&pool, &context.run)
        .await
        .unwrap()
        .verified;
    let day = "2026-01-02";
    let mut period = InvoicePeriod {
        tenant: key.tenant.clone(),
        unit: UnitKind::Artifact,
        from: day.to_owned(),
        through: day.to_owned(),
        invoice_day: day.to_owned(),
    };
    sqlx::query(
        "INSERT INTO artifacts (tenant_id, principal, batch_id, kind, status, produced_at)
                 VALUES ($1, $2, 'fixture', 'summary', 'produced', '2026-01-02T12:00:00Z')",
    )
    .bind(&key.tenant)
    .bind(&key.principal)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO unit_prices VALUES ($1,'artifact','2026-01-01','USD',18,'2026-01-01T00:00:00Z')")
        .bind(&key.tenant).execute(&pool).await.unwrap();
    let prior = service
        .invoice(&period, None, std::time::Duration::ZERO)
        .await
        .unwrap();
    sqlx::query("INSERT INTO unit_prices VALUES ($1,'artifact','2026-01-03','USD',25,'2026-01-03T00:00:00Z')")
        .bind(&key.tenant).execute(&pool).await.unwrap();
    assert_eq!(
        service
            .invoice(&period, None, std::time::Duration::ZERO)
            .await
            .unwrap(),
        prior
    );
    assert_eq!(prior["units"], "1");
    assert_eq!(prior["total_micros"], "18");
    period.invoice_day = "2026-01-03".to_owned();
    assert_eq!(
        service
            .invoice(&period, None, std::time::Duration::ZERO)
            .await
            .unwrap()["total_micros"],
        "25"
    );
    let after = ledger::verify_run(&pool, &context.run)
        .await
        .unwrap();
    assert_eq!(after.verified, before);
    assert!(after.broken.is_none());
}

#[tokio::test]
async fn a_closed_call_invoice_survives_pruned_facts() {
    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let context = call_context(&key, "invoice-run");
    ledger::record_calls(&pool, &SequencePolicy::default(), &context, &[call(1)])
        .await
        .unwrap();
    let day: String = sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'UTC')::date - 2)::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE call_ledger SET occurred_at = $2::text::date::timestamp AT TIME ZONE 'UTC' WHERE tenant_id = $1")
        .bind(&key.tenant).bind(&day).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO unit_prices VALUES ($1, 'call', $2::text::date, 'USD', 7, $2::text::date::timestamp AT TIME ZONE 'UTC')")
        .bind(&key.tenant).bind(&day).execute(&pool).await.unwrap();
    let mut period = InvoicePeriod {
        tenant: key.tenant,
        unit: UnitKind::Call,
        from: day.clone(),
        through: day.clone(),
        invoice_day: day,
    };
    let retained = std::time::Duration::from_secs(90 * 86_400);
    service
        .record_invoice_coverage(&actor, &period.tenant, &period.from, "fixture-check")
        .await
        .unwrap();
    let (first, replay) = tokio::join!(
        service.invoice(&period, Some(&actor), retained),
        service.invoice(&period, Some(&actor), retained),
    );
    let closed = first.unwrap();
    assert_eq!(closed, replay.unwrap());
    assert_eq!(closed["total_micros"], "7");
    sqlx::query("DELETE FROM call_ledger WHERE tenant_id = $1")
        .bind(&period.tenant)
        .execute(&pool)
        .await
        .unwrap();
    let expired = std::time::Duration::from_secs(86_400);
    assert_eq!(
        service
            .invoice(&period, None, expired)
            .await
            .unwrap(),
        closed
    );
    period.through = "2000-01-02".to_owned();
    period.from = period.through.clone();
    assert!(
        service
            .invoice(&period, None, expired)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn expired_runs_require_a_manifest_for_the_current_head() {
    use sha2::Digest as _;
    use std::time::Duration;

    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let job = uuid::Uuid::new_v4();
    let run = job.to_string();
    let context = call_context(&key, &run);
    service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                job_id: Some(job),
                ..artifact("summary", ArtifactStatus::Produced)
            },
        )
        .await
        .unwrap();
    ledger::record_calls(&pool, &SequencePolicy::default(), &context, &[call(3)])
        .await
        .unwrap();
    let old = service
        .export_invoice_inputs(&actor, &key.tenant, &key.principal, &run)
        .await
        .unwrap();
    ledger::record_calls(&pool, &SequencePolicy::default(), &context, &[call(7)])
        .await
        .unwrap();
    sqlx::query(
        "UPDATE run_state SET updated_at = now() - interval '40 days' WHERE tenant_id = $1",
    )
    .bind(&key.tenant)
    .execute(&pool)
    .await
    .unwrap();

    let manifest = crate::admin::ledger_anchors::TestManifest::new();
    manifest
        .anchor(&pool, &context.run)
        .await;

    assert!(
        service
            .set_ledger_retention(&actor, &key.tenant, 29)
            .await
            .is_err()
    );
    service
        .set_ledger_retention(&actor, &key.tenant, 60)
        .await
        .unwrap();
    let audited: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'retention.set' AND subject = $1
         ORDER BY id DESC LIMIT 1",
    )
    .bind(&key.tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        audited["days"], 60,
        "the audit row must record the new retention window"
    );
    manifest
        .prune(&pool, &key.tenant, Duration::ZERO)
        .await;
    let refused = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM ledger_retention_refusals WHERE tenant_id = $1",
        )
        .bind(&key.tenant)
        .fetch_one(&pool)
    };
    assert_eq!(refused().await.unwrap(), 0);

    service
        .set_ledger_retention(&actor, &key.tenant, 30)
        .await
        .unwrap();
    manifest
        .prune(&pool, &key.tenant, Duration::ZERO)
        .await;
    manifest
        .prune(&pool, &key.tenant, Duration::ZERO)
        .await;
    assert_eq!(refused().await.unwrap(), 1);
    assert_eq!(
        ledger::verify_run(&pool, &context.run)
            .await
            .unwrap()
            .verified,
        2
    );

    let (left, right) = tokio::join!(
        service.export_invoice_inputs(&actor, &key.tenant, &key.principal, &run),
        service.export_invoice_inputs(&actor, &key.tenant, &key.principal, &run),
    );
    let export = left.unwrap();
    assert_eq!(export, right.unwrap());
    assert_ne!(export["manifest_id"], old["manifest_id"]);
    let payload = export["payload"].as_str().unwrap();
    assert_eq!(
        export["sha256"],
        hex::encode(sha2::Sha256::digest(payload.as_bytes()))
    );
    let facts: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(facts["calls"].as_array().unwrap().len(), 2);
    assert_eq!(facts["artifacts"][0]["runtime_job_id"], run);

    assert!(
        manifest
            .prune(&pool, &key.tenant, Duration::ZERO)
            .await
            >= 1
    );
    assert!(matches!(
        ledger::verify_run(&pool, &context.run).await,
        Err(ledger::LedgerError::NotFound(_))
    ));
    let manifest = export["manifest_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        service
            .invoice_input_export(manifest)
            .await
            .unwrap(),
        export
    );
    let exported_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'invoice.export_inputs' AND subject = $1",
    )
    .bind(&run)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(exported_count, 2, "one audit event per exported head");
}

#[tokio::test]
async fn widening_retention_cannot_close_a_legacy_period_with_missing_inputs() {
    use std::time::Duration;

    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let day: String = sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'UTC')::date - 120)::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO unit_prices
         VALUES ($1, 'call', $2::text::date, 'USD', 7, $2::text::date::timestamp AT TIME ZONE 'UTC')",
    )
    .bind(&key.tenant)
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap();
    service
        .set_ledger_retention(&actor, &key.tenant, 180)
        .await
        .unwrap();
    let period = InvoicePeriod {
        tenant: key.tenant,
        unit: UnitKind::Call,
        from: day.clone(),
        through: day.clone(),
        invoice_day: day,
    };
    assert!(
        service
            .invoice(&period, Some(&actor), Duration::from_secs(90 * 86_400))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn retention_rollback_refuses_to_drop_archive_only_inputs() {
    let Some(pool) = crate::testing::pg_pool().await else {
        return;
    };
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(
        "CREATE TEMP TABLE call_ledger (id bigint, tenant_id text, principal text, run_id text);
         CREATE TEMP TABLE invoice_input_exports (id bigint);
         CREATE TEMP TABLE ledger_retention_refusals (id bigint);
         CREATE TEMP TABLE tenant_ledger_retention (id bigint);
         CREATE TEMP VIEW archived_invoice_calls AS SELECT 1::bigint AS id,
             'tenant'::text AS tenant_id, 'principal'::text AS principal, 'run'::text AS run_id;",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let result = sqlx::raw_sql(include_str!(
        "../../../migrations/20261206123000_invoice_input_retention.down.sql"
    ))
    .execute(&mut *tx)
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("only retained ledger inputs")
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn closing_waits_for_inflight_artifact_registrations() {
    use std::time::Duration;

    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };
    let day: String = sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'UTC')::date - 1)::text")
        .fetch_one(&pool)
        .await
        .unwrap();

    let insert = "INSERT INTO artifacts (tenant_id, principal, batch_id, kind, status, produced_at)
                  VALUES ($1, 'fixture', 'batch', 'summary', 'produced', $2::text::date::timestamp AT TIME ZONE 'UTC')";
    let mut writer = pool.begin().await.unwrap();
    lock_artifact_period(&mut writer, &key.tenant, false)
        .await
        .unwrap();
    sqlx::query(insert)
        .bind(&key.tenant)
        .bind(&day)
        .execute(&mut *writer)
        .await
        .unwrap();
    let score = sqlx::query("SELECT score_quality_day($1, $2::text::date, '[]'::jsonb)")
        .bind(&key.tenant)
        .bind(&day)
        .execute(&pool);
    tokio::pin!(score);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut score)
            .await
            .is_err()
    );
    writer.commit().await.unwrap();
    assert!(
        score
            .await
            .unwrap_err()
            .to_string()
            .contains("observations must cover")
    );

    sqlx::query(
        "INSERT INTO unit_prices VALUES ($1, 'artifact', $2::text::date, 'USD', 7,
        $2::text::date::timestamp AT TIME ZONE 'UTC')",
    )
    .bind(&key.tenant)
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap();
    let period = InvoicePeriod {
        tenant: key.tenant.clone(),
        unit: UnitKind::Artifact,
        from: day.clone(),
        through: day.clone(),
        invoice_day: day.clone(),
    };
    let mut writer = pool.begin().await.unwrap();
    lock_artifact_period(&mut writer, &key.tenant, false)
        .await
        .unwrap();
    sqlx::query(insert)
        .bind(&key.tenant)
        .bind(&day)
        .execute(&mut *writer)
        .await
        .unwrap();
    let close = service.invoice(&period, Some(&actor), Duration::from_secs(90 * 86_400));
    tokio::pin!(close);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut close)
            .await
            .is_err()
    );
    writer.commit().await.unwrap();
    assert_eq!(close.await.unwrap()["units"], "2");
}

#[tokio::test]
async fn a_price_change_is_auditable_with_its_amount_and_currency() {
    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };

    service
        .run_accounting(
            &actor,
            AccountingRequest::Price {
                tenant: key.tenant.clone(),
                unit: UnitKind::Call,
                effective_day: "2030-01-01".to_owned(),
                currency: "USD".to_owned(),
                price_micros: 12_500,
            },
            std::time::Duration::from_secs(30 * 86_400),
            90,
        )
        .await
        .expect("price");

    let audited: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE action = 'pricing.add' AND subject = $1
         ORDER BY id DESC LIMIT 1",
    )
    .bind(&key.tenant)
    .fetch_one(&pool)
    .await
    .expect("pricing audit");

    assert_eq!(audited["currency"], "USD");
    assert_eq!(audited["price_micros"], 12_500);
}

#[tokio::test]
async fn refused_and_escalated_outcomes_carry_a_neutral_billing_unit() {
    let Some((pool, service, actor, key)) = fixture().await else {
        return;
    };

    let refused = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                billing_unit: Some("review"),
                reason: Some("missing_revision"),
                handoff: Some("request the latest revision"),
                ..artifact("rfi-response", ArtifactStatus::Refused)
            },
        )
        .await
        .expect("refused outcome");
    let escalated = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                reason: Some("two records match the door hardware"),
                handoff: Some("product design"),
                ..artifact("rfi-response", ArtifactStatus::Escalated)
            },
        )
        .await
        .expect("escalated outcome");

    let refused_row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, billing_unit, reason, handoff FROM artifacts WHERE id = $1::uuid",
    )
    .bind(&refused)
    .fetch_one(&pool)
    .await
    .expect("refused row");
    assert_eq!(refused_row.0, "refused");
    assert_eq!(refused_row.1.as_deref(), Some("review"));
    assert_eq!(refused_row.2.as_deref(), Some("missing_revision"));
    assert_eq!(
        refused_row.3.as_deref(),
        Some("request the latest revision")
    );

    let escalated_row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, billing_unit, reason, handoff FROM artifacts WHERE id = $1::uuid",
    )
    .bind(&escalated)
    .fetch_one(&pool)
    .await
    .expect("escalated row");
    assert_eq!(escalated_row.0, "escalated");
    assert_eq!(
        escalated_row.1, None,
        "an escalation is not billable by default"
    );
    assert_eq!(
        escalated_row.2.as_deref(),
        Some("two records match the door hardware")
    );
    assert_eq!(escalated_row.3.as_deref(), Some("product design"));

    let produced: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifacts WHERE tenant_id = $1 AND principal = $2
           AND batch_id = $3 AND status = 'produced'",
    )
    .bind(&key.tenant)
    .bind(&key.principal)
    .bind(&key.batch)
    .fetch_one(&pool)
    .await
    .expect("produced count");
    assert_eq!(
        produced, 0,
        "refusal and escalation are not produced artifacts"
    );

    let report = service
        .artifact_report(&key)
        .await
        .expect("report");
    let units = report["units"]
        .as_array()
        .expect("units array");
    let review = units
        .iter()
        .find(|unit| unit["billing_unit"] == "review")
        .expect("review unit");
    assert_eq!(review["produced"], 0);
    assert_eq!(review["refused"], 1);
    assert_eq!(review["escalated"], 0);
}

#[tokio::test]
async fn a_runtime_job_has_one_outcome() {
    let Some((_pool, service, actor, key)) = fixture().await else {
        return;
    };
    let job = uuid::Uuid::new_v4();
    service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                job_id: Some(job),
                ..artifact("rfi-response", ArtifactStatus::Produced)
            },
        )
        .await
        .expect("produced outcome");
    let error = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                job_id: Some(job),
                reason: Some("the evidence is incomplete"),
                handoff: Some("product design"),
                ..artifact("rfi-response", ArtifactStatus::Refused)
            },
        )
        .await
        .expect_err("second outcome");
    assert!(matches!(error, crate::admin::AdminError::Conflict { .. }));
}

#[tokio::test]
async fn a_billing_unit_must_be_lowercase_and_bounded() {
    let Some((_pool, service, actor, key)) = fixture().await else {
        return;
    };

    let error = service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                billing_unit: Some("Review"),
                ..artifact("rfi-response", ArtifactStatus::Refused)
            },
        )
        .await
        .expect_err("uppercase billing unit");
    assert!(
        matches!(error, crate::admin::AdminError::Invalid(_)),
        "a caller-chosen unit must be rejected before the database check"
    );
}
