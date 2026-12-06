use super::*;
use crate::{
    ledger::{self, LedgerCall, LedgerContext, RunKey},
    mcp::SequencePolicy,
};

async fn fixture() -> Option<(sqlx::PgPool, AdminService, Actor, BatchKey)> {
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

fn call_context(key: &BatchKey, run: &str) -> LedgerContext {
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

fn call(cost_micros: u64) -> LedgerCall {
    LedgerCall {
        tool_name: "lookup".to_owned(),
        cost_micros,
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
        .register_artifact(
            &actor,
            &key,
            "summary",
            ArtifactStatus::Produced,
            None,
            None,
        )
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

    let app = super::super::http::router(
        Arc::new(service),
        Arc::new(vec![crate::config::AdminToken {
            name: "auditor".to_owned(),
            token: crate::config::SecretString::new("auditor-token-0123"),
            scopes: ["audit:read".to_owned()].into(),
        }]),
        Duration::from_secs(5),
        Arc::new(crate::net::TrustedProxies::default()),
        0,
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
            "summary",
            ArtifactStatus::Produced,
            Some("result-a"),
            None,
        )
        .await
        .unwrap()
        .parse()
        .unwrap();
    let b = service
        .register_artifact(
            &actor,
            &key,
            "summary",
            ArtifactStatus::Produced,
            Some("result-b"),
            None,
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
