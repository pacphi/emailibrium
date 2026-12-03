use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer};

// Shared modules are imported from the library rather than re-declared with
// `mod`. Re-declaring them compiled each one into both crates as a separate
// type identity, so a library-side tool handler could not accept anything
// taken from `AppState` — and `backend/tests/` could not reach the MCP server
// at all (design §1.5). These re-exports keep `crate::db::X` resolving inside
// the binary's own modules.
pub use emailibrium::{
    cache, config, content, db, email, events, mcp, middleware, principal, rules, sync_lock, tools,
    vectors,
};

// Binary-only: everything below depends on `AppState`.
mod api;
mod cleanup;

pub use vectors::config::VectorConfig;

/// Shared application state accessible by all route handlers.
#[derive(Clone)]
pub struct AppState {
    pub vector_service: Arc<vectors::VectorService>,
    pub db: Arc<db::Database>,
    /// SeaORM handle over the SAME underlying pool as `db` (ADR-036). Every
    /// query goes through this; `db` above remains the composition-root enum
    /// (connect/migrations) and the `Arc<Database>` constructor currency —
    /// retiring it from constructor signatures is deliberately deferred
    /// (pl-database-enum-in-signatures, optimization-pass candidate).
    pub orm: sea_orm::DatabaseConnection,
    pub redis: Option<Arc<cache::RedisCache>>,
    pub ingestion_broadcast: api::ingestion::IngestionBroadcast,
    pub oauth_manager: Arc<email::oauth::OAuthManager>,
    pub event_bus: events::EventBus,
    /// Chat service for AI-assisted email conversations (R-07).
    /// `None` when no generative model is configured.
    pub chat_service: Option<Arc<vectors::chat::ChatService>>,
    /// RAG pipeline for email-aware chat (ADR-022).
    pub rag_pipeline: Option<Arc<vectors::rag::RagPipeline>>,
    /// Background poll scheduler for periodic email sync.
    pub poll_scheduler: Option<email::poll_scheduler::PollSchedulerHandle>,
    /// YAML configuration loaded from `config/` directory.
    pub yaml_config: Arc<vectors::yaml_config::YamlConfig>,
    /// Per-account pipeline locks preventing concurrent sync/ingestion runs.
    pub pipeline_locks: sync_lock::AccountLockMap,
    /// Tool-calling provider for agentic chat orchestration (ADR-028).
    /// `None` until a cloud provider with native tool-calling is configured.
    pub tool_calling_provider: Option<Arc<dyn vectors::tool_calling::ToolCallingProvider>>,
    /// Pending tool-call confirmations awaiting user approval (ADR-028).
    pub pending_confirmations: Arc<Mutex<HashMap<String, api::ai::PendingConfirmation>>>,
    /// Outlook device-code sign-ins in progress (milestone 6). The device
    /// code itself stays here, never in a response.
    pub device_flows: Arc<email::device_flow::DeviceFlowRegistry>,
    /// Cleanup planning repository (ADR-030 / DDD-008 addendum).
    pub cleanup_plan_repo: Arc<cleanup::repository::SeaOrmCleanupPlanRepo>,
    /// Cleanup apply orchestrator (Phase C, ADR-030 §C / DDD-008 addendum).
    pub apply_orchestrator: Arc<cleanup::orchestrator::ApplyOrchestrator>,
    /// Cleanup audit log writer (Phase D, ADR-030 §Security; GDPR
    /// right-to-explanation surface).
    pub cleanup_audit_writer: Arc<dyn cleanup::audit::CleanupAuditWriter>,
    /// Cleanup telemetry emitter (Phase D, ADR-030 §Security).
    pub cleanup_telemetry: Arc<cleanup::telemetry::TelemetryEmitter>,
    /// The one tool registry, shared by the MCP transport and the chat
    /// orchestrator (ADR-028 follow-on, task A1). It owns the rate limiter, so
    /// both paths draw on the same budget.
    pub tools: Arc<tools::ToolRegistry>,
}

/// Narrow `AppState` down to what tool handlers are allowed to see.
///
/// This impl is the only place the two worlds meet, and it stays binary-side on
/// purpose: `tools` is reachable from `backend/tests/`, `AppState` is not, so a
/// handler that took `AppState` would be untestable (design §1.5).
impl From<&AppState> for tools::ToolContext {
    fn from(state: &AppState) -> Self {
        // Deliberately `wired` rather than the builders: every always-available
        // service is a required argument, so one cannot be forgotten. The
        // builder form let `sync_progress` and `pipeline_locks` ship as `None`,
        // which was neither a compile error nor a test failure — just two tools
        // reporting "not configured" in production forever.
        tools::ToolContext::wired(
            state.db.clone(),
            state.vector_service.clone(),
            state.oauth_manager.clone(),
            state.ingestion_broadcast.clone(),
            state.pipeline_locks.clone(),
            state.poll_scheduler.clone(),
        )
        .with_mail_writer(Arc::new(OrchestratorMailWriter {
            orchestrator: state.apply_orchestrator.clone(),
        }) as Arc<dyn tools::mail_writer::MailWriter>)
    }
}

/// The real `tools::mail_writer::MailWriter` implementation — see that
/// trait's module doc for why it exists at all (the lib crate's `ToolContext`
/// cannot hold this binary's own locally-compiled `cleanup::orchestrator`
/// types directly). Resolves a live provider through
/// `ApplyOrchestrator::provider_factory`, the same hardened, already-wired
/// path `AccountWorker` uses for every other apply — no connection or
/// provider logic is reimplemented here.
struct OrchestratorMailWriter {
    orchestrator: Arc<cleanup::orchestrator::ApplyOrchestrator>,
}

#[async_trait::async_trait]
impl tools::mail_writer::MailWriter for OrchestratorMailWriter {
    async fn archive(
        &self,
        account_id: &str,
        provider_message_id: &str,
    ) -> Result<email::provider::ArchiveOutcome, tools::mail_writer::MailWriteError> {
        let resolved = self
            .orchestrator
            .provider_factory
            .provider_for(account_id)
            .await
            .map_err(|e| tools::mail_writer::MailWriteError::AccountNotFound(e.to_string()))?;
        resolved
            .provider
            .archive_for_undo(&resolved.access_token, provider_message_id)
            .await
            .map_err(|e| tools::mail_writer::MailWriteError::Provider(e.to_string()))
    }

