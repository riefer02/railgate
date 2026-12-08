use std::{fs, path::PathBuf, time::Duration};

use sqlx::{Acquire as _, Row as _};

use crate::{
    ledger::{LedgerCall, LedgerContext},
    mcp::SequencePolicy,
};

use super::{retention::prune_runs, *};

pub(crate) struct TestManifest {
    dir: PathBuf,
    config: LedgerManifestConfig,
    actor: Actor,
}

impl TestManifest {
    pub(crate) fn new() -> Self {
        let dir = std::env::temp_dir().join(crate::testing::unique("ledger-manifest"));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("evidence.jsonl");
        fs::File::create(&path).unwrap();
        Self {
            dir,
            config: LedgerManifestConfig {
                path,
                key: SecretString::new("ab".repeat(32)),
            },
            actor: Actor::local("ledger-test"),
        }
    }

    pub(crate) async fn anchor(&self, pool: &PgPool, run: &RunKey) {
        let day = anchor_fixture_day(pool, run).await;
        redate(pool, run, day).await;
        let report = anchor_day(pool, &self.actor, &self.config, day, Some(&run.tenant_id))
            .await
            .unwrap();
        assert_eq!(report.appended, 1);
        assert!(!report.alarm(), "{report:?}");
    }

    pub(crate) async fn prune(&self, pool: &PgPool, tenant: &str, retention: Duration) -> u64 {
        prune_runs(pool, &self.actor, &self.config, retention, Some(tenant))
            .await
            .unwrap()
            .removed
    }

