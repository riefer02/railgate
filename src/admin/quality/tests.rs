#[test]
fn exported_typescript_bindings_are_current() {
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/generated/admin");

    crate::admin::ts_bindings::assert_current(&directory, |config| {
        crate::admin::ts_bindings::export_all::<super::QualityAssignment>(config)?;
        crate::admin::ts_bindings::export_all::<super::ReviewDecision>(config)
    });
}

#[test]
#[ignore = "regenerates the checked-in TypeScript bindings"]
fn write_typescript_bindings() {
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/generated/admin");

    crate::admin::ts_bindings::write(&directory, |config| {
        crate::admin::ts_bindings::export_all::<super::QualityAssignment>(config)?;
        crate::admin::ts_bindings::export_all::<super::ReviewDecision>(config)
    });
}

#[tokio::test]
async fn daily_quality_samples_the_complete_output_set_and_detects_silent_regression() {
    let Some(pool) = crate::testing::pg_pool().await else {
        return;
    };
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(include_str!("daily.sql"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
}