    async fn unarchive(
        &self,
        account_id: &str,
        provider_message_id: &str,
        undo: Option<&email::provider::UndoHandle>,
    ) -> Result<email::provider::RestoreOutcome, tools::mail_writer::MailWriteError> {
        let resolved = self
            .orchestrator
            .provider_factory
            .provider_for(account_id)
            .await
            .map_err(|e| tools::mail_writer::MailWriteError::AccountNotFound(e.to_string()))?;
        let handle = match tools::mail_writer::undo_handle_for(resolved.kind, undo) {
            Ok(handle) => handle,
            Err(why) => return Ok(email::provider::RestoreOutcome::Skipped(why)),
        };
        resolved
            .provider
            .restore_from_archive(&resolved.access_token, provider_message_id, &handle)
            .await
            .map_err(|e| tools::mail_writer::MailWriteError::Provider(e.to_string()))
    }
}

/// Which transport the MCP server is served over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpMode {
    /// Streamable HTTP at `/api/v1/mcp`, alongside the REST API.
    Http,
    /// JSON-RPC over stdin/stdout, for spawn-based clients. No HTTP listener.
    Stdio,
}

/// Resolve the MCP transport mode: `--mcp-stdio` flag, then
/// `EMAILIBRIUM_MCP_MODE`, then HTTP.
///
/// Read directly from the process environment rather than through the figment
/// config chain, and deliberately so. That chain reads `config.yaml` and
/// `config.local.yaml` at the repo root and NEITHER FILE EXISTS — figment
/// treats a missing `Yaml::file` as a no-op, so a config-file tier would be
/// documentation for something that cannot work. (`config/app.yaml` is a
/// different file, consumed by a separate pass, and a mode key placed there is
/// silently ignored.) Figment's `.split("_")` would also make any multi-word
/// key under `mcp` unreachable from the environment.
///
/// Spawn-based MCP clients pass argv and environment and cannot edit config
/// files, so those are exactly the two tiers that matter.
///
/// Called before tracing is initialised: the console layer's destination
/// depends on the answer.
fn resolve_mcp_mode() -> McpMode {
    mcp_mode_from(
        std::env::args(),
        std::env::var("EMAILIBRIUM_MCP_MODE").ok().as_deref(),
    )
}

/// The precedence rule itself, separated from the process it reads.
///
/// Worth isolating because getting this wrong is silent: a client that asked
/// for stdio and got HTTP simply waits forever on a stream nobody writes.
fn mcp_mode_from(mut args: impl Iterator<Item = String>, env: Option<&str>) -> McpMode {
    if args.any(|a| a == "--mcp-stdio") {
        return McpMode::Stdio;
    }
    match env {
        Some("stdio") => McpMode::Stdio,
        _ => McpMode::Http,
    }
}

