use uuid::Uuid;

use super::*;
use crate::{
    admin::accounting::{
        NewArtifact,
        tests::{call, call_context, fixture},
    },
    ledger,
    mcp::SequencePolicy,
};

#[tokio::test]
async fn observes_only_produced_outputs_and_replays_without_duplicate_charges() {
    let Some((gateway, service, actor, mut key)) = fixture().await else {
        return;
    };
    let runtime = crate::testing::pg_pool_with_max(1)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TEMP TABLE jobs (id uuid, tenant_id text, subject text, updated_at timestamptz,
                                 state text, outcome text);
         CREATE TEMP VIEW output_completion_feed AS
         SELECT id, tenant_id, subject, updated_at AS completed_at, starts_with(outcome, '{') AS is_extraction,
                '1'::text::xid8 AS writer_xid
         FROM jobs WHERE state = 'succeeded' AND outcome IS NOT NULL;",
    )
    .execute(&runtime)
    .await
    .unwrap();
    let started_at = OffsetDateTime::now_utc() - time::Duration::minutes(1);
    let job = Uuid::new_v4();
    let run = job.to_string();
    key.batch = run.clone();
    let context = call_context(&key, &run);
    ledger::record_calls(
        &gateway,
        &SequencePolicy::default(),
        &context,
        &[call(5), call(7)],
    )
    .await
    .unwrap();
    service
        .record_artifact_attempt(&actor, &key, &run, 1, None)
        .await
        .unwrap();
    let unmetered = Uuid::new_v4();
    for (id, state, outcome) in [
        (job, "succeeded", Some("list: 1 items across 1 page(s)")),
        (unmetered, "succeeded", Some(r#"{"fields":{"count":2}}"#)),
        (Uuid::new_v4(), "failed", None),
        (Uuid::new_v4(), "running", Some("uncommitted")),
        (Uuid::new_v4(), "succeeded", None),
    ] {
        sqlx::query("INSERT INTO jobs VALUES ($1::text::uuid, $2, 'fixture', now(), $3, $4)")
            .bind(id.to_string())
            .bind(&key.tenant)
            .bind(state)
            .bind(outcome)
            .execute(&runtime)
            .await
            .unwrap();
    }

    let page = completion_page(&runtime, started_at, None)
        .await
        .unwrap();
    assert_eq!(page.len(), 2);
    let required: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE tenant_id = $1")
        .bind(&key.tenant)
        .fetch_one(&gateway)
        .await
        .unwrap();
    assert_eq!(required, 0, "completion commits without a gateway write");
    let first = page
        .iter()
        .find(|entry| entry.id == run)
        .unwrap();
    let (left, right) = tokio::join!(register(&gateway, first), register(&gateway, first));
    left.unwrap();
    right.unwrap();
    for entry in completion_page(&runtime, started_at, None)
        .await
        .unwrap()
    {
        register(&gateway, &entry)
            .await
            .unwrap();
    }
    let rows = sqlx::query_as::<_, (String, i64, String)>(
        "SELECT kind, attempts, cost_micros::text FROM artifact_costs WHERE tenant_id = $1 ORDER BY kind",
    )
    .bind(&key.tenant)
    .fetch_all(&gateway)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("extraction".into(), 0, "0".into()),
            ("summary".into(), 2, "12".into())
        ]
    );
}

#[tokio::test]
async fn cutover_skips_legacy_completions_without_job_ids() {
    use crate::admin::accounting::ArtifactStatus;

    let Some((gateway, service, actor, key)) = fixture().await else {
        return;
    };
    let runtime = crate::testing::pg_pool_with_max(1)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TEMP TABLE output_completion_feed
         (id uuid, tenant_id text, subject text, completed_at timestamptz, is_extraction bool,
          writer_xid xid8 NOT NULL DEFAULT '1'::text::xid8)",
    )
    .execute(&runtime)
    .await
    .unwrap();
    let legacy = Uuid::new_v4();
    service
        .register_artifact(
            &actor,
            &key,
            NewArtifact {
                kind: "summary",
                status: ArtifactStatus::Produced,
                billing_unit: None,
                reason: None,
                handoff: None,
                external_ref: None,
                job_id: None,
            },
        )
        .await
        .unwrap();
    let start = OffsetDateTime::now_utc();
    let new = Uuid::new_v4();
    for (id, completed_at) in [(legacy, start - time::Duration::MICROSECOND), (new, start)] {
        sqlx::query(
            "INSERT INTO output_completion_feed VALUES ($1::text::uuid, $2, 'fixture', $3, false)",
        )
        .bind(id.to_string())
        .bind(&key.tenant)
        .bind(completed_at)
        .execute(&runtime)
        .await
        .unwrap();
    }
    let page = completion_page(&runtime, start, None)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, new.to_string());
    register(&gateway, &page[0])
        .await
        .unwrap();
    let legacy_duplicates: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM artifacts WHERE tenant_id = $1 AND runtime_job_id = $2::text::uuid",
    )
    .bind(&key.tenant)
    .bind(legacy.to_string())
    .fetch_one(&gateway)
    .await
    .unwrap();
    assert_eq!(legacy_duplicates, 0);
}

#[tokio::test]
async fn observer_attaches_previously_copied_attempts_when_raw_rows_are_gone() {
    let Some((gateway, service, actor, mut key)) = fixture().await else {
        return;
    };
    let id = Uuid::new_v4().to_string();
    key.batch = id.clone();
    let context = call_context(&key, &id);
    ledger::record_calls(&gateway, &SequencePolicy::default(), &context, &[call(9)])
        .await
        .unwrap();
    service
        .record_artifact_attempt(&actor, &key, &id, 1, None)
        .await
        .unwrap();
    sqlx::query("DELETE FROM call_ledger WHERE tenant_id = $1")
        .bind(&key.tenant)
        .execute(&gateway)
        .await
        .unwrap();
    register(
        &gateway,
        &Completion {
            id,
            tenant_id: key.tenant.clone(),
            subject: Some("fixture".to_owned()),
            is_extraction: false,
            writer_xid: "1".to_owned(),
        },
    )
    .await
    .unwrap();
    let linked: (i64, String) = sqlx::query_as(
        "SELECT attempts, cost_micros::text FROM artifact_costs WHERE tenant_id = $1",
    )
    .bind(&key.tenant)
    .fetch_one(&gateway)
    .await
    .unwrap();
    assert_eq!(linked, (1, "9".to_owned()));
}
