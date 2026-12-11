//! Claim-path capacity bench.
//!
//! Measures the cost of the worker claim loop against real Postgres: claim
//! latency, claims per second, and how both move as the running set, tenant
//! count, and worker count change. It exists because `claim_next` scans the
//! running set per call; the knee is a property of the data, not an opinion.
//!
//! Run against a disposable runtime database:
//!
//! ```text
//! RUNTIME_DATABASE_URL=postgres://.../api_runtime \
//!   cargo run --release --example claim_bench -- \
//!     --workers 64 --tenants 1 --jobs 20000 --preload-running 0 \
//!     --running-limit 64 --hold-ms 0 --seconds 10
//! ```
//!
//! The guard refuses a database whose name does not look disposable, because
//! the first thing the bench does is `TRUNCATE`.

#![allow(
    clippy::disallowed_methods,
    reason = "a bench is not a service: it reads one documented variable and has no config module"
)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use api_runtime::{
    domain::Transition,
    store::{JobStore, postgres::PgJobStore},
};
use sqlx::postgres::PgPoolOptions;

#[derive(Debug, Clone, Copy)]
struct BenchConfig {
    workers: usize,
    tenants: u32,
    jobs: u32,
    preload_running: u32,
    running_limit: u32,
    hold: Duration,
    seconds: u64,
    idle: Duration,
    lease: Duration,
    /// Mirror the worker's retry ramp (50 ms doubling to `idle`) instead of a
    /// fixed sleep, so the bench can show what the backoff change buys.
    adaptive: bool,
    /// 0 keeps the default (workers + 8). A small pool against many workers
    /// models a pod whose concurrent jobs share one database pool.
    pool_size: u32,
}

#[derive(Default)]
struct Counters {
    claimed: AtomicU64,
    empty: AtomicU64,
    completed: AtomicU64,
    errors: AtomicU64,
    attempts: AtomicU64,
}

fn value(args: &[String], name: &str, default: u64) -> Result<u64, Box<dyn std::error::Error>> {
    match args.iter().position(|arg| arg == name) {
        Some(index) => {
            let raw = args
                .get(index + 1)
                .ok_or_else(|| format!("{name} needs a value"))?;
            Ok(raw.parse()?)
        }
        None => Ok(default),
    }
}

fn parse(args: &[String]) -> Result<BenchConfig, Box<dyn std::error::Error>> {
    let workers = value(args, "--workers", 16)?;
    if workers == 0 || workers > 256 {
        return Err("--workers must be 1..=256".into());
    }
    Ok(BenchConfig {
        workers: workers as usize,
        tenants: u32::try_from(value(args, "--tenants", 1)?)?,
        jobs: u32::try_from(value(args, "--jobs", 5_000)?)?,
        preload_running: u32::try_from(value(args, "--preload-running", 0)?)?,
        running_limit: u32::try_from(value(args, "--running-limit", 64)?)?,
        hold: Duration::from_millis(value(args, "--hold-ms", 0)?),
        seconds: value(args, "--seconds", 10)?,
        idle: Duration::from_millis(value(args, "--idle-ms", 5)?),
        lease: Duration::from_secs(value(args, "--lease-seconds", 60)?),
        adaptive: args
            .iter()
            .any(|arg| arg == "--adaptive"),
        pool_size: u32::try_from(value(args, "--pool-size", 0)?)?,
    })
}

fn guard(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("APP_ENV").is_ok_and(|environment| environment == "production") {
        return Err("refusing to truncate: APP_ENV is production".into());
    }
    let name = url
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if !name.contains("runtime") && !name.contains("bench") {
        return Err(format!(
            "refusing to truncate `{name}`: point RUNTIME_DATABASE_URL at a disposable database"
        )
        .into());
    }
    Ok(())
}