/// Serve MCP over stdin/stdout until the client disconnects.
///
/// Same server, same registry, same tools as the HTTP transport — only the
/// bytes travel differently.
async fn serve_mcp_stdio(
    ctx: Arc<tools::ToolContext>,
    registry: Arc<tools::ToolRegistry>,
) -> anyhow::Result<()> {
    use rmcp::ServiceExt;

    tracing::info!("MCP server serving over stdio");

    let server = mcp::server::EmailibriumMcpServer::new(ctx, registry);
    let running = server.serve(rmcp::transport::io::stdio()).await?;
    running.waiting().await?;

    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Resolved first: in stdio mode stdout carries JSON-RPC, so the console
    // log layer below must be redirected before it can write a single line.
    let mcp_mode = resolve_mcp_mode();

    // Initialize tracing: console + daily rotating file log (R-05).
    let log_dir = std::path::Path::new("data/logs");
    std::fs::create_dir_all(log_dir)?;

    let file_appender = tracing_appender::rolling::daily(log_dir, "emailibrium.log");
    let (non_blocking_file, _file_guard) = tracing_appender::non_blocking(file_appender);

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "emailibrium=info,tower_http=info".into());

    // In stdio mode the console layer goes to stderr with ANSI off. Left on
    // stdout it would interleave log lines and escape codes into the protocol
    // stream, surfacing as intermittent parse errors that look like anything
    // but a logging problem.
    let console_layer = match mcp_mode {
        McpMode::Http => tracing_subscriber::fmt::layer().with_ansi(true).boxed(),
        McpMode::Stdio => tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .boxed(),
    };

    tracing_subscriber::registry()
        .with(env_filter)
        .with(console_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(non_blocking_file),
        )
        .with(middleware::log_scrub::ScrubLayer)
        .init();

    let args: Vec<String> = std::env::args().collect();

    // ── CLI: --healthcheck ────────────────────────────────────────────
    // docker-compose.yml's backend healthcheck runs `/app/emailibrium
    // --healthcheck`. It has to be the binary rather than an HTTP probe because
    // the runtime image (debian:trixie-slim + ca-certificates/libssl3/libstdc++6)
    // ships neither wget nor curl.
    //
    // This flag existed in the compose file long before it existed here, so the
    // unrecognised argument fell through to normal startup: the healthcheck
    // launched a SECOND server every 30s, which then failed to bind the port,
    // and the container could never report healthy.
    //
    // Probes the already-running server over loopback and exits 0/1. Deliberately
    // does NOT touch the database or vector store directly — it must observe the
    // same thing an external caller would.
    if args.iter().any(|a| a == "--healthcheck") {
        let config = VectorConfig::load()?;
        // Bind host may be 0.0.0.0; always probe loopback from inside the container.
        let url = format!("http://127.0.0.1:{}/healthz", config.port);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()?;
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => {
                eprintln!("healthcheck: {} returned HTTP {}", url, resp.status());
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("healthcheck: {url} unreachable: {e}");
                std::process::exit(1);
            }
        }
    }

    // ── CLI: --download-model <model_id> (ADR-013, Phase 3) ──────────
    if let Some(pos) = args.iter().position(|a| a == "--download-model") {
        if let Some(model_id) = args.get(pos + 1) {
            return vectors::model_download::run_download_model_by_id(model_id)
                .map_err(|e| anyhow::anyhow!("{e}"));
        } else {
            eprintln!("Usage: emailibrium --download-model <model-id>");
            eprintln!("Run 'just models' to see available models.");
            std::process::exit(1);
        }
    }

    // ── CLI: --download-models (ADR-013, item #33) ────────────────────
    if args.iter().any(|a| a == "--download-models") {
        // Parse optional --models-dir and --model flags.
        let models_dir = args
            .windows(2)
            .find(|w| w[0] == "--models-dir")
            .map(|w| w[1].clone());

        let specific_models: Option<Vec<String>> = {
            let model_args: Vec<String> = args
                .windows(2)
                .filter(|w| w[0] == "--model")
                .map(|w| w[1].clone())
                .collect();
            if model_args.is_empty() {
                None
            } else {
                Some(model_args)
            }
        };

        return vectors::model_download::run_download_models_cli(specific_models, models_dir)
            .map_err(|e| anyhow::anyhow!("{e}"));
    }

    // ── CLI: --verify-models (ADR-013, item #32) ──────────────────────
    if args.iter().any(|a| a == "--verify-models") {
        let models_dir = args
            .windows(2)
            .find(|w| w[0] == "--models-dir")
            .map(|w| w[1].clone());

        let dir = vectors::model_integrity::resolve_models_dir(models_dir.as_deref());
        let manifest = vectors::model_integrity::ModelManifest::default();
        let results = vectors::model_integrity::verify_all_models(&dir, &manifest);

        println!("Model Integrity Verification");
        println!("============================");
        for result in &results {
            let status = if result.verified { "OK" } else { "FAIL" };
            println!("  [{status}] {}: {}", result.model, result.file_path);
            if let Some(err) = &result.error {
                println!("       {err}");
            }
        }
        let ok_count = results.iter().filter(|r| r.verified).count();
        println!("\n{ok_count}/{} models verified", results.len());
        return Ok(());
    }

    tracing::info!("Starting Emailibrium backend");

    // Load YAML configuration from config/ directory (prompts, tuning, classification, etc.)
    let yaml_config = Arc::new(
        vectors::yaml_config::load_yaml_config("../config").unwrap_or_else(|e| {
            tracing::warn!("Failed to load YAML config: {e} — using defaults");
            vectors::yaml_config::YamlConfig::default()
        }),
    );

    // ── Provider validation summary (Phase 1) ──────────────────────────
    validate_provider_catalog(&yaml_config);

    // Load configuration from Figment (config.yaml + env vars), then apply
    // app.yaml path overrides as fallback defaults.
    let mut config = VectorConfig::load()?;
    config.apply_yaml_path_defaults(&yaml_config.app.paths);

    // Fail before opening the mailbox or initializing models if HTTP access
    // has no operator-managed credential. Stdio retains its process boundary.
    let http_auth = if mcp_mode == McpMode::Http {
        Some(
            middleware::local_auth::LocalAuth::from_environment(
                &yaml_config.app.security.jwt_secret_env,
                &config.security.allowed_origins,
            )
            .map_err(anyhow::Error::msg)?,
        )
    } else {
        None
    };

    // Initialize database
    let db = Arc::new(db::Database::connect(&config.database_url).await?);
    // Name the backend that was actually connected — the only startup evidence of
    // WHICH database this deployment is running on. .github/workflows/smoke.yml
    // asserts on this line to prove a postgres:// deployment is genuinely on
    // PostgreSQL (it silently ran SQLite before — ADR-033 Context). The URL itself is
    // never logged: it carries the database password.
    // Provenance rides on the same line rather than a separate WARN. The hazard being
    // guarded is a one-time upgrade surprise — this variable used to be inert, so a
    // value left in a shell profile or a Compose .env was harmless and is not any more —
    // but warning on every start would also fire for every correctly configured
    // PostgreSQL deployment, which is how a warning becomes something people filter out.
    // Stated as fact on the info line, it answers "why am I on this database" without
    // crying wolf.
    let selected_by = if std::env::var_os("EMAILIBRIUM_DATABASE_URL").is_some() {
        " [selected by EMAILIBRIUM_DATABASE_URL]"
    } else {
        ""
    };
    tracing::info!(
        "{}{}",
        db.startup_backend_line(&config.database_url),
        selected_by
    );
    db.run_migrations().await?;
    // SeaORM handle over the SAME pool (ADR-036) — services port onto this
    // during the transition; the enum stays for not-yet-ported call sites.
    let orm = db.sea_orm();

    // Initialize Redis cache (optional -- graceful degradation if unavailable)
    let redis = if config.redis.enabled {
        match cache::RedisCache::connect(&config.redis.url).await {
            Ok(cache) => {
                tracing::info!("Redis cache enabled at {}", config.redis.url);
                Some(Arc::new(cache))
            }
            Err(e) => {
                tracing::warn!("Redis unavailable, continuing without cache: {e}");
                None
            }
        }
    } else {
        tracing::info!("Redis cache disabled by configuration");
        None
    };

    // ── Restore persisted user settings ──────────────────────────────────
    // Override config defaults with user's saved preferences from the
    // `app_settings` table so that model selections survive restarts.
    if let Ok(Some((saved_value,))) = {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
        db::entities::app_settings::Entity::find()
            .select_only()
            .column(db::entities::app_settings::Column::Value)
            .filter(db::entities::app_settings::Column::Key.eq("builtInLlmModel"))
            .into_tuple::<(String,)>()
            .one(&db.sea_orm())
            .await
    } {
        let saved_model = &saved_value;
        if !saved_model.is_empty() && saved_model != &config.generative.builtin.model_id {
            tracing::info!(
                saved = %saved_model,
                default = %config.generative.builtin.model_id,
                "Restoring user's persisted model selection"
            );
            config.generative.builtin.model_id = saved_model.clone();

            // Also update context_size from the model catalog for the saved model.
            if let Some(entry) = yaml_config
                .llm_catalog
                .providers
                .get("builtin")
                .and_then(|p| p.models.iter().find(|m| m.id == *saved_model))
            {
                config.generative.builtin.context_size = entry.context_size;
            }
        }
    }

    // Initialize vector service (pass Redis for L2 embedding cache)
    let vector_service = Arc::new(
        vectors::VectorService::new(
            config.clone(),
            db.clone(),
            redis.clone(),
            Some(&yaml_config),
        )
        .await?,
    );

    // ── Log AI configuration status ────────────────────────────────────
    tracing::info!(
        "Embedding: {} ({})",
        config.embedding.provider,
        config.embedding.model,
    );

    match config.generative.provider.as_str() {
        "builtin" => {
            let model = &config.generative.builtin.model_id;
            let gpu = config.generative.builtin.gpu_layers;

            if vector_service.generative.is_some() {
                tracing::info!(
                    "Generative: builtin ({}, gpu_layers={}) — ready",
                    model,
                    gpu,
                );
            } else {
                tracing::info!(
                    "Generative: builtin ({}) — not available (build with --features builtin-llm)",
                    model,
                );
            }
        }
        "ollama" => {
            tracing::info!(
                "Generative: Ollama ({}/{})",
                config.generative.ollama.classification_model,
                config.generative.ollama.chat_model,
            );
        }
        "cloud" => {
            tracing::info!(
                "Generative: cloud/{} ({})",
                config.generative.cloud.provider,
                config.generative.cloud.model,
            );
        }
        "openrouter" => {
            tracing::info!("Generative: openrouter ({})", config.generative.cloud.model,);
        }
        "none" => {
            tracing::info!("Generative: disabled (rule-based fallback only)");
        }
        other => {
            tracing::warn!(
                "Generative: unknown provider '{}', falling back to rule-based",
                other,
            );
        }
    }

    // Initialize OAuth manager for email account connections (DDD-005)
    // Consume the existing encryption-secret delivery explicitly. Figment's
    // underscore splitting cannot resolve this nested multi-word field.
    let encryption_env = if yaml_config.app.security.encryption_key_env.is_empty() {
        "EMAILIBRIUM_ENCRYPTION_MASTER_PASSWORD"
    } else {
        &yaml_config.app.security.encryption_key_env
    };
    let oauth_key = middleware::credentials::resolve_encryption_password(
        config.encryption.master_password.as_deref(),
        std::env::var(encryption_env).ok(),
        std::env::var("OAUTH_ENCRYPTION_KEY").ok(),
    );
    let oauth_manager = Arc::new(
        email::oauth::OAuthManager::new(
            (*db).clone(),
            oauth_key.as_ref().map(|secret| secret.as_str()),
        )
        .with_outlook_device_code(config.oauth.outlook_device_code.clone()),
    );
    drop(oauth_key);

    // Initialize domain event bus (Audit Item #20)
    let event_bus = events::EventBus::default_capacity();

    // Register a tracing handler for domain events
    event_bus
        .on_event(std::sync::Arc::new(|envelope: &events::EventEnvelope| {
            tracing::debug!(
                event_type = %envelope.event_type,
                aggregate_id = %envelope.aggregate_id,
                event_id = %envelope.event_id,
                "Domain event published"
            );
        }))
        .await;

    // Initialize chat service using the generative router for provider failover (R-07).
    // Always created — when no backend provider is configured (e.g. "builtin"),
    // the frontend handles chat locally via its own generative router.
    let chat_service = Some(Arc::new(
        vectors::chat::ChatService::new(
            Duration::from_secs(yaml_config.tuning.chat.session_ttl_secs),
            yaml_config.tuning.chat.max_history_messages,
            vector_service.generative_router.clone(),
            yaml_config.tuning.llm.chat_max_tokens as u32,
        )
        .with_system_prompt({
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M %Z");
            format!(
                "The current date and time is: {now}\n\n{}",
                yaml_config.prompts.chat_assistant
            )
        }),
    ));

    // Initialize RAG pipeline for email-aware chat (ADR-022, DDD-010).
    // Build RagConfig from tuning.yaml so all RAG parameters (top_k, min_relevance_score,
    // max_context_tokens, include_body, max_body_chars) are driven by config/tuning.yaml.
    let mut rag_config = vectors::rag::RagConfig::from(&yaml_config.tuning.rag);
    rag_config.context_sufficiency_threshold =
        yaml_config.tuning.context.context_sufficiency_threshold;
    let rag_pipeline = Some(Arc::new(vectors::rag::RagPipeline::new(
        vector_service.hybrid_search.clone(),
        db.clone(),
        rag_config,
    )));

    // Create tool-calling provider before moving vector_service into AppState (ADR-028).
    let tool_calling_provider = vectors::tool_calling_providers::create_tool_calling_provider(
        &config.generative.provider,
        &vector_service.config,
        vector_service.inference_policy.clone(),
    );

    let cleanup_plan_repo = Arc::new(cleanup::repository::SeaOrmCleanupPlanRepo::new(orm.clone()));
    // Apply orchestrator (Phase C). Email providers map starts empty;
    // production wiring will populate per-account `EmailProvider` instances
    // after OAuth resolution. The unsubscribe service is shared.
    let cleanup_apply_job_repo = Arc::new(cleanup::repository::SeaOrmCleanupApplyJobRepo::new(
        orm.clone(),
    ));
    let cleanup_email_repo =
        Arc::new(cleanup::repository::SqlxEmailRepository { db: (*db).clone() })
            as Arc<dyn cleanup::domain::ports::EmailRepository>;
    let cleanup_rule_eval = Arc::new(cleanup::repository::SqlxRuleEvaluator { db: (*db).clone() })
        as Arc<dyn cleanup::domain::ports::RuleEvaluator>;
    let cleanup_account_state =
        Arc::new(cleanup::repository::SqlxAccountStateProvider { db: (*db).clone() })
            as Arc<dyn cleanup::domain::ports::AccountStateProvider>;
    let drift_detector = Arc::new(cleanup::orchestrator::DriftDetector::new(
        cleanup_account_state,
    ));
    let predicate_expander = Arc::new(cleanup::orchestrator::PredicateExpander::new(
        cleanup_rule_eval,
        cleanup_email_repo,
    ));
    let cleanup_audit_writer: Arc<dyn cleanup::audit::CleanupAuditWriter> =
        Arc::new(cleanup::audit::SqliteCleanupAuditWriter::new((*db).clone()));
    let cleanup_telemetry = Arc::new(cleanup::telemetry::TelemetryEmitter::new());
    // Item #1: build OAuth-derived EmailProvider factory. Gmail/Outlook
    // configs are sourced from the same OAuth config the rest of the app
    // reads; if env vars are missing the option is None and the factory
    // returns FactoryError::Config at apply time so the worker surfaces a
    // clear OpFailed event. IMAP/POP3 are unsupported by this factory today.
    let gmail_cfg_for_factory = {
        let oauth = &vector_service.config.oauth;
        let gmail = &oauth.gmail;
        match (
            std::env::var(&gmail.client_id_env),
            std::env::var(&gmail.client_secret_env),
        ) {
            (Ok(client_id), Ok(client_secret)) => Some(email::types::ProviderConfig {
                client_id,
                client_secret,
                redirect_uri: format!("{}/api/v1/auth/callback", oauth.redirect_base_url),
                auth_url: gmail.auth_url.clone(),
                token_url: gmail.token_url.clone(),
                scopes: gmail.scopes.clone(),
            }),
            _ => None,
        }
    };
    let outlook_cfg_for_factory = {
        let oauth = &vector_service.config.oauth;
        let outlook = &oauth.outlook;
        match (
            std::env::var(&outlook.client_id_env),
            std::env::var(&outlook.client_secret_env),
        ) {
            (Ok(client_id), Ok(client_secret)) => Some(email::types::ProviderConfig {
                client_id,
                client_secret,
                redirect_uri: format!("{}/api/v1/auth/callback", oauth.redirect_base_url),
                auth_url: outlook.auth_url(),
                token_url: outlook.token_url(),
                scopes: outlook.scopes.clone(),
            }),
            _ => None,
        }
    };
    let provider_factory: Arc<dyn cleanup::orchestrator::EmailProviderFactory> =
        Arc::new(cleanup::orchestrator::OAuthEmailProviderFactory::new(
            oauth_manager.clone(),
            gmail_cfg_for_factory,
            outlook_cfg_for_factory,
        ));

    let apply_orchestrator = Arc::new(
        cleanup::orchestrator::ApplyOrchestrator::new(
            cleanup_plan_repo.clone() as Arc<dyn cleanup::repository::CleanupPlanRepository>,
            cleanup_apply_job_repo as Arc<dyn cleanup::repository::CleanupApplyJobRepository>,
            drift_detector,
            predicate_expander,
            Arc::new(|_| cleanup::domain::operation::Provider::Gmail),
            Arc::new(email::unsubscribe::UnsubscribeService::new()),
        )
        .with_provider_factory(provider_factory)
        .with_audit(cleanup_audit_writer.clone())
        .with_telemetry(cleanup_telemetry.clone())
        .with_db((*db).clone()),
    );
    // One registry for the whole process. It owns the rate limiter, so building
    // it here rather than per MCP session is what stops a client from resetting
    // its own limit by reconnecting (design §2.3), and what lets the chat path
    // draw on the same budget.
    let tool_registry = Arc::new(tools::ToolRegistry::from_config(
        tools::config::ToolsConfig::load("../config"),
    ));

    let state = AppState {
        tools: tool_registry.clone(),
        vector_service,
        db,
        orm,
        redis,
        ingestion_broadcast: api::ingestion::IngestionBroadcast::default(),
        oauth_manager: oauth_manager.clone(),
        event_bus,
        chat_service,
        rag_pipeline,
        poll_scheduler: None, // Initialized below after state creation.
        yaml_config: yaml_config.clone(),
        pipeline_locks: sync_lock::AccountLockMap::default(),
        tool_calling_provider,
        pending_confirmations: Arc::new(Mutex::new(HashMap::new())),
        device_flows: Arc::new(email::device_flow::DeviceFlowRegistry::default()),
        cleanup_plan_repo,
        apply_orchestrator,
        cleanup_audit_writer,
        cleanup_telemetry,
    };

    // Start the background email poll scheduler.
    // The sync closure bridges the poll scheduler (lib crate) to the ingestion
    // code (binary crate) by capturing `state` and calling the same flow as
    // POST /api/v1/ingestion/start.
    let sync_state = state.clone();
    let sync_fn: email::poll_scheduler::SyncAccountFn = std::sync::Arc::new(move |account_id| {
        let s = sync_state.clone();
        Box::pin(async move {
            // Acquire per-account pipeline lock.
            let activity = sync_lock::PipelineActivity {
                job_id: uuid::Uuid::new_v4().to_string(),
                account_id: account_id.clone(),
                phase: "syncing".to_string(),
                started_at: chrono::Utc::now(),
                source: "poll".to_string(),
            };
            if let Err(existing) = s.pipeline_locks.try_acquire(&account_id, activity).await {
                tracing::debug!(
                    account_id = %account_id,
                    existing_source = %existing.source,
                    existing_phase = %existing.phase,
                    "Poll scheduler: skipping — pipeline already active"
                );
                return Ok(0);
            }

            // Phase 0: Sync from provider.
            let synced = match api::ingestion::sync_emails_from_provider(&s, &account_id).await {
                Ok(n) => n,
                Err((_status, msg)) => {
                    s.pipeline_locks.release(&account_id).await;
                    return Err(msg);
                }
            };

            s.pipeline_locks
                .update_phase(&account_id, "embedding")
                .await;

            // Phase 1+: Run ingestion pipeline on pending emails.
            // Always attempt ingestion — there may be pending embeddings from
            // a prior incomplete run even when no new emails were synced.
            if let Err(e) = s
                .vector_service
                .ingestion_pipeline
                .start_ingestion(&account_id)
                .await
            {
                // "already in progress" is expected when a job is running; don't warn.
                let msg = e.to_string();
                if !msg.contains("already in progress") {
                    tracing::warn!(
                        account_id = %account_id,
                        "Poll scheduler: ingestion pipeline failed: {e}"
                    );
                }
            }

            s.pipeline_locks.release(&account_id).await;
            Ok(synced)
        })
    });
    let poll_handle = email::poll_scheduler::start(oauth_manager, sync_fn, &yaml_config.app.sync);
    let state = AppState {
        poll_scheduler: Some(poll_handle),
        ..state
    };

    // ── Built-in LLM idle timeout + memory monitoring task ───────────
    // Spawns a periodic background task that:
    //   1. Unloads the built-in model if idle longer than configured timeout
    //   2. Uses shorter timeout on low-RAM machines
    //   3. Logs warnings when system memory usage exceeds threshold
    #[cfg(feature = "builtin-llm")]
    {
        if let Some(ref builtin_model) = state.vector_service.builtin_model {
            let model = builtin_model.clone();
            let llm_tuning = yaml_config.tuning.llm.clone();
            let os_overhead_mb = yaml_config.app.hardware.os_overhead_mb as u64;

            tokio::spawn(async move {
                let interval_secs = llm_tuning.memory_monitor_interval_secs;
                let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
                // Skip the first tick (fires immediately).
                interval.tick().await;

                tracing::info!(
                    interval_secs,
                    idle_timeout = llm_tuning.idle_timeout_secs,
                    low_ram_idle_timeout = llm_tuning.low_ram_idle_timeout_secs,
                    low_ram_threshold_gb = llm_tuning.low_ram_threshold_gb,
                    "LLM memory monitor started"
                );

                loop {
                    interval.tick().await;

                    // Determine effective idle timeout based on system RAM.
                    let total_ram_bytes = vectors::model_catalog::get_total_ram_bytes();
                    let total_ram_gb = total_ram_bytes / (1024 * 1024 * 1024);
                    let idle_timeout_secs =
                        if total_ram_gb <= llm_tuning.low_ram_threshold_gb as u64 {
                            tracing::debug!(
                                total_ram_gb,
                                threshold_gb = llm_tuning.low_ram_threshold_gb,
                                "Low RAM detected — using shorter idle timeout"
                            );
                            llm_tuning.low_ram_idle_timeout_secs
                        } else {
                            llm_tuning.idle_timeout_secs
                        };

                    // Check idle timeout and unload if needed.
                    if model.is_loaded().await {
                        model
                            .unload_if_idle(Duration::from_secs(idle_timeout_secs))
                            .await;
                    }

                    // Log memory warning if usage exceeds threshold.
                    let total_ram_mb = total_ram_bytes / (1024 * 1024);
                    let available_mb = total_ram_mb.saturating_sub(os_overhead_mb);
                    let used_ratio = if total_ram_mb > 0 {
                        1.0 - (available_mb as f32 / total_ram_mb as f32)
                    } else {
                        0.0
                    };
                    if used_ratio > llm_tuning.memory_warning_threshold {
                        tracing::warn!(
                            used_ratio = format!("{:.1}%", used_ratio * 100.0),
                            threshold =
                                format!("{:.0}%", llm_tuning.memory_warning_threshold * 100.0),
                            total_ram_mb,
                            available_mb,
                            "System memory usage exceeds warning threshold \
                             (periodic monitor)"
                        );
                    }
                }
            });
        }
    }

    // ── Trash/spam retention auto-purge task ────────────────────────────
    // Periodically hard-deletes emails that have been in trash or spam
    // longer than the configured retention period (default: 30 days).
    {
        let conn = state.db.sea_orm();
        let trash_days = yaml_config.app.email.trash_retention_days;
        let spam_days = yaml_config.app.email.spam_retention_days;
        tokio::spawn(async move {
            use db::entities::emails;

            // Run once per hour.
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                interval.tick().await;

                // Purge expired trash.
                if trash_days > 0 {
                    let purge =
                        purge_expired(&conn, emails::Column::IsTrash, purge_cutoff(trash_days))
                            .await;
                    match purge {
                        Ok(purged) if purged > 0 => {
                            tracing::info!(
                                purged,
                                retention_days = trash_days,
                                "Auto-purged expired trash emails"
                            );
                        }
                        Err(e) => tracing::warn!("Trash auto-purge failed: {e}"),
                        _ => {}
                    }
                }

                // Purge expired spam.
                if spam_days > 0 {
                    let purge =
                        purge_expired(&conn, emails::Column::IsSpam, purge_cutoff(spam_days)).await;
                    match purge {
                        Ok(purged) if purged > 0 => {
                            tracing::info!(
                                purged,
                                retention_days = spam_days,
                                "Auto-purged expired spam emails"
                            );
                        }
                        Err(e) => tracing::warn!("Spam auto-purge failed: {e}"),
                        _ => {}
                    }
                }
            }
        });
        tracing::info!(
            trash_retention_days = trash_days,
            spam_retention_days = spam_days,
            "Trash/spam auto-purge task started (hourly check)"
        );
    }

    // ── Label repair task ──────────────────────────────────────────────
    // Periodically scans the `emails` table for unresolved Gmail label IDs
    // (e.g. `Label_356207529`) and re-resolves them to human-readable names
    // by fetching the label map from the provider API.
    {
        let repair_hours = yaml_config.app.email.label_repair_interval_hours;
        if repair_hours > 0 {
            let state_clone = state.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                    u64::from(repair_hours) * 3600,
                ));
                loop {
                    interval.tick().await;
                    if let Err(e) = repair_unresolved_labels(&state_clone).await {
                        tracing::warn!("Label repair task failed: {e}");
                    }
                }
            });
            tracing::info!(
                interval_hours = repair_hours,
                "Label repair background task started"
            );
        }
    }

    // ── MCP server (ADR-028) ────────────────────────────────────────────
    // Mount the MCP Streamable HTTP transport at /api/v1/mcp so tool-calling
    // LLMs can access email operations via the Model Context Protocol.
    let tool_ctx = Arc::new(tools::ToolContext::from(&state));

    // In stdio mode the process is a pure MCP server over stdin/stdout: it
    // serves the same tools from the same registry, then returns without ever
    // binding a port or building the REST router.
    if mcp_mode == McpMode::Stdio {
        return serve_mcp_stdio(tool_ctx, state.tools.clone()).await;
    }

    let mcp_service = mcp::mcp_service(tool_ctx, state.tools.clone());
    tracing::info!("MCP server mounted at /api/v1/mcp");

    // OAuth redirects cannot carry the browser's same-site session cookie.
    // Only a pending, expiring state can cross this narrow callback exception;
    // the callback handler consumes it before any provider network request.
    let callback_manager = state.oauth_manager.clone();
    let auth = http_auth
        .expect("HTTP auth initialized before services")
        .with_oauth_state_validator(Arc::new(move |state| {
            callback_manager.is_pending_state(state)
        }));

    // Mount BOTH route trees before applying the shared authentication boundary.
    let app = Router::new()
        .nest("/api/v1", api::routes())
        .nest_service("/api/v1/mcp", mcp_service)
        .with_state(state)
        .layer(
            tower_http::trace::TraceLayer::new_for_http()
                .make_span_with(middleware::log_scrubbing::safe_request_span),
        );
    let mut app = middleware::local_auth::protect_http_router(app, auth);

    // ── Security headers (audit item #13 — CSP + hardening) ──────────
    // Uses the comprehensive security_headers_middleware which sets CSP,
    // X-Content-Type-Options, X-Frame-Options, X-XSS-Protection,
    // Referrer-Policy, Permissions-Policy, and HSTS in one middleware.
    // The app.yaml `security.hsts_max_age_secs` is used as the fallback
    // default when the HSTS_MAX_AGE env var is not set.
    if config.security.csp_enabled {
        middleware::security_headers::SecurityHeadersConfig::init_global(
            yaml_config.app.security.hsts_max_age_secs,
        );
        app = app.layer(axum::middleware::from_fn(
            middleware::security_headers::security_headers_middleware,
        ));
    }

    // ── HSTS header (R-05) ────────────────────────────────────────────
    // Figment config (`config.yaml`) takes priority; app.yaml `security.hsts_max_age_secs`
    // is used as fallback when the Figment value is the compile-time default.
    if config.security.hsts.enabled {
        let hsts_max_age = if config.security.hsts.max_age_secs == 63_072_000 {
            // Figment default matches compile-time default — prefer app.yaml value
            yaml_config.app.security.hsts_max_age_secs
        } else {
            config.security.hsts.max_age_secs
        };
        app = app.layer(middleware::hsts::hsts_layer(
            hsts_max_age,
            config.security.hsts.include_subdomains,
        ));
        tracing::info!(
            "HSTS enabled (max-age={}s, includeSubDomains={})",
            hsts_max_age,
            config.security.hsts.include_subdomains,
        );
    }

    // ── Log scrubbing middleware (R-05) ─────────────────────────────
    app = app.layer(axum::middleware::from_fn(
        middleware::log_scrubbing::log_scrubbing_middleware,
    ));

    // ── Rate limiting (R-05) ──────────────────────────────────────────
    // app.yaml `security.rate_limit_capacity` and `security.rate_limit_refill_per_sec`
    // serve as fallback defaults when env vars / presets don't specify global limits.
    if config.security.rate_limit.enabled {
        let rl_config = middleware::rate_limit::RateLimitConfig::from_env_with_yaml_fallback(
            yaml_config.app.security.rate_limit_capacity,
            yaml_config.app.security.rate_limit_refill_per_sec,
        );
        let (capacity, refill_rate) = rl_config.get_capacity_and_rate("global");
        let limiter = std::sync::Arc::new(middleware::rate_limit::RateLimiter::new_in_memory(
            capacity,
            refill_rate,
            "global".to_string(),
        ));
        app = app
            .layer(axum::middleware::from_fn(
                middleware::rate_limit::rate_limit_middleware,
            ))
            .layer(axum::Extension(limiter));
        tracing::info!(
            "Rate limiting enabled (capacity={}, refill_rate={:.2}/s, preset=env+app.yaml)",
            capacity,
            refill_rate,
        );
    }

    // Start server
    let addr = format!("{}:{}", config.host, config.port);
    tracing::info!(address = %addr, authentication = "required", session_hours = 8, "Listening with local engine authentication");
    let listener = TcpListener::bind(&addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;

    Ok(())
}

