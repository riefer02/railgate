use std::{
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
};

use clap::{Args, Parser, Subcommand, ValueEnum};
use time::{Duration, OffsetDateTime};

use crate::auth::store::KeySummary;
use crate::{
    admin::{Actor, AdminService, IssuedKey, Page, PageRequest, RouteSpec},
    audit::DataAuditEntry,
    auth::{AccountStatus, KeyVerifier, store::ApiKeyStore},
    config::Config,
    db,
    evidence::EvidenceView,
    observability,
};

/// CLI-only parsing for the accounting commands. The service takes the plain
/// request types in `admin::accounting`, so the domain does not depend on clap.
#[derive(Args, Debug)]
pub(crate) struct BatchKeyArgs {
    #[arg(long)]
    pub(crate) tenant: String,
    #[arg(long)]
    pub(crate) principal: String,
    #[arg(long)]
    pub(crate) batch: String,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ArtifactStatusArg {
    Produced,
    Failed,
    /// A deliberate refusal; not a failure.
    Refused,
    /// Handed to a human.
    Escalated,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum UnitKindArg {
    Call,
    Artifact,
}

#[derive(Args, Debug)]
pub(crate) struct InvoicePeriodArgs {
    #[arg(long)]
    pub(crate) tenant: String,
    #[arg(long)]
    pub(crate) unit: UnitKindArg,
    #[arg(long)]
    pub(crate) from: String,
    #[arg(long)]
    pub(crate) through: String,
    #[arg(long)]
    pub(crate) invoice_day: String,
}

impl From<BatchKeyArgs> for super::accounting::BatchKey {
    fn from(args: BatchKeyArgs) -> Self {
        Self {
            tenant: args.tenant,
            principal: args.principal,
            batch: args.batch,
        }
    }
}

impl From<ArtifactStatusArg> for super::accounting::ArtifactStatus {
    fn from(status: ArtifactStatusArg) -> Self {
        match status {
            ArtifactStatusArg::Produced => Self::Produced,
            ArtifactStatusArg::Failed => Self::Failed,
            ArtifactStatusArg::Refused => Self::Refused,
            ArtifactStatusArg::Escalated => Self::Escalated,
        }
    }
}

impl From<UnitKindArg> for super::accounting::UnitKind {
    fn from(unit: UnitKindArg) -> Self {
        match unit {
            UnitKindArg::Call => Self::Call,
            UnitKindArg::Artifact => Self::Artifact,
        }
    }
}

impl From<InvoicePeriodArgs> for super::accounting::InvoicePeriod {
    fn from(args: InvoicePeriodArgs) -> Self {
        Self {
            tenant: args.tenant,
            unit: args.unit.into(),
            from: args.from,
            through: args.through,
            invoice_day: args.invoice_day,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum AccountingCommand {
    /// Register an observed artifact outcome and print its ID.
    Artifact {
        #[command(flatten)]
        key: BatchKeyArgs,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        status: ArtifactStatusArg,
        /// Neutral billable unit (for example `artifact` or `review`). Omit for
        /// an outcome that is not billable.
        #[arg(long)]
        billing_unit: Option<String>,
        /// Why a refusal or escalation happened.
        #[arg(long)]
        reason: Option<String>,
        /// Who or what the case was handed to.
        #[arg(long)]
        handoff: Option<String>,
        #[arg(long)]
        external_ref: Option<String>,
        #[arg(long)]
        job_id: Option<uuid::Uuid>,
    },
    /// Copy a ledger attempt into a batch, optionally linking it to an artifact.
    Attempt {
        #[command(flatten)]
        key: BatchKeyArgs,
        #[arg(long)]
        run: String,
        #[arg(long)]
        seq: i64,
        #[arg(long)]
        artifact: Option<uuid::Uuid>,
    },
    /// Print the batch totals and each registered artifact's exact cost.
    Report {
        #[command(flatten)]
        key: BatchKeyArgs,
    },
    /// Print recorded attempts and cost grouped by model and prompt revision.
    Attribution {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        artifact: Option<uuid::Uuid>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Set a principal's daily spend ceiling starting tomorrow UTC.
    SpendLimit {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        principal: String,
        #[arg(long)]
        cap_micros: i64,
    },
    /// Add a dated price agreement. Existing agreements remain intact.
    Price {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        unit: UnitKindArg,
        #[arg(long)]
        effective_day: String,
        #[arg(long)]
        currency: String,
        #[arg(long)]
        price_micros: i64,
    },
    /// Set the tenant's whole-run ledger retention policy.
    Retention {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        days: i32,
    },
    /// Record the first complete UTC day after verifying historical invoice inputs.
    RecordInvoiceCoverage {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        evidence_ref: String,
    },
    /// Start automatic registration at the current time after handing off manual registration.
    StartRegistration,
    /// Save the invoice inputs and manifest for the current head of one run.
    ExportInputs {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        principal: String,
        #[arg(long)]
        run: String,
    },
    /// Read the exact exported inputs and their digest, including after pruning.
    ReadExport {
        #[arg(long)]
        manifest: uuid::Uuid,
    },
    /// Read a closed invoice or preview a period whose facts are still retained.
    Invoice {
        #[command(flatten)]
        period: InvoicePeriodArgs,
        /// Save the result and record an audit event. A repeated close returns the original.
        #[arg(long)]
        close: bool,
    },
}

impl AccountingCommand {
    fn into_request(self) -> super::accounting::AccountingRequest {
        use super::accounting::AccountingRequest as Request;

        match self {
            Self::Artifact {
                key,
                kind,
                status,
                billing_unit,
                reason,
                handoff,
                external_ref,
                job_id,
            } => Request::Artifact {
                key: key.into(),
                kind,
                status: status.into(),
                billing_unit,
                reason,
                handoff,
                external_ref,
                job_id,
            },
            Self::Attempt {
                key,
                run,
                seq,
                artifact,
            } => Request::Attempt {
                key: key.into(),
                run,
                seq,
                artifact,
            },
            Self::Report { key } => Request::Report { key: key.into() },
            Self::Attribution {
                tenant,
                artifact,
                from,
                to,
                limit,
                cursor,
            } => Request::Attribution {
                tenant,
                artifact,
                from,
                to,
                limit,
                cursor,
            },
            Self::SpendLimit {
                tenant,
                principal,
                cap_micros,
            } => Request::SpendLimit {
                tenant,
                principal,
                cap_micros,
            },
            Self::Price {
                tenant,
                unit,
                effective_day,
                currency,
                price_micros,
            } => Request::Price {
                tenant,
                unit: unit.into(),
                effective_day,
                currency,
                price_micros,
            },
            Self::Retention { tenant, days } => Request::Retention { tenant, days },
            Self::RecordInvoiceCoverage {
                tenant,
                from,
                evidence_ref,
            } => Request::RecordInvoiceCoverage {
                tenant,
                from,
                evidence_ref,
            },
            Self::StartRegistration => Request::StartRegistration,
            Self::ExportInputs {
                tenant,
                principal,
                run,
            } => Request::ExportInputs {
                tenant,
                principal,
                run,
            },
            Self::ReadExport { manifest } => Request::ReadExport { manifest },
            Self::Invoice { period, close } => Request::Invoice {
                period: period.into(),
                close,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum VerdictArg {
    Pass,
    Fail,
    Corrected,
}

impl From<VerdictArg> for super::quality::Verdict {
    fn from(verdict: VerdictArg) -> Self {
        match verdict {
            VerdictArg::Pass => Self::Pass,
            VerdictArg::Fail => Self::Fail,
            VerdictArg::Corrected => Self::Corrected,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum QualityCommand {
    /// Score yesterday or a specified closed day. Read transient observations from stdin.
    Score {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        day: Option<String>,
    },
    /// List outstanding assignments for one day.
    Queue {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        day: String,
    },
    /// Record a verdict on an assigned artifact.
    Review {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        day: String,
        #[arg(long)]
        artifact: uuid::Uuid,
        #[arg(long)]
        verdict: VerdictArg,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        reviewer: String,
    },
    /// Read the previous ninety closed UTC days.
    Trend {
        #[arg(long)]
        tenant: String,
    },
}

impl QualityCommand {
    fn into_request(self) -> super::quality::QualityRequest {
        use super::quality::QualityRequest as Request;

        match self {
            Self::Score { tenant, day } => Request::Score { tenant, day },
            Self::Queue { tenant, day } => Request::Queue { tenant, day },
            Self::Review {
                tenant,
                day,
                artifact,
                verdict,
                reason,
                reviewer,
            } => Request::Review {
                tenant,
                day,
                artifact,
                verdict: verdict.into(),
                reason,
                reviewer,
            },
            Self::Trend { tenant } => Request::Trend { tenant },
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "api-gateway",
    version,
    about = "API gateway: run the data plane or administer the control plane"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "clap owns the shape and parses it once at startup"
)]
pub(crate) enum Command {
    /// Run the data plane
    Serve(ServeArgs),
    /// Administer tenants, clients, keys, upstreams, and routes
    Admin(AdminArgs),
    /// Evaluate agent outcomes against a held-out set
    Eval(crate::eval::EvalArgs),
    /// Probe the local gateway (container healthcheck)
    Healthcheck,
    /// Wait, then exit. Used as a Kubernetes preStop hook so the endpoint is
    /// removed from rotation before the process is asked to drain.
    Prestop {
        #[arg(long, default_value_t = 5)]
        seconds: u64,
    },
}

#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Print the resolved configuration (secrets redacted) and exit
    #[arg(long)]
    pub(crate) check_config: bool,
}

#[derive(Debug, Args)]
pub(crate) struct AdminArgs {
    #[command(subcommand)]
    pub(crate) command: AdminCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AdminCommand {
    /// Tenants own clients
    Tenant {
        #[command(subcommand)]
        command: TenantCommand,
    },
    /// Clients own API keys
    Client {
        #[command(subcommand)]
        command: ClientCommand,
    },
    /// Issue, rotate, revoke, and list API keys
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// Register an upstream base URL
    Upstream {
        #[command(subcommand)]
        command: UpstreamCommand,
    },
    /// Register a route that maps a path prefix to an upstream
    Route {
        #[command(subcommand)]
        command: RouteCommand,
    },
    /// Read the control-plane audit trail
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Inspect the synchronous per-run call ledger
    Ledger {
        #[command(subcommand)]
        command: LedgerCommand,
    },
    /// Register artifact outcomes, link ledger attempts, and report costs.
    Accounting {
        #[command(subcommand)]
        command: AccountingCommand,
    },
    /// Score observed outputs and manage daily review samples.
    Quality {
        #[command(subcommand)]
        command: QualityCommand,
    },
    /// Apply pending migrations (explicit; the other admin commands do not)
    Migrate,
}

#[derive(Debug, Subcommand)]
pub(crate) enum LedgerCommand {
    /// Walk one run or a tenant and report the first break
    Verify {
        /// Tenant the run belongs to. Required: run ids are tenant-scoped.
        #[arg(long)]
        tenant: String,
        /// Verify only this run; omit to verify every run in the tenant.
        #[arg(long)]
        run: Option<String>,
        /// Principal that owns the run. Required with `--run`: a run id is
        /// unique only inside `(tenant, principal)`.
        #[arg(long, requires = "run")]
        principal: Option<String>,
    },
    /// Report admitted requests with and without a matching audit outcome
    Outcomes {
        /// Limit to one tenant; omit for every tenant.
        #[arg(long)]
        tenant: Option<String>,
        /// Report window in hours (1-720).
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// Age after which a request is judged; younger requests are pending.
        #[arg(long, default_value_t = 300)]
        settle_seconds: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AuditFormat {
    Table,
    Evidence,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuditCommand {
    /// Control-plane mutations
    List {
        /// Maximum events to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Data-plane calls (who used which tool)
    Data {
        /// Maximum events to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        tenant: Option<String>,
        /// `table` for humans; `evidence` for the cross-service envelope
        #[arg(long, value_enum, default_value_t = AuditFormat::Table)]
        format: AuditFormat,
    },
    /// Walk the tamper-evident chain and report the first row that fails
    Verify {
        /// Verify the call ledger against this signed manifest file
        #[arg(long, value_name = "SINK")]
        anchors: Option<PathBuf>,
        /// Require the manifest to contain an independently retained line hash
        #[arg(long, requires = "anchors")]
        manifest_tip: Option<String>,
        #[arg(long, requires = "anchors")]
        tenant: Option<String>,
        #[arg(long, requires_all = ["run", "tenant"])]
        principal: Option<String>,
        #[arg(long, requires_all = ["principal", "tenant"])]
        run: Option<String>,
    },
    /// Sign checkpoints for runs with calls on a closed UTC day
    AnchorDay {
        #[arg(value_name = "YYYY-MM-DD")]
        date: String,
        #[arg(long)]
        tenant: Option<String>,
    },
    /// Apply ledger retention and sign tombstones for the removed runs
    PruneLedger {
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TenantCommand {
    Create {
        id: String,
    },
    Rm {
        id: String,
    },
    List {
        /// Maximum tenants to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
    Suspend {
        id: String,
    },
    Activate {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ClientCommand {
    Create {
        id: String,
        #[arg(long)]
        tenant: String,
    },
    Rm {
        id: String,
    },
    List {
        /// Only clients owned by this tenant
        #[arg(long)]
        tenant: Option<String>,
        /// Maximum clients to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
    Suspend {
        id: String,
    },
    Activate {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum KeyCommand {
    Create {
        #[arg(long)]
        client: String,
        /// Scope the key may use; repeat for several
        #[arg(long = "scope")]
        scopes: Vec<String>,
        /// Days until the key expires; omit for no expiry
        #[arg(long)]
        expires_in_days: Option<i64>,
    },
    Rotate {
        key_id: String,
    },
    Revoke {
        key_id: String,
    },
    List {
        #[arg(long)]
        client: String,
        /// Maximum keys to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum UpstreamCommand {
    Rm {
        id: String,
    },
    List {
        /// Maximum upstreams to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
    Put {
        id: String,
        #[arg(long)]
        base_url: String,
        #[arg(long, default_value_t = 10_000)]
        timeout_ms: u32,
        /// RFC 8693 audience for the exchanged upstream token
        #[arg(long)]
        audience: Option<String>,
        /// Optional scope to request during token exchange
        #[arg(long)]
        exchange_scope: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "clap owns the shape and parses it once at startup"
)]
pub(crate) enum RouteCommand {
    Rm {
        id: String,
    },
    Put {
        id: String,
        #[arg(long)]
        prefix: String,
        #[arg(long)]
        upstream: String,
        /// Method this route accepts; repeat for several
        #[arg(long = "method", default_value = "GET")]
        methods: Vec<String>,
        /// Replace the matched prefix with this path (default: strip it)
        #[arg(long)]
        rewrite: Option<String>,
        /// Bind the route to one tenant; omit for a shared route
        #[arg(long)]
        tenant: Option<String>,
        /// Scope a caller needs; repeat for several. Omit to preserve existing scopes.
        #[arg(long = "scope")]
        scopes: Vec<String>,
        /// Replace the stored scopes with the --scope values (or clear them with none)
        #[arg(long)]
        replace_scopes: bool,
        /// Tool policy as JSON, e.g. '{"mode":"allow_list","roles":{"support":["search"]}}'
        #[arg(long)]
        tool_policy: Option<String>,
        /// Per-route request deadline in milliseconds
        #[arg(long)]
        request_timeout_ms: Option<u32>,
        /// Per-route response cap in bytes
        #[arg(long)]
        max_response_bytes: Option<u64>,
        /// Register the route disabled
        #[arg(long, conflicts_with = "enable")]
        disabled: bool,
        /// Enable the route (preserves the current state if neither flag is given)
        #[arg(long)]
        enable: bool,
        /// Higher priority wins between routes with the same prefix
        #[arg(long)]
        priority: Option<i32>,
    },
    List {
        /// Maximum routes to return (1-1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Continue from the previous page's next cursor
        #[arg(long)]
        cursor: Option<String>,
    },
}

pub(crate) async fn run(args: AdminArgs) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Migrations are the one schema command that needs nothing but the
    // database URL. Parse them before the serving config so their Job does not
    // have to mount the credential-store and OAuth secrets.
    if matches!(args.command, AdminCommand::Migrate) {
        let url = crate::config::migration_database_url()?;
        let pool = db::connect_for_migrations(&url).await?;
        db::migrate(&pool).await?;
        println!("migrations applied");
        return Ok(());
    }

    let config = Config::from_env()?;
    let telemetry = observability::init(&config.telemetry, config.environment.as_str())?;
    let outcome = dispatch(&config, args.command).await;

    if let Err(error) = telemetry.shutdown() {
        eprintln!("warning: telemetry shutdown failed: {error}");
    }

    outcome
}

/// Container/orchestrator probe: a plain HTTP GET against the local listener.
pub(crate) async fn healthcheck() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::from_env()?;
    let url = format!("http://127.0.0.1:{}/health", config.server.port);

    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()?
        .get(&url)
        .send()
        .await?;

    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!("unhealthy: {}", response.status()).into())
    }
}

async fn dispatch(
    config: &Config,
    command: AdminCommand,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = db::connect(&config.database).await?;

    let verifier = Arc::new(KeyVerifier::with_previous(
        config.auth.pepper.clone(),
        config.auth.previous_peppers.clone(),
    ));
    let store: Arc<dyn ApiKeyStore> = Arc::new(
        crate::auth::store::postgres::PostgresApiKeyStore::new(pool.clone()),
    );
    let service = AdminService::new(
        pool,
        verifier,
        config.routing.clone(),
        store,
        config.server.max_request_timeout,
        config
            .oauth
            .as_ref()
            .is_some_and(|oauth| oauth.token_exchange.is_some()),
    );

    let actor = Actor::local("cli");
    let drain_outbox = !matches!(
        &command,
        AdminCommand::Audit {
            command: AuditCommand::Verify {
                anchors: Some(_),
                ..
            },
        }
    );
    let mut alarm = false;

    match command {
        AdminCommand::Tenant { command } => match command {
            TenantCommand::Create { id } => {
                service
                    .create_tenant(&actor, &id)
                    .await?;
                println!("tenant `{id}` created");
            }
            TenantCommand::Rm { id } => {
                service
                    .delete_tenant(&actor, &id)
                    .await?;
                println!("tenant `{id}` deleted");
            }
            TenantCommand::List { limit, cursor } => {
                let page = PageRequest::new(limit, cursor)?;
                let tenants = service.list_tenants(page).await?;

                if tenants.items.is_empty() {
                    println!("no tenants");
                }

                for tenant in &tenants.items {
                    println!("{:<32} {}", tenant.id, tenant.status);
                }

                if let Some(cursor) = &tenants.next_cursor {
                    println!("\nmore: --cursor {cursor}");
                }
            }
            TenantCommand::Suspend { id } => {
                service
                    .set_tenant_status(&actor, &id, AccountStatus::Suspended)
                    .await?;
                println!("tenant `{id}` suspended");
            }
            TenantCommand::Activate { id } => {
                service
                    .set_tenant_status(&actor, &id, AccountStatus::Active)
                    .await?;
                println!("tenant `{id}` activated");
            }
        },
        AdminCommand::Client { command } => match command {
            ClientCommand::Create { id, tenant } => {
                service
                    .create_client(&actor, &id, &tenant)
                    .await?;
                println!("client `{id}` created in tenant `{tenant}`");
            }
            ClientCommand::Rm { id } => {
                service
                    .delete_client(&actor, &id)
                    .await?;
                println!("client `{id}` deleted");
            }
            ClientCommand::List {
                tenant,
                limit,
                cursor,
            } => {
                let page = PageRequest::new(limit, cursor)?;
                let clients = service
                    .list_clients(tenant.as_deref(), page)
                    .await?;

                if clients.items.is_empty() {
                    println!("no clients");
                }

                for client in &clients.items {
                    println!(
                        "{:<32} {:<32} {}",
                        client.id, client.tenant_id, client.status
                    );
                }

                if let Some(cursor) = &clients.next_cursor {
                    println!("\nmore: --cursor {cursor}");
                }
            }
            ClientCommand::Suspend { id } => {
                service
                    .set_client_status(&actor, &id, AccountStatus::Suspended)
                    .await?;
                println!("client `{id}` suspended");
            }
            ClientCommand::Activate { id } => {
                service
                    .set_client_status(&actor, &id, AccountStatus::Active)
                    .await?;
                println!("client `{id}` activated");
            }
        },
        AdminCommand::Key { command } => run_key_command(&service, &actor, command).await?,
        AdminCommand::Upstream { command } => {
            run_upstream_command(&service, &actor, command).await?
        }
        AdminCommand::Route { command } => run_route_command(&service, &actor, command).await?,
        AdminCommand::Audit { command } => {
            alarm = run_audit_command(&service, &actor, command, config).await?;
        }
        AdminCommand::Ledger { command } => run_ledger_command(&service, command).await?,
        AdminCommand::Accounting { command } => {
            let output = service
                .run_accounting(
                    &actor,
                    command.into_request(),
                    config.data_audit.retention,
                    config
                        .accounting
                        .attribution_window_days,
                )
                .await?;
            println!("{output}");
        }
        AdminCommand::Quality { command } => {
            let output = service
                .run_quality(&actor, command.into_request())
                .await?;
            println!("{output}");
        }
        AdminCommand::Migrate => {}
    }

    // The CLI adapter has no background worker. Drain whatever the command
    // queued so the audit row is visible before the process exits.
    if drain_outbox && let Err(error) = service.drain_audit_outbox().await {
        eprintln!("warning: audit outbox drain failed: {error}");
    }

    if alarm {
        return Err("audit command reported an alarm".into());
    }
    Ok(())
}

async fn run_audit_command(
    service: &AdminService,
    actor: &Actor,
    command: AuditCommand,
    config: &Config,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    match command {
        AuditCommand::List { limit, cursor } => {
            let page = PageRequest::new(limit, cursor)?;
            let entries = service.list_audit(page).await?;

            if entries.items.is_empty() {
                println!("no audit events");
                return Ok(false);
            }

            for entry in &entries.items {
                println!(
                    "{:<32} {:<12} {:<18} {:<24} {}",
                    entry.occurred_at.to_string(),
                    entry.actor,
                    entry.action,
                    entry.subject,
                    entry
                        .source_ip
                        .clone()
                        .unwrap_or_else(|| "-".to_owned())
                );
            }

            if let Some(cursor) = &entries.next_cursor {
                println!("\nmore: --cursor {cursor}");
            }
        }
        AuditCommand::Verify {
            anchors: Some(path),
            manifest_tip,
            tenant,
            principal,
            run,
        } => {
            let key = config
                .ledger_manifest_key
                .clone()
                .ok_or("LEDGER_MANIFEST_KEY is required")?;
            let scope = super::ledger_anchors::VerifyScope {
                tenant,
                principal,
                run_id: run,
            };
            let report = service
                .verify_ledger_anchors(path, key, manifest_tip, scope)
                .await?;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(report.alarm());
        }
        AuditCommand::Verify { anchors: None, .. } => {
            let report = service.verify_audit_chain().await?;

            if report.unchained > 0 {
                println!(
                    "{} row(s) outside the chain (written before it, or by a replica that was not upgraded)",
                    report.unchained
                );
            }

            match report.broken {
                Some(broken) => {
                    return Err(format!(
                        "audit chain broken at event {}: {}",
                        broken.id, broken.reason
                    )
                    .into());
                }
                // No hashed rows but some unhashed ones: either the chain was
                // removed or nothing has been written since the migration.
                // Either way, saying "intact" would be a false assurance.
                None if report.verified == 0 && report.unchained > 0 => {
                    return Err(
                        "no hashed audit rows: the log predates the chain or the chain was removed; \
                         verification proves nothing"
                            .into(),
                    );
                }
                None if report.verified == 0 => println!(
                    "no audit events to verify: an emptied log looks the same as a new one"
                ),
                None => println!(
                    "chain intact: {} rows verified from event {}",
                    report.verified,
                    report.chain_start.unwrap_or_default()
                ),
            }
        }
        AuditCommand::AnchorDay { date, tenant } => {
            let manifest = config
                .ledger_manifest
                .as_ref()
                .ok_or("LEDGER_MANIFEST_PATH and LEDGER_MANIFEST_KEY are required")?;
            let day = super::ledger_anchors::parse_day(&date)?;
            let report = service
                .anchor_ledger_day(actor, manifest, day, tenant.as_deref())
                .await?;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(report.alarm());
        }
        AuditCommand::PruneLedger { tenant } => {
            let manifest = config
                .ledger_manifest
                .as_ref()
                .ok_or("LEDGER_MANIFEST_PATH and LEDGER_MANIFEST_KEY are required")?;
            let report = service
                .prune_ledger(
                    actor,
                    manifest,
                    config.data_audit.retention,
                    tenant.as_deref(),
                )
                .await?;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(report.refused() > 0);
        }
        AuditCommand::Data {
            limit,
            cursor,
            since,
            tenant,
            format,
        } => {
            let since = since
                .as_deref()
                .map(|value| {
                    time::OffsetDateTime::parse(
                        value,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .map_err(|_| "`--since` must be an RFC 3339 timestamp".to_owned())
                })
                .transpose()?;

            let page = PageRequest::new(limit, cursor)?;
            let entries = service
                .list_data_audit(page, since, tenant.as_deref())
                .await?;

            write_data_audit_page(
                &entries,
                format,
                config.environment.as_str(),
                io::stdout().lock(),
                io::stderr().lock(),
            )?;
        }
    }

    Ok(false)
}

fn write_data_audit_page(
    entries: &Page<DataAuditEntry>,
    format: AuditFormat,
    environment: &str,
    mut output: impl Write,
    mut diagnostics: impl Write,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if format == AuditFormat::Evidence {
        for entry in &entries.items {
            serde_json::to_writer(&mut output, &EvidenceView::from_entry(entry, environment))?;
            writeln!(output)?;
        }

        if let Some(cursor) = &entries.next_cursor {
            writeln!(diagnostics, "more: --cursor {cursor}")?;
        }
        return Ok(());
    }

    if entries.items.is_empty() {
        writeln!(output, "no data audit events")?;
        return Ok(());
    }

    for entry in &entries.items {
        let event = &entry.event;

        writeln!(
            output,
            "{:<32} {:<12} {:<20} {:<18} {:<8} {}",
            event.occurred_at.to_string(),
            event.tenant_id,
            event.subject.as_deref().unwrap_or("-"),
            event
                .tool_name
                .as_deref()
                .or(event.mcp_method.as_deref())
                .unwrap_or("-"),
            event.decision,
            event
                .status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "-".to_owned())
        )?;

        // Claims and the caller's run id are the point of recording
        // them; printing them only when present keeps the common line
        // readable. Envelope metadata alone is not worth a line.
        let has_detail = event
            .detail
            .as_object()
            .is_some_and(|detail| {
                detail.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "event_id" | "trace_id" | "span_id" | "environment" | "service_version"
                    )
                })
            });

        if has_detail {
            writeln!(output, "  {}", event.detail)?;
        }
    }

    if let Some(cursor) = &entries.next_cursor {
        writeln!(output, "\nmore: --cursor {cursor}")?;
    }

    Ok(())
}

async fn run_ledger_command(
    service: &AdminService,
    command: LedgerCommand,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match command {
        LedgerCommand::Outcomes {
            tenant,
            hours,
            settle_seconds,
        } => {
            if !(1..=720).contains(&hours) {
                return Err("--hours must be between 1 and 720".into());
            }
            if settle_seconds > 86_400 {
                return Err("--settle-seconds must be at most 86400".into());
            }
            let report = service
                .outcome_completeness(
                    tenant.as_deref(),
                    Duration::hours(i64::from(hours)),
                    Duration::seconds(i64::from(settle_seconds)),
                )
                .await?;
            let scope = tenant.as_deref().map_or_else(
                || "all tenants".to_owned(),
                |tenant| format!("tenant `{tenant}`"),
            );
            println!("outcome completeness for {scope}, last {hours}h (settle {settle_seconds}s):");
            println!("  settled requests:  {}", report.settled_requests);
            println!("  known outcomes:    {}", report.known_outcomes);
            println!(
                "  unknown outcomes:  {} ({:.2}%)",
                report.unknown_outcomes,
                report.unknown_ratio() * 100.0
            );
            println!("  pending:           {}", report.pending_requests);
            println!("  unjoinable calls:  {}", report.unjoinable_calls);
            if report.settled_requests > 0 && report.known_outcomes == 0 {
                println!();
                println!(
                    "No outcome rows matched. A deployment with DATA_AUDIT_ENABLED=false writes \
                     none,"
                );
                println!("and this report cannot tell that apart from lost rows.");
            }
            if !report.is_complete() {
                return Err("outcome completeness has a gap: unknown or unjoinable calls".into());
            }
        }
        LedgerCommand::Verify {
            tenant,
            run,
            principal,
        } => match run {
            Some(run_id) => {
                let principal = principal.ok_or("--principal is required with --run")?;
                if principal.trim().is_empty() {
                    return Err("--principal must not be blank".into());
                }
                let run = crate::ledger::RunKey::new(&tenant, &principal, &run_id);
                let report = service.verify_run_ledger(&run).await?;

                if let Some(broken) = report.broken {
                    return Err(format!(
                        "ledger chain broken at tenant `{}` principal `{}` run `{}` seq {}: {}",
                        broken.run.tenant_id,
                        broken.run.principal,
                        broken.run.run_id,
                        broken.seq,
                        broken.reason
                    )
                    .into());
                }

                println!(
                    "chain intact: {} rows, seq {}..{}",
                    report.verified,
                    report.first_seq.unwrap_or(0),
                    report.last_seq.unwrap_or(0)
                );
            }
            None => {
                let report = service
                    .verify_tenant_ledger(&tenant)
                    .await?;

                if let Some(broken) = report.broken {
                    return Err(format!(
                        "ledger chain broken at tenant `{}` principal `{}` run `{}` seq {}: {}",
                        broken.run.tenant_id,
                        broken.run.principal,
                        broken.run.run_id,
                        broken.seq,
                        broken.reason
                    )
                    .into());
                }

                if report.runs == 0 {
                    println!("no runs for tenant `{tenant}`");
                } else {
                    println!(
                        "chain intact: {} runs ({} skipped by retention), {} rows",
                        report.runs, report.skipped, report.verified
                    );
                }
            }
        },
    }

    Ok(())
}

async fn run_key_command(
    service: &AdminService,
    actor: &Actor,
    command: KeyCommand,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match command {
        KeyCommand::Create {
            client,
            scopes,
            expires_in_days,
        } => {
            let expires_at = match expires_in_days {
                Some(days) => {
                    if !(1..=crate::admin::MAX_KEY_EXPIRY_DAYS).contains(&days) {
                        return Err(format!(
                            "expires_in_days must be between 1 and {}",
                            crate::admin::MAX_KEY_EXPIRY_DAYS
                        )
                        .into());
                    }

                    Some(
                        OffsetDateTime::now_utc()
                            .checked_add(Duration::days(days))
                            .ok_or("expiry is too far in the future")?,
                    )
                }
                None => None,
            };

            print_issued(
                &service
                    .issue_key(actor, &client, &scopes, expires_at)
                    .await?,
            );
        }
        KeyCommand::Rotate { key_id } => {
            let issued = service
                .rotate_key(actor, &key_id)
                .await?;
            println!("key `{key_id}` revoked");
            print_issued(&issued);
        }
        KeyCommand::Revoke { key_id } => {
            service
                .revoke_key(actor, &key_id)
                .await?;
            println!("key `{key_id}` revoked");
        }
        KeyCommand::List {
            client,
            limit,
            cursor,
        } => {
            let page = PageRequest::new(limit, cursor)?;
            let keys = service.list_keys(&client, page).await?;

            if keys.items.is_empty() {
                println!("no keys for client `{client}`");
                return Ok(());
            }

            for key in &keys.items {
                print_key_summary(key);
            }

            if let Some(cursor) = &keys.next_cursor {
                println!("\nmore: --cursor {cursor}");
            }
        }
    }

    Ok(())
}

async fn run_upstream_command(
    service: &AdminService,
    actor: &Actor,
    command: UpstreamCommand,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match command {
        UpstreamCommand::Rm { id } => {
            service
                .delete_upstream(actor, &id)
                .await?;
            println!("upstream `{id}` deleted");
        }
        UpstreamCommand::List { limit, cursor } => {
            let page = PageRequest::new(limit, cursor)?;
            let upstreams = service.list_upstreams(page).await?;

            if upstreams.items.is_empty() {
                println!("no upstreams configured");
                return Ok(());
            }

            for upstream in &upstreams.items {
                println!(
                    "{:<20} {:<44} timeout={}ms{}{}",
                    upstream.id,
                    upstream.base_url,
                    upstream.timeout_ms,
                    upstream
                        .audience
                        .as_deref()
                        .map(|audience| format!("  audience={audience}"))
                        .unwrap_or_default(),
                    upstream
                        .exchange_scope
                        .as_deref()
                        .map(|scope| format!("  scope={scope}"))
                        .unwrap_or_default()
                );
            }

            if let Some(cursor) = &upstreams.next_cursor {
                println!("\nmore: --cursor {cursor}");
            }
        }
        UpstreamCommand::Put {
            id,
            base_url,
            timeout_ms,
            audience,
            exchange_scope,
        } => {
            service
                .put_upstream(
                    actor,
                    &id,
                    &base_url,
                    timeout_ms,
                    audience.as_deref(),
                    exchange_scope.as_deref(),
                )
                .await?;
            println!(
                "upstream `{id}` -> {base_url} (timeout {timeout_ms}ms{}{})",
                audience
                    .as_deref()
                    .map(|audience| format!(", audience {audience}"))
                    .unwrap_or_default(),
                exchange_scope
                    .as_deref()
                    .map(|scope| format!(", scope {scope}"))
                    .unwrap_or_default()
            );
        }
    }

    Ok(())
}

async fn run_route_command(
    service: &AdminService,
    actor: &Actor,
    command: RouteCommand,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match command {
        RouteCommand::Rm { id } => {
            service.delete_route(actor, &id).await?;
            println!("route `{id}` deleted");
        }
        RouteCommand::Put {
            id,
            prefix,
            upstream,
            methods,
            rewrite,
            tenant,
            scopes,
            replace_scopes,
            tool_policy,
            request_timeout_ms,
            max_response_bytes,
            disabled,
            enable,
            priority,
        } => {
            let tool_policy = match tool_policy {
                Some(json) => Some(
                    serde_json::from_str::<crate::mcp::ToolPolicy>(&json)
                        .map_err(|error| format!("invalid --tool-policy JSON: {error}"))?,
                ),
                None => None,
            };
            let scopes = if scopes.is_empty() && !replace_scopes {
                None
            } else {
                Some(scopes)
            };
            let enabled = if enable {
                Some(true)
            } else if disabled {
                Some(false)
            } else {
                None
            };

            service
                .put_route(
                    actor,
                    RouteSpec {
                        id: id.clone(),
                        path_prefix: prefix.clone(),
                        methods,
                        upstream_id: upstream,
                        rewrite_prefix: rewrite,
                        tenant_id: tenant,
                        scopes,
                        tool_policy,
                        request_timeout_ms,
                        max_response_bytes,
                        enabled,
                        priority,
                    },
                )
                .await?;

            println!("route `{id}` configured on `{prefix}`");
        }
        RouteCommand::List { limit, cursor } => {
            let page = PageRequest::new(limit, cursor)?;
            let routes = service.list_routes(page).await?;

            if routes.items.is_empty() {
                println!("no routes configured");
                return Ok(());
            }

            for route in routes.items {
                let tools = match route.tool_policy.mode {
                    crate::mcp::ToolMode::Off => "tools=off",
                    crate::mcp::ToolMode::AllowList => "tools=allow_list",
                };
                let timeout = route
                    .request_timeout_ms
                    .map(|ms| format!(" timeout={ms}ms"))
                    .unwrap_or_default();
                let cap = route
                    .max_response_bytes
                    .map(|bytes| format!(" cap={bytes}B"))
                    .unwrap_or_default();
                let sequence = route
                    .tool_policy
                    .sequence
                    .as_ref()
                    .map(|_| " sequence=on")
                    .unwrap_or_default();

                println!(
                    "{:<20} {:<24} {:<10} -> {}  {}{}{}{}  {}{}{}{}",
                    route.id,
                    route.path_prefix,
                    route.methods.join(","),
                    route.upstream_id,
                    match &route.rewrite_prefix {
                        Some(rewrite) => format!("rewrite {rewrite}"),
                        None => "strip prefix".to_owned(),
                    },
                    match &route.tenant_id {
                        Some(tenant) => format!("  tenant {tenant}"),
                        None => String::new(),
                    },
                    if route.enabled { "" } else { "  (disabled)" },
                    if route.scopes.is_empty() {
                        String::new()
                    } else {
                        format!("  scopes={}", route.scopes.join(","))
                    },
                    tools,
                    timeout,
                    cap,
                    sequence
                );
            }

            if let Some(cursor) = &routes.next_cursor {
                println!("\nmore: --cursor {cursor}");
            }
        }
    }

    Ok(())
}

fn print_issued(issued: &IssuedKey) {
    println!("key id : {}", issued.key_id);
    println!("token  : {}", issued.token);
    println!("scopes : {}", join_or_none(&issued.scopes));
    println!(
        "expires: {}",
        issued
            .expires_at
            .map(|expires_at| expires_at.to_string())
            .unwrap_or_else(|| "never".to_owned())
    );
    eprintln!("\nthe token is shown once; store it now");
}

fn print_key_summary(key: &KeySummary) {
    let state = if key.revoked_at.is_some() {
        "revoked"
    } else {
        "active"
    };

    println!(
        "{:<22} {:<8} scopes={} created={} expires={}",
        key.key_id,
        state,
        join_or_none(&key.scopes),
        key.created_at,
        key.expires_at
            .map(|expires_at| expires_at.to_string())
            .unwrap_or_else(|| "never".to_owned())
    );
    println!("{:22} client={}", "", key.client_id);
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        values.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_data_audit_export_only_prints_a_message_in_table_mode() {
        let page = Page {
            items: Vec::new(),
            next_cursor: None,
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();

        write_data_audit_page(
            &page,
            AuditFormat::Evidence,
            "test",
            &mut output,
            &mut diagnostics,
        )
        .expect("write evidence page");
        assert!(output.is_empty());
        assert!(diagnostics.is_empty());

        write_data_audit_page(
            &page,
            AuditFormat::Table,
            "test",
            &mut output,
            &mut diagnostics,
        )
        .expect("write table page");
        assert_eq!(output, b"no data audit events\n");
        assert!(diagnostics.is_empty());
    }
}