async fn seed(pool: &sqlx::PgPool, config: &BenchConfig) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::raw_sql("TRUNCATE jobs, tenant_running CASCADE")
        .execute(pool)
        .await?;

    // Direct insert: `create` serializes admission per tenant and counts the
    // active set, which makes seeding 20k rows quadratic.
    sqlx::query(
        "INSERT INTO jobs (id, tenant_id, job_type, state, input, admitted_scopes, created_at)
         SELECT gen_random_uuid(),
                'tenant-' || ((g - 1) % $1::int)::text,
                'bench',
                'queued',
                '{}'::jsonb,
                '{}'::text[],
                now() - ((g)::text || ' microseconds')::interval
         FROM generate_series(1, $2::int) AS g",
    )
    .bind(i32::try_from(config.tenants).unwrap_or(i32::MAX))
    .bind(i32::try_from(config.jobs).unwrap_or(i32::MAX))
    .execute(pool)
    .await?;

    if config.preload_running > 0 {
        sqlx::query(
            "UPDATE jobs
             SET state = 'running',
                 claimed_by = 'preload',
                 attempts = 1,
                 lease_id = 1,
                 lease_expires_at = now() + interval '1 hour'
             WHERE id IN (
                 SELECT id FROM jobs WHERE state = 'queued'
                 ORDER BY created_at, id LIMIT $1
             )",
        )
        .bind(i64::from(config.preload_running))
        .execute(pool)
        .await?;
    }

    // Raw seeding bypasses admission, which is what normally creates a tenant's
    // counter row. Rebuild it exactly as `reconcile_slots` does.
    sqlx::query(
        "INSERT INTO tenant_running (tenant_id, running)
         SELECT tenant_id, count(*) FILTER (WHERE state = 'running')::int
         FROM jobs
         GROUP BY tenant_id
         ON CONFLICT (tenant_id) DO UPDATE
             SET running = EXCLUDED.running, updated_at = now()",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Default)]
struct WorkerResult {
    latencies: Vec<u32>,
}

async fn worker(
    index: usize,
    store: PgJobStore,
    config: BenchConfig,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    start: Arc<tokio::sync::Barrier>,
) -> WorkerResult {
    let mut result = WorkerResult::default();
    let mut backoff = Duration::ZERO;
    let id = format!("bench-{index}");
    start.wait().await;

    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        counters
            .attempts
            .fetch_add(1, Ordering::Relaxed);
        match store
            .claim_next(&id, config.lease)
            .await
        {
            Ok(Some(job)) => {
                counters
                    .claimed
                    .fetch_add(1, Ordering::Relaxed);
                backoff = Duration::ZERO;
                result
                    .latencies
                    .push(micros(began.elapsed()));
                if !config.hold.is_zero() {
                    tokio::time::sleep(config.hold).await;
                }
                let tenant = job.tenant_id.clone();
                match store
                    .transition(&tenant, job.id, Transition::succeeded("bench"))
                    .await
                {
                    Ok(_) => {
                        counters
                            .completed
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        counters
                            .errors
                            .fetch_add(1, Ordering::Relaxed);
                        eprintln!("completion failed: {error}");
                    }
                }
            }
            Ok(None) => {
                counters
                    .empty
                    .fetch_add(1, Ordering::Relaxed);
                result
                    .latencies
                    .push(micros(began.elapsed()));
                if config.adaptive {
                    backoff = if backoff.is_zero() {
                        config
                            .idle
                            .min(Duration::from_millis(50))
                    } else {
                        (backoff * 2).min(config.idle)
                    };
                } else {
                    backoff = config.idle;
                }
                tokio::time::sleep(backoff).await;
            }
            Err(error) => {
                counters
                    .errors
                    .fetch_add(1, Ordering::Relaxed);
                eprintln!("claim failed: {error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    result
}

fn micros(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
}

fn percentile(sorted: &[u32], fraction: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let config = parse(&args)?;
    let url =
        std::env::var("RUNTIME_DATABASE_URL").map_err(|_| "RUNTIME_DATABASE_URL is not set")?;
    guard(&url)?;

    let pool = PgPoolOptions::new()
        .max_connections(
            u32::try_from(config.workers + 8)
                .unwrap_or(64)
                .min(100),
        )
        .acquire_timeout(Duration::from_secs(10))
        .connect(&url)
        .await?;

    PgJobStore::migrate(&pool).await?;
    seed(&pool, &config).await?;

    // Seeding goes straight to SQL, and `claim_next` does not consult the job
    // cap, so only the running limit matters here.
    let store = PgJobStore::new(pool.clone()).with_tenant_running_limit(config.running_limit);

    let running_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'running'")
            .fetch_one(&pool)
            .await?;

    println!(
        "bench: workers={} tenants={} jobs={} preload_running={} running_limit={} hold_ms={} idle_ms={} adaptive={}",
        config.workers,
        config.tenants,
        config.jobs,
        config.preload_running,
        config.running_limit,
        config.hold.as_millis(),
        config.idle.as_millis(),
        config.adaptive,
    );
    println!(
        "pool: {}",
        if config.pool_size > 0 {
            config.pool_size
        } else {
            u32::try_from(config.workers + 8)
                .unwrap_or(64)
                .min(100)
        }
    );

    let counters = Arc::new(Counters::default());
    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(tokio::sync::Barrier::new(config.workers));

    let mut handles = Vec::with_capacity(config.workers);
    for index in 0..config.workers {
        handles.push(tokio::spawn(worker(
            index,
            store.clone(),
            config,
            Arc::clone(&counters),
            Arc::clone(&stop),
            Arc::clone(&start),
        )));
    }

    tokio::time::sleep(Duration::from_secs(config.seconds)).await;
    stop.store(true, Ordering::Relaxed);
    let began = Instant::now();

    let mut latencies = Vec::new();
    for handle in handles {
        if let Ok(result) = handle.await {
            latencies.extend(result.latencies);
        }
    }
    let drain = began.elapsed();

    latencies.sort_unstable();
    let claimed = counters.claimed.load(Ordering::Relaxed);
    let empty = counters.empty.load(Ordering::Relaxed);
    let attempts = counters
        .attempts
        .load(Ordering::Relaxed);
    let completed = counters
        .completed
        .load(Ordering::Relaxed);
    let errors = counters.errors.load(Ordering::Relaxed);
    let window = config.seconds as f64;

    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'queued'")
        .fetch_one(&pool)
        .await?;
    let running_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'running'")
            .fetch_one(&pool)
            .await?;
    let evidence: i64 = sqlx::query_scalar("SELECT count(*) FROM runtime_evidence")
        .fetch_one(&pool)
        .await?;
    // The counter is derived state; the bench is a free assertion that the
    // trigger kept it exact under concurrent claims and completions.
    let drift: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM (
             SELECT tenant_id, count(*) FILTER (WHERE state = 'running')::int AS actual
             FROM jobs GROUP BY tenant_id
         ) a
         LEFT JOIN tenant_running t USING (tenant_id)
         WHERE t.running IS DISTINCT FROM a.actual",
    )
    .fetch_one(&pool)
    .await?;

    println!("---");
    println!("claimed:      {claimed} ({:.1}/s)", claimed as f64 / window);
    println!(
        "attempts:     {attempts} ({:.1}/s, {:.1}% empty)",
        attempts as f64 / window,
        100.0 * empty as f64 / attempts.max(1) as f64
    );
    println!(
        "completed:    {completed} ({:.1}/s)",
        completed as f64 / window
    );
    println!("errors:       {errors}");
    println!(
        "claim p50:    {:.2} ms",
        f64::from(percentile(&latencies, 0.50)) / 1000.0
    );
    println!(
        "claim p99:    {:.2} ms",
        f64::from(percentile(&latencies, 0.99)) / 1000.0
    );
    println!(
        "claim max:    {:.2} ms",
        f64::from(latencies.last().copied().unwrap_or(0)) / 1000.0
    );
    println!("queued left:  {remaining}");
    println!("running:      {running_before} -> {running_after}");
    println!("evidence:     {evidence} rows");
    println!("counter drift:{drift} tenants");
    println!("drain:        {:.2} s", drain.as_secs_f64());

    Ok(())
}