/// Log a startup validation summary for each provider in the model catalogs.
///
/// - **builtin**: checks if GGUF files exist in the HuggingFace cache or local cache dir.
/// - **ollama**: pings the base URL (non-blocking, just logs).
/// - **cloud providers**: checks if the required API key env var is set.
fn validate_provider_catalog(yaml_config: &vectors::yaml_config::YamlConfig) {
    // ── LLM catalog ────────────────────────────────────────────────────
    let hf_cache = dirs::home_dir()
        .map(|h| h.join(".cache/huggingface/hub"))
        .unwrap_or_default();

    for (provider_name, provider) in &yaml_config.llm_catalog.providers {
        let total = provider.models.len();

        match provider_name.as_str() {
            "builtin" => {
                let mut cached_count = 0u32;
                for model in &provider.models {
                    let repo = model.repo_id.as_deref().unwrap_or("");
                    let file = model.filename.as_deref().unwrap_or("");
                    let cache_key = repo.replace('/', "--");
                    let in_hf = hf_cache.join(format!("models--{cache_key}")).exists();
                    // Also check the default local cache dir.
                    let in_local = if !file.is_empty() {
                        std::path::Path::new(file).exists()
                    } else {
                        false
                    };
                    let is_cached = in_hf || in_local;
                    if is_cached {
                        cached_count += 1;
                    }
                    tracing::debug!(
                        model_id = %model.id,
                        cached = is_cached,
                        "builtin model cache status"
                    );
                }
                tracing::info!(
                    "Provider builtin: {total} models configured, {cached_count} cached"
                );
            }
            "ollama" => {
                // Use the catalog base_url, falling back to app.yaml provider config.
                let app_ollama_url = &yaml_config.app.providers.ollama.base_url;
                let base_url = provider
                    .base_url
                    .as_deref()
                    .unwrap_or(app_ollama_url.as_str());
                tracing::info!("Provider ollama: {total} models configured, base_url={base_url}");
                // Non-blocking ping — spawn a task so it doesn't delay startup.
                // Use the configured Ollama fetch timeout from app.yaml network settings.
                let url = format!("{base_url}/api/tags");
                let timeout_ms = yaml_config.app.network.ollama_fetch_timeout_ms;
                tokio::spawn(async move {
                    match reqwest::Client::new()
                        .get(&url)
                        .timeout(std::time::Duration::from_millis(timeout_ms))
                        .send()
                        .await
                    {
                        Ok(resp) if resp.status().is_success() => {
                            tracing::info!("Provider ollama: reachable at {url}");
                        }
                        Ok(resp) => {
                            tracing::warn!(
                                "Provider ollama: responded with status {} at {url}",
                                resp.status()
                            );
                        }
                        Err(e) => {
                            tracing::warn!("Provider ollama: not reachable at {url} — {e}");
                        }
                    }
                });
            }
            _ => {
                // Cloud providers (openai, anthropic, openrouter, etc.)
                if let Some(env_var) = &provider.api_key_env {
                    if env_var.is_empty() {
                        tracing::info!(
                            "Provider {provider_name}: {total} models configured, no API key env var specified"
                        );
                    } else if std::env::var(env_var).is_ok() {
                        tracing::info!(
                            "Provider {provider_name}: {total} models configured, API key set ({env_var})"
                        );
                    } else {
                        tracing::warn!(
                            "Provider {provider_name}: {total} models configured, API key NOT set ({env_var})"
                        );
                    }
                } else {
                    tracing::info!("Provider {provider_name}: {total} models configured");
                }
            }
        }
    }

    // ── Embedding catalog ──────────────────────────────────────────────
    for (provider_name, provider) in &yaml_config.embedding_catalog.providers {
        let total = provider.models.len();

        if let Some(env_var) = &provider.api_key_env {
            if !env_var.is_empty() {
                if std::env::var(env_var).is_ok() {
                    tracing::info!(
                        "Embedding provider {provider_name}: {total} models configured, API key set ({env_var})"
                    );
                } else {
                    tracing::warn!(
                        "Embedding provider {provider_name}: {total} models configured, API key NOT set ({env_var})"
                    );
                }
                continue;
            }
        }
        tracing::info!("Embedding provider {provider_name}: {total} models configured");
    }
}