    async fn verify(&self, pool: &PgPool, tenant: &str, tip: Option<String>) -> Verification {
        verify(
            pool,
            self.config.path.clone(),
            self.config.key.clone(),
            tip,
            VerifyScope {
                tenant: Some(tenant.to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }
}

impl Drop for TestManifest {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).ok();
    }
}

fn fixture_day() -> Date {
    OffsetDateTime::now_utc()
        .date()
        .previous_day()
        .unwrap()
}

async fn anchor_fixture_day(pool: &PgPool, run: &RunKey) -> Date {
    sqlx::query_scalar(
        "SELECT least((updated_at AT TIME ZONE 'UTC')::date, $4) FROM run_state
         WHERE (tenant_id, principal, run_id) = ($1, $2, $3)",
    )
    .bind(&run.tenant_id)
    .bind(&run.principal)
    .bind(&run.run_id)
    .bind(fixture_day())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn redate(pool: &PgPool, run: &RunKey, day: Date) {
    ledger::edit_fixture_rows(pool, run, |row| {
        row.occurred_at = day.midnight().assume_utc()
    })
    .await;
}

async fn record(pool: &PgPool, run: &RunKey, count: usize) {
    let context = LedgerContext {
        run: run.clone(),
        subject: None,
        assistant: None,
        auth_method: "oauth".to_owned(),
        route_id: "mcp".to_owned(),
        request_id: None,
        token_id: None,
        detail: serde_json::json!({}),
        request_bytes: None,
    };
    let calls = vec![
        LedgerCall {
            tool_name: "read".to_owned(),
            cost_micros: 0
        };
        count
    ];
    ledger::record_calls(pool, &SequencePolicy::default(), &context, &calls)
        .await
        .unwrap();
}

#[tokio::test]
async fn signed_file_detects_recomputed_rows_truncation_and_whole_run_deletion() {
    let Some(pool) = crate::testing::pg_pool().await else {
        return;
    };
    let tenant = crate::testing::unique("anchor-integrity");
    let make_run = |name| RunKey::new(&tenant, "alice", name);
    let (rewrite, trim, missing, normal, unanchored) = (
        make_run("rewrite"),
        make_run("trim"),
        make_run("missing"),
        make_run("normal"),
        make_run("unanchored"),
    );
    let day = fixture_day();
    for run in [&rewrite, &trim, &missing, &normal] {
        record(&pool, run, 3).await;
        redate(&pool, run, day).await;
    }
    record(&pool, &unanchored, 1).await;
    let file = TestManifest::new();
    let anchor = || anchor_day(&pool, &file.actor, &file.config, day, Some(&tenant));
    let (left, right) = tokio::join!(anchor(), anchor());
    let mut concurrent = [left.unwrap(), right.unwrap()];
    concurrent.sort_by_key(|report| std::cmp::Reverse(report.appended));
    let [first, second] = concurrent;
    let anchored_bytes = fs::read(&file.config.path).unwrap();
    assert_eq!(first.appended, 4);
    assert_eq!(first.indexed, 4);
    assert_eq!((second.appended, second.indexed), (0, 0));
    let again = anchor_day(&pool, &file.actor, &file.config, day, Some(&tenant))
        .await
        .unwrap();
    assert_eq!((again.appended, again.indexed), (0, 0));
    assert_eq!(fs::read(&file.config.path).unwrap(), anchored_bytes);

    ledger::edit_fixture_rows(&pool, &rewrite, |row| {
        if row.seq == 2 {
            row.request_id = Some("changed".to_owned());
        }
    })
    .await;
    assert!(
        ledger::verify_run(&pool, &rewrite)
            .await
            .unwrap()
            .broken
            .is_none()
    );
    sqlx::query("DELETE FROM call_ledger WHERE tenant_id = $1 AND run_id = 'trim' AND seq = 3")
        .bind(&tenant)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE run_state r SET last_seq = 2, last_hash = l.chain_hash, calls = 2, units = 2
         FROM call_ledger l WHERE (r.tenant_id, r.principal, r.run_id) = (l.tenant_id, l.principal, l.run_id)
           AND r.tenant_id = $1 AND r.run_id = 'trim' AND l.seq = 2",
    ).bind(&tenant).execute(&pool).await.unwrap();
    assert!(
        ledger::verify_run(&pool, &trim)
            .await
            .unwrap()
            .broken
            .is_none()
    );
    ledger::delete_run_for_test(&pool, &tenant, &missing.run_id).await;
    // An ordinary append leaves every signed row intact.
    record(&pool, &normal, 1).await;

    let report = file
        .verify(&pool, &tenant, Some(first.manifest_tip))
        .await;
    let outcome = |name| {
        report
            .runs
            .iter()
            .find(|run| run.run.run_id == name)
            .unwrap()
    };
    assert!(report.alarm());
    assert_eq!(
        (outcome("rewrite").outcome, outcome("rewrite").seq),
        (Outcome::Rewritten, Some(2))
    );
    assert_eq!(
        (outcome("trim").outcome, outcome("trim").seq),
        (Outcome::Truncated, Some(3))
    );
    assert_eq!(outcome("missing").outcome, Outcome::RunMissing);
    assert_eq!(outcome("normal").outcome, Outcome::Ok);
    assert_eq!(outcome("normal").observed_rows, 4);
    assert_eq!(
        outcome("normal")
            .anchor
            .as_ref()
            .unwrap()
            .row_count,
        3
    );
    assert_eq!(outcome("unanchored").outcome, Outcome::AnchorMissing);

    // Signing a different date must not bless a recomputed prefix.
    let earlier = day.previous_day().unwrap();
    ledger::edit_fixture_rows(&pool, &rewrite, |row| {
        row.occurred_at = earlier.midnight().assume_utc()
    })
    .await;
    let backfill = anchor_day(&pool, &file.actor, &file.config, earlier, Some(&tenant))
        .await
        .unwrap();
    assert_eq!(backfill.appended, 0);
    assert_eq!(backfill.refused[0].outcome, Outcome::Rewritten);
}

#[tokio::test]
async fn real_prune_adds_tombstone_and_commit_and_a_shortened_file_alarms() {
    let Some(pool) = crate::testing::pg_pool().await else {
        return;
    };
    let tenant = crate::testing::unique("anchor-prune");
    let run = RunKey::new(&tenant, "alice", "to-prune");
    record(&pool, &run, 2).await;
    sqlx::query(
        "UPDATE run_state SET updated_at = now() - interval '40 days' WHERE tenant_id = $1",
    )
    .bind(&tenant)
    .execute(&pool)
    .await
    .unwrap();
    redate(&pool, &run, anchor_fixture_day(&pool, &run).await).await;
    sqlx::query(
        "INSERT INTO invoice_input_exports (tenant_id, principal, run_id, last_hash, payload, payload_sha256)
         SELECT tenant_id, principal, run_id, last_hash, '{}', sha256('{}'::bytea)
         FROM run_state WHERE tenant_id = $1",
    ).bind(&tenant).execute(&pool).await.unwrap();
    let file = TestManifest::new();
    let retention = Duration::from_secs(30 * 86_400);
    assert_eq!(
        file.prune(&pool, &tenant, retention)
            .await,
        0,
        "invoice export alone cannot authorize prune"
    );
    file.anchor(&pool, &run).await;
    let anchored_bytes = fs::read(&file.config.path).unwrap();

    // Reopen the manifest and database pool after anchoring.
    pool.close().await;
    let pool = crate::testing::pg_pool().await.unwrap();
    let after_restart = file.verify(&pool, &tenant, None).await;
    assert_eq!(after_restart.runs[0].outcome, Outcome::Ok);
    assert_eq!(
        file.prune(&pool, &tenant, retention)
            .await,
        1
    );
    assert_eq!(
        file.prune(&pool, &tenant, retention)
            .await,
        0
    );
    let pruned = file
        .verify(&pool, &tenant, after_restart.manifest_tip)
        .await;
    assert!(!pruned.alarm());
    assert_eq!(pruned.runs[0].outcome, Outcome::Pruned);
    assert_eq!(
        pruned.runs[0]
            .retention_policy
            .as_ref()
            .unwrap()
            .seconds,
        30 * 86_400
    );
    let bytes = fs::read(&file.config.path).unwrap();
    let lines: Vec<_> = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .collect();
    assert_eq!(lines.len(), 3);

    fs::write(&file.config.path, [lines[0], lines[2]].concat()).unwrap();
    let report = file.verify(&pool, &tenant, None).await;
    assert_eq!(report.outcome, Some(Outcome::ManifestBroken));
    assert!(
        report
            .manifest_error
            .unwrap()
            .contains("previous line hash differs")
    );
    fs::write(&file.config.path, [lines[0], lines[1]].concat()).unwrap();
    assert_eq!(
        file.verify(&pool, &tenant, None)
            .await
            .runs[0]
            .outcome,
        Outcome::RunMissing
    );
    fs::write(&file.config.path, &anchored_bytes).unwrap();
    assert_eq!(
        file.verify(&pool, &tenant, None)
            .await
            .runs[0]
            .outcome,
        Outcome::RunMissing
    );
    assert_eq!(
        file.verify(&pool, &tenant, pruned.manifest_tip)
            .await
            .outcome,
        Some(Outcome::ManifestBroken)
    );

    let tampered = String::from_utf8(bytes)
        .unwrap()
        .replacen("\"seconds\":2592000", "\"seconds\":2592001", 1);
    fs::write(&file.config.path, tampered).unwrap();
    let report = file.verify(&pool, &tenant, None).await;
    assert_eq!(report.outcome, Some(Outcome::ManifestBroken));
    assert!(
        report
            .manifest_error
            .unwrap()
            .contains("signature differs")
    );
}

#[tokio::test]
async fn migration_revokes_anchor_mutations_and_trigger_rejects_a_new_grant() {
    let Some(pool) = crate::testing::pg_pool().await else {
        return;
    };
    let role = crate::testing::unique("anchor_app").replace('-', "_");
    let mut transaction = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role}; CREATE SCHEMA {role} AUTHORIZATION {role};
        SET LOCAL ROLE {role}; SET LOCAL search_path TO {role};
        CREATE TABLE call_ledger (occurred_at TIMESTAMPTZ NOT NULL);"
    )))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261208121000_ledger_anchors.up.sql"
    ))
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO ledger_anchors VALUES ('tenant', 'principal', 'run', current_date,
        1, decode(repeat('ab', 32), 'hex'), 1, now())",
    )
    .execute(&mut *transaction)
    .await
    .unwrap();
    let permissions = sqlx::query(
        "SELECT has_table_privilege('ledger_anchors', 'UPDATE'),
        has_table_privilege('ledger_anchors', 'DELETE')",
    )
    .fetch_one(&mut *transaction)
    .await
    .unwrap();
    assert!(!permissions.get::<bool, _>(0));
    assert!(!permissions.get::<bool, _>(1));

    for code in ["42501", "55000"] {
        for query in [
            "UPDATE ledger_anchors SET head_seq = 1",
            "DELETE FROM ledger_anchors",
            "TRUNCATE ledger_anchors",
        ] {
            let mut savepoint = transaction.begin().await.unwrap();
            let error = sqlx::query(query)
                .execute(&mut *savepoint)
                .await
                .unwrap_err();
            assert_eq!(
                error
                    .as_database_error()
                    .unwrap()
                    .code()
                    .as_deref(),
                Some(code)
            );
            savepoint.rollback().await.unwrap();
        }
        if code == "42501" {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "GRANT UPDATE, DELETE, TRUNCATE ON ledger_anchors TO {role}"
            )))
            .execute(&mut *transaction)
            .await
            .unwrap();
        }
    }
    transaction.rollback().await.unwrap();
}