// ---------------------------------------------------------------------------
// Background label repair
// ---------------------------------------------------------------------------

/// The retention cutoff for the auto-purge task: `deleted_at` is TEXT
/// (RFC3339, app-written); this keeps the exact `YYYY-MM-DD HH:MM:SS` shape
/// the pre-port `datetime('now', '-N days')` literal produced, so the text
/// comparison is unchanged.
fn purge_cutoff(days: u32) -> String {
    (chrono::Utc::now() - chrono::Duration::days(i64::from(days)))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// Hard-delete emails of one retention class (`IsTrash` or `IsSpam`) whose
/// `deleted_at` fell before `cutoff`. Extracted from the hourly task so the
/// filter polarity and cutoff comparison are pinned by
/// `purge_expired_deletes_only_the_expired_flagged_rows`.
async fn purge_expired(
    conn: &sea_orm::DatabaseConnection,
    flag: db::entities::emails::Column,
    cutoff: String,
) -> Result<u64, sea_orm::DbErr> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    use db::entities::emails;

    Ok(emails::Entity::delete_many()
        .filter(flag.eq(1))
        .filter(emails::Column::DeletedAt.lt(cutoff))
        .exec(conn)
        .await?
        .rows_affected)
}

/// Scan for emails whose `labels` column contains unresolved Gmail label IDs
/// (e.g. `Label_356207529...`) and replace them with human-readable names by
/// querying the provider API.
async fn repair_unresolved_labels(state: &AppState) -> anyhow::Result<()> {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

    use db::entities::emails;

    let conn = state.db.sea_orm();

    // Step 1: Find distinct unresolved label IDs across all emails.
    // The SQLite-only `rowid` handle becomes the portable `id` primary key;
    // `is_trash`/`is_spam` are NOT NULL DEFAULT 0 (migration 016), so the
    // pre-port `COALESCE(x, 0) = 0` is exactly `x = 0`. The LIKE filter
    // guarantees `labels` is non-NULL, so the non-optional decode is safe.
    let rows: Vec<(String, String, String)> = emails::Entity::find()
        .select_only()
        .column(emails::Column::Id)
        .column(emails::Column::Labels)
        .column(emails::Column::AccountId)
        .filter(emails::Column::Labels.like("%Label_%"))
        .filter(emails::Column::IsSpam.eq(0))
        .filter(emails::Column::IsTrash.eq(0))
        .into_tuple()
        .all(&conn)
        .await?;

    if rows.is_empty() {
        return Ok(());
    }

    tracing::info!(
        affected_emails = rows.len(),
        "Label repair: found emails with unresolved label IDs"
    );

    // Step 2: Build per-account label maps by fetching from the provider API.
    use std::collections::{HashMap, HashSet};

    // Collect unique account IDs that have unresolved labels.
    let account_ids: HashSet<&str> = rows.iter().map(|(_, _, aid)| aid.as_str()).collect();

    let mut label_maps: HashMap<String, HashMap<String, String>> = HashMap::new();

    for account_id in account_ids {
        let map = match build_label_map(state, account_id).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(account_id, "Label repair: failed to fetch label map: {e}");
                continue;
            }
        };
        label_maps.insert(account_id.to_string(), map);
    }

    // Step 3: Resolve and update each affected row.
    let mut resolved_count: u64 = 0;
    let unresolved_re = regex::Regex::new(r"^Label_\d+").expect("valid regex");

    for (email_id, labels_csv, account_id) in &rows {
        let Some(map) = label_maps.get(account_id) else {
            continue;
        };

        let mut changed = false;
        let new_labels: Vec<String> = labels_csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|label| {
                if unresolved_re.is_match(label) {
                    if let Some(name) = map.get(label) {
                        changed = true;
                        name.clone()
                    } else {
                        label.to_string()
                    }
                } else {
                    label.to_string()
                }
            })
            .collect();

        if changed {
            let joined = new_labels.join(", ");
            emails::Entity::update_many()
                .col_expr(emails::Column::Labels, Expr::value(joined))
                .filter(emails::Column::Id.eq(email_id.as_str()))
                .exec(&conn)
                .await?;
            resolved_count += 1;
        }
    }

    if resolved_count > 0 {
        tracing::info!(
            resolved_count,
            "Label repair: updated emails with resolved label names"
        );
    }

    Ok(())
}

/// Fetch the label ID -> name mapping from the provider API for a given account.
async fn build_label_map(
    state: &AppState,
    account_id: &str,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let (provider, token, _kind) =
        api::provider_helpers::resolve_provider_and_token(state, account_id)
            .await
            .map_err(|(_status, msg)| anyhow::anyhow!(msg))?;

    let pairs = provider.list_labels(&token).await?;
    Ok(pairs.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> std::vec::IntoIter<String> {
        let mut v = vec!["emailibrium".to_string()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.into_iter()
    }

    /// Polarity + cutoff pin for the retention auto-purge: it must delete ONLY
    /// rows carrying the flag it was asked about, and only those past the
    /// cutoff. An inverted flag would make the task "delete every NON-trash
    /// email" — the maximally destructive form of this query.
    #[tokio::test]
    async fn purge_expired_deletes_only_the_expired_flagged_rows() {
        use sea_orm::ConnectionTrait;

        let database = db::test_sqlite_database().await;
        let conn = database.sea_orm();
        db::apply_sqlite_migrations(
            &conn,
            &[
                include_str!("../migrations/sqlite/001_initial_schema.sql"),
                include_str!("../migrations/sqlite/016_soft_delete_trash_spam.sql"),
            ],
        )
        .await
        .expect("migrate");
        // (id, is_trash, is_spam, deleted_at)
        for (id, is_trash, is_spam, deleted_at) in [
            ("trash-old", 1, 0, "2020-01-01 00:00:00"),
            ("trash-recent", 1, 0, "2099-01-01 00:00:00"),
            ("spam-old", 0, 1, "2020-01-01 00:00:00"),
            ("normal-old", 0, 0, "2020-01-01 00:00:00"),
        ] {
            conn.execute_unprepared(&format!(
                "INSERT INTO emails (id, account_id, provider, subject, from_addr, to_addrs, \
                 received_at, is_trash, is_spam, deleted_at) VALUES ('{id}', 'a', 'gmail', 's', \
                 'a@x.com', 'b@x.com', '2019-12-01T00:00:00+00:00', {is_trash}, {is_spam}, \
                 '{deleted_at}')"
            ))
            .await
            .expect("seed");
        }

        let purged = purge_expired(
            &conn,
            db::entities::emails::Column::IsTrash,
            purge_cutoff(30),
        )
        .await
        .expect("purge");
        assert_eq!(purged, 1, "only the expired TRASH row is purged");

        let remaining: i64 = conn
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS cnt FROM emails".to_owned(),
            ))
            .await
            .expect("count")
            .expect("row")
            .try_get_by_index(0)
            .expect("cnt");
        assert_eq!(
            remaining, 3,
            "unexpired trash, expired spam, and expired NON-trash rows all survive a trash purge"
        );
    }

    #[test]
    fn http_is_the_default() {
        assert_eq!(mcp_mode_from(args(&[]), None), McpMode::Http);
    }

    #[test]
    fn env_selects_stdio() {
        assert_eq!(mcp_mode_from(args(&[]), Some("stdio")), McpMode::Stdio);
        assert_eq!(mcp_mode_from(args(&[]), Some("http")), McpMode::Http);
    }

    #[test]
    fn the_flag_outranks_the_environment() {
        // A spawn-based client passes argv; an inherited EMAILIBRIUM_MCP_MODE
        // from the parent shell must not override it.
        assert_eq!(
            mcp_mode_from(args(&["--mcp-stdio"]), Some("http")),
            McpMode::Stdio
        );
    }

    #[test]
    fn an_unrecognized_mode_falls_back_to_http_rather_than_failing() {
        assert_eq!(mcp_mode_from(args(&[]), Some("grpc")), McpMode::Http);
        assert_eq!(mcp_mode_from(args(&[]), Some("")), McpMode::Http);
    }
}
