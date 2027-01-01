mod live_check;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

use kwiry_core::{
    ApiErrorEnvelope, ApiSearchRequest, ApiSearchResponse, Config, ConnectionDescriptor,
    DaemonState, DaemonStatus, DataRoot, HealthResponse, HostProfile, IndexFreshness,
    IndexFreshnessBasis, IndexFreshnessState, IndexManager, LexicalMatchQuality, Manifest,
    ManifestFileOutcome, ModelStatus, Paths, Principal, ReconcileScope, Scope, SearchMode,
    SearchRuntime, VaultStatus, bootstrap_desktop, build_index, load_config_for_paths,
    probe_openclast_ingestion, write_connection_descriptor,
};

use crate::auth::{AuthState, require_auth};
use crate::capability::{CapabilityVerifier, ROOM_FORMAT};
use crate::logging::Redacted;
use crate::runtime::{ManagerHandle, spawn_manager};
use crate::watcher::{ConfigGate, spawn_watcher};

const INDEX_FRESHNESS_HEADER: &str = "x-kwiry-index-freshness";
const GENERATION_HEADER: &str = "x-kwiry-generation";
const LEXICAL_PROFILE_HEADER: &str = "x-kwiry-lexical-profile";
const LEXICAL_MATCH_QUALITY_HEADER: &str = "x-kwiry-lexical-match-quality";
const FIELD_SCOPE_HEADER: &str = "x-kwiry-field-scope";
const FIELD_EMPHASIS_HEADER: &str = "x-kwiry-field-emphasis";

#[derive(Clone)]
pub(crate) struct AppState {
    /// Present only on the dedicated listener. Reload failures close the gate.
    live_gate: Option<Arc<ConfigGate>>,
    profile: HostProfile,
    runtime: SearchRuntime,
    status: Arc<RwLock<DaemonStatus>>,
    /// The lifecycle holder's gate, when a holder is configured. Searches
    /// stop the moment the holder fail-stops (H.45). The full per-resource
    /// gate is not consulted yet (`HOLDINGS_SERVING_IMPLEMENTED` is false).
    holder_gate: Option<kwiry_holdings::gate::ServingGate>,
}

enum StartupIdentity {
    Desktop { token_path: std::path::PathBuf },
    OpenClast,
}

pub(crate) async fn serve(
    paths: Paths,
    bind_override: Option<String>,
    semantic: bool,
) -> Result<()> {
    let initial_config = load_config_for_paths(&paths)?;
    if initial_config.server.profile_required {
        // Even an unexpected dependency panic must not print private diagnostics.
        crate::private_panic_hook();
        return serve_configured(paths, bind_override, semantic, initial_config)
            .await
            .map_err(|_| anyhow!("the private search service could not start or continue"));
    }
    serve_configured(paths, bind_override, semantic, initial_config).await
}

async fn serve_configured(
    paths: Paths,
    bind_override: Option<String>,
    semantic: bool,
    initial_config: Config,
) -> Result<()> {
    let profile = initial_config.server.profile;
    if profile == HostProfile::OpenClast {
        probe_openclast_ingestion(&paths.data_dir, &initial_config.vaults)?;
    }
    let _logging = crate::logging::init(&paths.logs_dir(), initial_config.server.profile_required)?;
    tracing::info!(
        config = %paths.config.display(),
        data_dir = %paths.data_dir.display(),
        "starting kwiry daemon"
    );
    let (config, auth, identity) = match profile {
        HostProfile::Desktop => {
            let bootstrap = bootstrap_desktop(&paths)?;
            tracing::debug!(
                token = %Redacted::new(bootstrap.token()),
                "desktop authentication initialized"
            );
            let auth = AuthState::desktop(bootstrap.token().to_owned());
            (
                bootstrap.config,
                auth,
                StartupIdentity::Desktop {
                    token_path: bootstrap.token_path,
                },
            )
        }
        HostProfile::OpenClast => {
            if semantic {
                return Err(anyhow!(
                    "semantic and hybrid search are unavailable in the openclast profile"
                ));
            }
            let auth_config = initial_config.auth.openclast.as_ref().ok_or_else(|| {
                anyhow!("openclast profile requires auth.openclast configuration")
            })?;
            let verifier = CapabilityVerifier::load(auth_config, &paths.data_dir)
                .map_err(|message| anyhow!(message))?;
            (
                initial_config,
                AuthState::openclast(verifier),
                StartupIdentity::OpenClast,
            )
        }
    };
    let bind = bind_override.unwrap_or_else(|| config.server.bind.clone());
    let address: SocketAddr = bind
        .parse()
        .with_context(|| format!("invalid bind address: {bind}"))?;
    if profile == HostProfile::Desktop && !address.ip().is_loopback() {
        return Err(anyhow!(
            "kwiry desktop profile accepts loopback bind addresses only: {address}"
        ));
    }
    if config.server.profile_required
        && (!address.ip().is_loopback()
            || !matches!(ROOM_FORMAT, kwiry_core::OpenClastRoomFormat::Closed))
    {
        return Err(anyhow!(
            "profile-required service needs a closed room-v1 build and isolated loopback"
        ));
    }
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("failed to bind {address}"))?;

    // A configured holder must admit the as-found data root before index
    // preparation can remove staging or otherwise change that evidence.
    let (holder, discarded) = match config.holder.clone() {
        Some(settings) => {
            let (holder, discarded) = crate::holdings::driver::HolderService::spawn(
                settings,
                config.clone(),
                paths.data_dir.clone(),
            )
            .await?;
            (Some(holder), discarded)
        }
        None => (None, DataRoot::new(&paths.data_dir).prepare()?),
    };
    // A core-identity mismatch discards the whole generation here, and the
    // rebuild that follows is far larger than the per-format eviction reported
    // below — so it must not be the quieter of the two. The gate's message is
    // produced and then classified away inside `prepare`; this is where it is
    // handed back to the operator.
    if let Some(discarded) = discarded.filter(|_| !config.server.profile_required) {
        let generation = discarded.generation.as_deref().unwrap_or("<unreadable>");
        tracing::warn!(
            generation,
            reason = %discarded.reason,
            "the stored index cannot be reused by this build; rebuilding from scratch"
        );
        println!(
            "kwiry: the stored index cannot be reused by this build ({}); rebuilding every source from scratch",
            discarded.reason
        );
    }

    let fail_stop = holder.as_ref().map(|holder| holder.fail_stop());

    let runtime = SearchRuntime::new();
    if profile == HostProfile::OpenClast {
        runtime.set_openclast_registrations(&config);
    }
    let semantic_enabled = profile == HostProfile::Desktop && (semantic || config.semantic.enabled);
    if semantic_enabled && cfg!(not(feature = "semantic-onnx")) {
        return Err(anyhow!(
            "this build does not include semantic support; rebuild with --features semantic-onnx"
        ));
    }

    let status = Arc::new(RwLock::new(DaemonStatus::starting(env!(
        "CARGO_PKG_VERSION"
    ))));
    let live_gate = config
        .server
        .profile_required
        .then(|| Arc::new(ConfigGate::default()));
    let state = AppState {
        live_gate: live_gate.clone(),
        profile,
        runtime: runtime.clone(),
        status: status.clone(),
        holder_gate: holder
            .as_ref()
            .map(crate::holdings::driver::HolderService::gate),
    };
    let router = build_router(state, auth, profile);
    let local_address = listener.local_addr()?;

    // Owner ruling (KWIRY-Q-0022, 2026-07-25): the desktop profile serves
    // immediately — searches answered from the last complete generation are
    // labeled stale, and a daemon with no generation yet returns the typed
    // 503 index_building. OpenClast keeps boot-before-serve until its
    // layout-vs-config classification equality check exists.
    let mut serving = None;
    let mut pending_server = None;
    if profile == HostProfile::Desktop {
        serving = Some(spawn_server(listener, router));
    } else {
        pending_server = Some((listener, router));
    }

    let (manager, freshly_built_ignore_rules) = match boot_index(&config, &paths, &runtime).await {
        Ok(bootstrapped) => bootstrapped,
        Err(error) => {
            let Some(server) = serving else {
                // OpenClast is not serving yet; fail fast exactly as before.
                if let Some(holder) = holder {
                    holder.shutdown().await;
                }
                return Err(error);
            };
            // Desktop keeps the surface alive: health answers, search
            // returns the typed index_building state, and status says
            // degraded until an operator fixes registration and the
            // daemon is restarted.
            tracing::warn!(
                error = %error,
                "index bootstrap failed; serving without an index"
            );
            {
                let mut current = status.write().await;
                current.state = DaemonState::Degraded;
                current.dirty = true;
                current.rebuilding = false;
            }
            println!("kwiry listening on http://{local_address}; index unavailable: {error}");
            let server_result = server.await;
            server_result.context("HTTP server task failed")??;
            tracing::info!("kwiry daemon stopped");
            return Ok(());
        }
    };

    // Open-time eviction removed rows whose per-format identity moved. It is a
    // narrowing, not a silent one: the formats it touched are named here so the
    // reindex that follows is explicable rather than mysterious.
    {
        let evictions = manager.open_evictions();
        if !evictions.is_empty() && !config.server.profile_required {
            let formats = evictions
                .by_format
                .iter()
                .map(|(format, count)| format!("{}={count}", format.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            tracing::warn!(
                sources = evictions.total(),
                formats = %formats,
                "extraction identity changed; evicted those formats' rows and will reindex their sources"
            );
            println!(
                "kwiry: extraction identity changed for {formats}; {} source(s) evicted and will be reindexed",
                evictions.total()
            );
        }
    }

    // Seed observable counts from the manifest while the boot pass runs.
    // status.generation stays None until the boot pass finishes: a served
    // previous generation must read as stale, never current.
    let boot_manifest = manager.manifest().clone();
    {
        let mut seeded =
            status_from_manifest(&config, &boot_manifest, &VaultStatusNotes::default(), None);
        seeded.state = DaemonState::Starting;
        seeded.generation = None;
        seeded.dirty = true;
        seeded.rebuilding = freshly_built_ignore_rules.is_none();
        *status.write().await = seeded;
    }

    let (manager_handle, manager_task) = spawn_manager(manager, runtime.clone());
    // Preserve the ordinary startup ordering. The private gate remains closed
    // until boot finishes and its watched configuration is checked below.
    let start_watcher = || {
        spawn_watcher(
            paths.clone(),
            config.clone(),
            manager_handle.clone(),
            status.clone(),
            live_gate.clone(),
        )
    };
    // On the private listener, do not race a stale boot pass against a reload.
    // Its watcher arms, then checks the boot configuration before first admission.
    let mut watcher = if live_gate.is_none() {
        Some(start_watcher()?)
    } else {
        None
    };
    let mut watch_degraded = false;
    if let Some(mut handle) = watcher.take() {
        if let Some(server) = serving.as_mut() {
            tokio::select! {
                failed = handle.wait_armed() => watch_degraded = failed,
                result = server => {
                    handle.shutdown().await;
                    let shutdown_result = shutdown_manager(manager_handle, manager_task).await;
                    if let Some(holder) = holder {
                        holder.shutdown().await;
                    }
                    result.context("HTTP server task failed")??;
                    shutdown_result?;
                    tracing::info!("kwiry daemon stopped");
                    return Ok(());
                }
            }
        } else {
            watch_degraded = handle.wait_armed().await;
        }
        watcher = Some(handle);
    }
    if semantic_enabled {
        // Owner ruling (KWIRY-Q-0022): the embedding model loads in the
        // background; semantic and hybrid answer an honest mode_unavailable
        // until it is ready, then a backfill pass embeds the corpus.
        spawn_semantic_loader(
            paths.clone(),
            runtime.clone(),
            status.clone(),
            manager_handle.clone(),
        );
    }

    // Boot reconciliation catches offline changes against a pre-existing
    // generation. A generation built moments ago in this same process has
    // none, so it publishes directly as current once initial watches are armed.
    if let Some(ignore_rules_vaults) = freshly_built_ignore_rules
        && !watch_degraded
        && config.server.profile == HostProfile::Desktop
    {
        let next = status_with_model(
            status_from_manifest(
                &config,
                &boot_manifest,
                &VaultStatusNotes {
                    ignore_rules: &ignore_rules_vaults,
                    ..Default::default()
                },
                runtime.generation(),
            ),
            &status,
        )
        .await;
        *status.write().await = next;
    } else {
        match manager_handle
            .reconcile_scoped(config.clone(), ReconcileScope::Full)
            .await
        {
            Ok(report) => {
                let mut next = status_with_model(
                    status_from_manifest(
                        &config,
                        &report.manifest,
                        &VaultStatusNotes {
                            unavailable: &report.unavailable_vaults,
                            incomplete: &report.incomplete_vaults,
                            skipped_files: Some(&report.skipped_files),
                            unrecorded_warnings: Some(&report.unrecorded_warnings),
                            extra_format_counts: Some(&report.extra_format_counts),
                            ignore_rules: &report.ignore_rules_vaults,
                        },
                        report.generation,
                    ),
                    &status,
                )
                .await;
                if watch_degraded {
                    next.state = DaemonState::Degraded;
                    next.dirty = true;
                }
                *status.write().await = next;
            }
            // OpenClast must not serve an inherited generation unless the
            // boot pass checked its registrations and ingestion boundaries.
            Err(error) if profile == HostProfile::OpenClast => return Err(error.into()),
            // Desktop can serve its prior generation as degraded/stale.
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "boot reconciliation failed; serving the last complete generation as degraded"
                );
                let mut next = status_with_model(
                    status_from_manifest(
                        &config,
                        &boot_manifest,
                        &VaultStatusNotes::default(),
                        None,
                    ),
                    &status,
                )
                .await;
                next.state = DaemonState::Degraded;
                next.dirty = true;
                next.rebuilding = false;
                *status.write().await = next;
            }
        }
    }

    let watcher = match watcher {
        Some(watcher) => watcher,
        None => start_watcher()?,
    };
    if let Some((listener, router)) = pending_server {
        serving = Some(spawn_server(listener, router));
    }
    match identity {
        StartupIdentity::Desktop { token_path } => {
            let connection_path = paths.connection_path();
            let descriptor = ConnectionDescriptor::new(
                local_address,
                token_path.clone(),
                env!("CARGO_PKG_VERSION"),
            );
            write_connection_descriptor(&connection_path, &descriptor)?;
            tracing::info!(
                url = %descriptor.url,
                token_file = %token_path.display(),
                connection_file = %connection_path.display(),
                "kwiry daemon ready"
            );
            println!(
                "kwiry listening on http://{local_address}; bearer token file: {}",
                token_path.display()
            );
        }
        StartupIdentity::OpenClast => {
            tracing::info!(address = %local_address, "kwiry OpenClast sidecar ready");
            println!("kwiry OpenClast sidecar listening on http://{local_address}");
        }
    }

    let server = serving.expect("the HTTP server is started in every non-degraded path");
    let served = serve_until_fail_stop(server, fail_stop).await;
    watcher.shutdown().await;
    let shutdown_result = shutdown_manager(manager_handle, manager_task).await;
    if let Some(holder) = holder {
        holder.shutdown().await;
    }
    match served {
        Served::Stopped(server_result) => server_result.context("HTTP server task failed")??,
        Served::FailStopped => {
            return Err(anyhow!(crate::holdings::driver::FAIL_STOP_MESSAGE));
        }
    }
    shutdown_result?;
    tracing::info!("kwiry daemon stopped");
    Ok(())
}

type ServerTask = tokio::task::JoinHandle<std::result::Result<(), std::io::Error>>;

enum Served {
    Stopped(std::result::Result<std::result::Result<(), std::io::Error>, tokio::task::JoinError>),
    FailStopped,
}

/// Runs the server until it stops or the holder fail-stops. On a fail-stop
/// the server is aborted at once: no request is answered after it.
async fn serve_until_fail_stop(
    mut server: ServerTask,
    fail_stop: Option<Arc<crate::holdings::driver::FailStop>>,
) -> Served {
    let Some(fail_stop) = fail_stop else {
        return Served::Stopped(server.await);
    };
    tokio::select! {
        result = &mut server => Served::Stopped(result),
        () = fail_stop.wait() => {
            server.abort();
            let _ = server.await;
            Served::FailStopped
        }
    }
}

fn spawn_server(
    listener: TcpListener,
    router: Router,
) -> tokio::task::JoinHandle<std::result::Result<(), std::io::Error>> {
    let shutdown = ShutdownSignal::install();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.wait())
            .await
    })
}

/// Builds the first generation when none exists and opens the manager,
/// off the async executor because both are blocking filesystem work.
async fn boot_index(
    config: &Config,
    paths: &Paths,
    runtime: &SearchRuntime,
) -> Result<(IndexManager, Option<Vec<String>>)> {
    let config = config.clone();
    let data_dir = paths.data_dir.clone();
    let runtime = runtime.clone();
    tokio::task::spawn_blocking(move || -> Result<(IndexManager, Option<Vec<String>>)> {
        let data_root = DataRoot::new(&data_dir);
        let can_rebuild_identity = data_root.needs_room_identity_rebuild()?;
        let freshly_built_ignore_rules = if can_rebuild_identity || data_root.active()?.is_none() {
            let stats = build_index(&config, &data_dir)?;
            stats
                .warnings
                .is_empty()
                .then_some(stats.ignore_rules_vaults)
        } else {
            None
        };
        let manager = IndexManager::open(config, &data_dir, runtime)?;
        Ok((manager, freshly_built_ignore_rules))
    })
    .await
    .context("index bootstrap task failed")?
}

async fn status_with_model(
    mut next: DaemonStatus,
    status: &Arc<RwLock<DaemonStatus>>,
) -> DaemonStatus {
    // The model identity is owned by the semantic loader.
    next.model = status.read().await.model.clone();
    next
}

fn spawn_semantic_loader(
    paths: Paths,
    runtime: SearchRuntime,
    status: Arc<RwLock<DaemonStatus>>,
    manager: ManagerHandle,
) {
    tokio::spawn(run_semantic_loader(
        runtime,
        status,
        manager,
        move |runtime| install_semantic(&paths, runtime),
    ));
}

async fn run_semantic_loader<F>(
    runtime: SearchRuntime,
    status: Arc<RwLock<DaemonStatus>>,
    manager: ManagerHandle,
    load: F,
) where
    F: FnOnce(&SearchRuntime) -> Result<()> + Send + 'static,
{
    // Mark semantic catch-up active before installing the semantic runtime so
    // no semantic or hybrid query can observe an unbackfilled store as current.
    runtime.set_semantic_backfilling(true);
    let loaded = tokio::task::spawn_blocking({
        let runtime = runtime.clone();
        move || load(&runtime)
    })
    .await;
    match loaded {
        Ok(Ok(())) => {
            if let Some(profile) = runtime.semantic_profile() {
                status.write().await.model = Some(ModelStatus {
                    name: profile.model_id.clone(),
                    version: profile.fingerprint(),
                });
            }
            // Backfill embeddings for the already-committed lexical corpus
            // using the manager's current configuration; failures stay
            // warnings and never degrade lexical. DesktopIndexManager::reconcile
            // clears semantic_backfilling on any clean full pass (including a
            // later retry if this first pass fails).
            if let Err(error) = manager.reconcile_current(ReconcileScope::Full).await {
                tracing::warn!(
                    error = %error,
                    "semantic backfill reconciliation failed; lexical unaffected"
                );
            }
        }
        Ok(Err(error)) => {
            runtime.set_semantic_backfilling(false);
            tracing::warn!(
                error = %error,
                "semantic model load failed; semantic and hybrid stay explicitly unavailable"
            );
        }
        Err(error) => {
            runtime.set_semantic_backfilling(false);
            tracing::warn!(error = %error, "semantic loader task failed");
        }
    }
}

#[cfg(feature = "semantic-onnx")]
fn install_semantic(paths: &Paths, runtime: &SearchRuntime) -> Result<()> {
    use std::sync::Arc;

    let cache_dir = paths.data_dir.join("models");
    let store_path = paths.data_dir.join("semantic").join("semantic.db");
    println!(
        "loading embedding model (cache: {}; first run downloads ~130 MB)",
        cache_dir.display()
    );
    let embedder = kwiry_core::FastembedEmbedder::new(&cache_dir)
        .context("failed to load the embedding model")?;
    let semantic = kwiry_core::SemanticRuntime::open(&store_path, Box::new(embedder))
        .context("failed to open the semantic store")?;
    runtime.install_semantic(Arc::new(semantic));
    Ok(())
}

#[cfg(not(feature = "semantic-onnx"))]
fn install_semantic(_paths: &Paths, _runtime: &SearchRuntime) -> Result<()> {
    Err(anyhow!(
        "this build does not include semantic support; rebuild with --features semantic-onnx"
    ))
}

pub(crate) fn build_router(state: AppState, auth: AuthState, profile: HostProfile) -> Router {
    let required = state.live_gate.is_some();
    let handler = if required {
        post(live_check::search)
    } else {
        post(search)
    };
    let mut protected = Router::new().route("/v0/search", handler);
    if profile == HostProfile::Desktop {
        protected = protected.route("/v0/status", get(status));
    }
    protected = protected
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(middleware::from_fn_with_state(
            auth.with_runtime(state.runtime.clone())
                .with_required_profile(required),
            require_auth,
        ));
    if profile == HostProfile::OpenClast {
        protected = protected.route_layer(middleware::from_fn(room_format_headers));
    }
    let router = Router::new()
        .route("/v0/health", get(health))
        .merge(protected)
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(not_found)
        .with_state(state);
    if required {
        router.layer(middleware::from_fn(live_check::no_store))
    } else {
        router
    }
}

async fn health(State(state): State<AppState>) -> Response {
    if state.profile == HostProfile::OpenClast {
        return (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            ROOM_FORMAT.health_body(),
        )
            .into_response();
    }
    Json(HealthResponse::default()).into_response()
}

async fn room_format_headers(request: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert("kwiry-id-scheme", HeaderValue::from_static("room-v1"));
    headers.insert(
        "kwiry-multi-room",
        HeaderValue::from_static(ROOM_FORMAT.multi_room_header()),
    );
    response
}

async fn not_found() -> HttpError {
    HttpError::new(StatusCode::NOT_FOUND, "not_found", "endpoint not found")
}

async fn method_not_allowed() -> HttpError {
    HttpError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "method not allowed",
    )
}

async fn status(State(state): State<AppState>) -> Json<DaemonStatus> {
    Json(state.status.read().await.clone())
}

fn check_holder_gate(state: &AppState) -> std::result::Result<(), HttpError> {
    if state
        .holder_gate
        .as_ref()
        .is_some_and(crate::holdings::driver::gate_revoked)
    {
        return Err(map_core_error(
            kwiry_core::Error::ResourceUnavailable,
            state.profile,
        ));
    }
    Ok(())
}

async fn search(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    payload: std::result::Result<Json<ApiSearchRequest>, JsonRejection>,
) -> std::result::Result<Response, HttpError> {
    check_holder_gate(&state)?;
    if principal.profile != state.profile || !principal.has_scope(Scope::Search) {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "the authenticated principal cannot search this profile",
        ));
    }
    let Json(request) = payload.map_err(|error| {
        let message = match state.profile {
            HostProfile::Desktop => error.body_text(),
            // The extractor's diagnostic can quote caller input.
            HostProfile::OpenClast => {
                "the request body could not be read as a search request".to_owned()
            }
        };
        HttpError::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    })?;
    let prepared_query = request
        .prepare_query()
        .map_err(|error| map_request_error(error, state.profile))?;
    let semantic_available =
        state.profile == HostProfile::Desktop && state.runtime.semantic_ready();
    request
        .validate(semantic_available)
        .map_err(|error| map_request_error(error, state.profile))?;
    if request.limit > principal.max_limit {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "limit_exceeded",
            "the requested limit exceeds the capability constraint",
        ));
    }

    let runtime = state.runtime.clone();
    let mode = request.mode;
    let limit = request.limit;
    let filters = request.filters.clone();
    let policy = prepared_query.policy.clone();
    let lexical_query = prepared_query.lexical_query;
    let semantic_query = prepared_query.semantic_query;
    let profile = state.profile;
    let resources = principal.resources.clone();
    // Semantic legs run ONNX inference; keep them off the async executor.
    let result = tokio::task::spawn_blocking(move || match profile {
        HostProfile::Desktop => match mode {
            SearchMode::Lexical => {
                runtime.search_filtered_with_generation(&lexical_query, limit, &filters)
            }
            SearchMode::Semantic => {
                runtime.search_semantic_with_generation(&semantic_query, limit, &filters)
            }
            SearchMode::Hybrid => runtime.search_hybrid_prepared_with_generation(
                &lexical_query,
                &semantic_query,
                limit,
                &filters,
            ),
        },
        HostProfile::OpenClast => {
            runtime.search_authorized_with_generation(&lexical_query, limit, &filters, &resources)
        }
    })
    .await
    .map_err(|_| {
        HttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the search task failed",
        )
    })?
    .map_err(|error| map_core_error(error, state.profile))?;
    if state.profile == HostProfile::OpenClast {
        tracing::info!(
            jti = principal.jti.as_deref().unwrap_or("missing"),
            resources = principal.resources.len(),
            results = result.hits.len(),
            "OpenClast search enforced"
        );
    }

    let freshness = match state.profile {
        HostProfile::Desktop => {
            let status = state.status.read().await;
            response_freshness(
                &status,
                &result.generation,
                state.runtime.freshness_basis(),
                mode,
                state.runtime.semantic_backfilling(),
            )
        }
        HostProfile::OpenClast => state
            .runtime
            .authorized_freshness(&request.filters, &principal.resources, &result.generation)
            .map_err(|error| map_core_error(error, state.profile))?,
    };
    // A search that was admitted before a fail-stop cannot release its hits.
    check_holder_gate(&state)?;
    let mut response = Json(ApiSearchResponse {
        hits: result.hits,
        next_cursor: None,
        extraction_policy_fingerprint: kwiry_core::extraction_policy_fingerprint().to_owned(),
    })
    .into_response();
    response.headers_mut().insert(
        INDEX_FRESHNESS_HEADER,
        HeaderValue::from_static(freshness.header_value()),
    );
    response.headers_mut().insert(
        GENERATION_HEADER,
        HeaderValue::from_str(&result.generation).map_err(|_| {
            HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "the search generation could not be represented safely",
            )
        })?,
    );
    let lexical_profile = if mode == SearchMode::Semantic {
        "none"
    } else {
        policy.profile_id.as_str()
    };
    response.headers_mut().insert(
        LEXICAL_PROFILE_HEADER,
        policy_header_value(lexical_profile)?,
    );
    let lexical_match_quality = lexical_match_quality_header(mode, result.lexical_match_quality)?;
    response.headers_mut().insert(
        LEXICAL_MATCH_QUALITY_HEADER,
        policy_header_value(lexical_match_quality)?,
    );
    response.headers_mut().insert(
        FIELD_SCOPE_HEADER,
        policy_header_value(policy.scope.map_or("none", |field| field.as_str()))?,
    );
    response.headers_mut().insert(
        FIELD_EMPHASIS_HEADER,
        policy_header_value(policy.emphasis.map_or("none", |field| field.as_str()))?,
    );
    Ok(response)
}

fn lexical_match_quality_header(
    mode: SearchMode,
    quality: Option<LexicalMatchQuality>,
) -> std::result::Result<&'static str, HttpError> {
    match (mode, quality) {
        (SearchMode::Lexical, Some(LexicalMatchQuality::StandardOnly)) => Ok("standard_only"),
        (SearchMode::Lexical, Some(LexicalMatchQuality::Mixed)) => Ok("mixed"),
        (SearchMode::Lexical, Some(LexicalMatchQuality::PartialOnly)) => Ok("partial_only"),
        (SearchMode::Lexical, Some(LexicalMatchQuality::None)) => Ok("none"),
        (SearchMode::Lexical, None) => Err(HttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the lexical match quality was unavailable",
        )),
        (SearchMode::Semantic | SearchMode::Hybrid, _) => Ok("not_applicable"),
    }
}

fn policy_header_value(value: &str) -> std::result::Result<HeaderValue, HttpError> {
    HeaderValue::from_str(value).map_err(|_| {
        HttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the effective query policy could not be represented safely",
        )
    })
}

fn response_freshness(
    status: &DaemonStatus,
    generation: &str,
    basis: IndexFreshnessBasis,
    mode: SearchMode,
    semantic_backfilling: bool,
) -> IndexFreshness {
    let state = if status.generation.as_deref() != Some(generation) {
        IndexFreshnessState::Stale
    } else if status.rebuilding {
        IndexFreshnessState::Reconciling
    } else if status.dirty {
        IndexFreshnessState::Stale
    } else if semantic_backfilling && matches!(mode, SearchMode::Semantic | SearchMode::Hybrid) {
        IndexFreshnessState::Reconciling
    } else {
        IndexFreshnessState::Current
    };
    IndexFreshness::new(state, basis)
}

fn map_request_error(error: kwiry_core::ApiRequestError, profile: HostProfile) -> HttpError {
    let status = match error.code {
        "mode_unavailable" | "cursor_unavailable" => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::BAD_REQUEST,
    };
    let message = match (profile, error.code) {
        // The shared hybrid default still applies; the governed profile requires explicit lexical mode.
        (HostProfile::OpenClast, "mode_unavailable") => {
            "mode is required and must be \"lexical\" in the openclast profile".to_owned()
        }
        (HostProfile::OpenClast, "invalid_filter") if error.contains_caller_text() => {
            "the frontmatter filter key is not supported".to_owned()
        }
        _ => error.message,
    };
    HttpError::new(status, error.code, message)
}

fn map_core_error(error: kwiry_core::Error, profile: HostProfile) -> HttpError {
    match error {
        // Core diagnostics may contain query text, field names, or filter values.
        kwiry_core::Error::Query(message) => {
            let message = match profile {
                HostProfile::Desktop => message,
                HostProfile::OpenClast => "the query could not be parsed or applied".to_owned(),
            };
            HttpError::new(StatusCode::BAD_REQUEST, "invalid_query", message)
        }
        kwiry_core::Error::IndexBuilding => HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "index_building",
            "the index is still building",
        ),
        kwiry_core::Error::SemanticUnavailable(message) => {
            HttpError::new(StatusCode::NOT_IMPLEMENTED, "mode_unavailable", message)
        }
        kwiry_core::Error::UnavailableResourceIndexes(indexes) => {
            let mut error = map_core_error(kwiry_core::Error::ResourceUnavailable, profile);
            error.body.error.resource_indexes = Some(indexes);
            error
        }
        kwiry_core::Error::ResourceUnavailable => HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "resource_unavailable",
            "an authorized resource is not available for search",
        ),
        _ => HttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the search request could not be completed",
        ),
    }
}

#[derive(Default)]
pub(crate) struct VaultStatusNotes<'a> {
    pub unavailable: &'a [String],
    pub incomplete: &'a [String],
    pub skipped_files: Option<&'a BTreeMap<String, usize>>,
    pub unrecorded_warnings: Option<&'a BTreeMap<String, usize>>,
    pub extra_format_counts: Option<&'a kwiry_core::SourceFormatCounts>,
    pub ignore_rules: &'a [String],
}

pub(crate) fn status_from_manifest(
    config: &Config,
    manifest: &Manifest,
    notes: &VaultStatusNotes<'_>,
    generation: Option<String>,
) -> DaemonStatus {
    let unavailable: std::collections::HashSet<_> = notes.unavailable.iter().collect();
    let incomplete: std::collections::HashSet<_> = notes.incomplete.iter().collect();
    let ignore_rules: std::collections::HashSet<_> = notes.ignore_rules.iter().collect();
    let mut by_vault: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for file in manifest.files.values() {
        by_vault.entry(&file.vault_id).or_default().push(file);
    }
    let vaults = config
        .vaults
        .iter()
        .map(|vault| {
            let files = by_vault.get(vault.id.as_str()).cloned().unwrap_or_default();
            let is_unavailable = unavailable.contains(&vault.id);
            let is_incomplete = incomplete.contains(&vault.id);
            VaultStatus {
                vault_id: vault.id.clone(),
                room: vault.room.clone(),
                documents: files
                    .iter()
                    .filter(|file| file.outcome == ManifestFileOutcome::Indexed)
                    .count(),
                chunks: files.iter().map(|file| file.chunk_count).sum(),
                last_sync: manifest.last_sync.clone(),
                dirty: is_unavailable || is_incomplete,
                warning_count: files.iter().filter(|file| file.warning.is_some()).count()
                    + notes
                        .unrecorded_warnings
                        .or(notes.skipped_files)
                        .and_then(|map| map.get(&vault.id))
                        .copied()
                        .unwrap_or(0),
                last_error: if is_unavailable {
                    Some("vault root is unavailable".to_owned())
                } else if is_incomplete {
                    Some("vault could not be read completely".to_owned())
                } else {
                    None
                },
                ignore_rules: ignore_rules.contains(&vault.id),
            }
        })
        .collect();
    let degraded = !notes.unavailable.is_empty() || !notes.incomplete.is_empty();
    DaemonStatus {
        state: if degraded {
            DaemonState::Degraded
        } else {
            DaemonState::Ready
        },
        version: env!("CARGO_PKG_VERSION").to_owned(),
        generation,
        chunking_version: kwiry_core::CHUNKING_VERSION,
        extraction_policy_fingerprint: kwiry_core::extraction_policy_fingerprint().to_owned(),
        extraction_policy: kwiry_core::active_extraction_policy(),
        format_identities: kwiry_core::owned_format_identities(),
        documents: manifest.document_count(),
        chunks: manifest.chunk_count(),
        source_format_counts: {
            let mut counts = manifest.source_format_counts();
            if let Some(extra) = notes.extra_format_counts {
                debug_assert_eq!(extra.indexed_documents(), 0);
                counts.merge(extra);
            }
            counts
        },
        last_sync: manifest.last_sync.clone(),
        dirty: degraded,
        rebuilding: false,
        model: None,
        vaults,
    }
}

async fn shutdown_manager(manager: ManagerHandle, task: tokio::task::JoinHandle<()>) -> Result<()> {
    manager.shutdown().await?;
    task.await.context("index manager task failed")?;
    Ok(())
}

/// Process shutdown signal handlers installed synchronously before the server
/// task is spawned or readiness is printed to stdout.
///
/// Installing `SIGTERM` lazily inside the spawned `axum::serve` future leaves
/// a window after the readiness line is printed where an immediate `SIGTERM`
/// still hits the OS default disposition (`SIG_DFL`) and kills the daemon before
/// `axum::serve` polls its shutdown future.
pub(crate) struct ShutdownSignal {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl ShutdownSignal {
    pub(crate) fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                interrupt: signal(SignalKind::interrupt())
                    .expect("failed to install SIGINT handler"),
                terminate: signal(SignalKind::terminate())
                    .expect("failed to install SIGTERM handler"),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    #[cfg(unix)]
    pub(crate) async fn wait(mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
        }
    }

    #[cfg(not(unix))]
    async fn wait(self) {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    }
}

struct HttpError {
    status: StatusCode,
    body: ApiErrorEnvelope,
}

impl HttpError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            body: ApiErrorEnvelope::new(code, message),
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axum::body::Body;
    use axum::http::Request;
    use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
    use http_body_util::BodyExt;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use kwiry_core::{OpenClastAuthConfig, ResourceKey, VaultRegistration};
    use serde_json::json;
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;

    const ED25519_PRIVATE_DER: &[u8] = &[
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20, 0x6a, 0xc3, 0xfd, 0xee, 0xee, 0x29, 0x8a, 0x92, 0x63, 0x8b, 0x70, 0x0c, 0x4b, 0x11,
        0x7c, 0xc3, 0x2e, 0x2d, 0x2a, 0xce, 0x0d, 0xfd, 0x78, 0x76, 0x94, 0xe2, 0x4c, 0xae, 0x8a,
        0xd5, 0x82, 0x34,
    ];
    const ED25519_JWKS: &str = r#"{"keys":[{
      "kty":"OKP","crv":"Ed25519","x":"2-Jj2UvNCvQiUPNYRgSi0cJSPiJI6Rs6D0UTeEpQVj8",
      "use":"sig","key_ops":["verify"],"alg":"EdDSA","kid":"ed01"
    }]}"#;

    fn openclast_auth_config(directory: &Path) -> OpenClastAuthConfig {
        let jwks_file = directory.join("search.jwks.json");
        fs::write(&jwks_file, ED25519_JWKS).unwrap();
        OpenClastAuthConfig {
            tenant_id: "tenant_AAAAAAAAAAAAAAAAAAAA".into(),
            issuer: "issuer".into(),
            audience: "kwiry-search".into(),
            jwks_file,
            max_token_ttl_seconds: 60,
            workload_subject_allowlist: Vec::new(),
            legacy_identity_accept_until: None,
        }
    }

    fn search_capability(resource: &ResourceKey, max_limit: usize) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = json!({
            "iss": "issuer",
            "aud": "kwiry-search",
            "sub": "user-a",
            "actor": "openclast-orchestrator",
            "jti": "decision-a",
            "iat": now,
            "nbf": now.saturating_sub(1),
            "exp": now + 60,
            "tenant": "tenant_AAAAAAAAAAAAAAAAAAAA",
            "actions": ["search:lexical"],
            "resources": [resource],
            "constraints": { "max_limit": max_limit }
        });
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("ed01".into());
        header.typ = None;
        encode(
            &header,
            &claims,
            &EncodingKey::from_ed_der(ED25519_PRIVATE_DER),
        )
        .unwrap()
    }

    fn assert_open_room_headers(response: &Response) {
        let headers = response.headers();
        assert_eq!(
            headers
                .get_all("kwiry-id-scheme")
                .iter()
                .collect::<Vec<_>>(),
            ["room-v1"]
        );
        assert_eq!(
            headers
                .get_all("kwiry-multi-room")
                .iter()
                .collect::<Vec<_>>(),
            ["open"]
        );
    }

    #[cfg(target_os = "linux")]
    async fn assert_open_health(app: &Router) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            r#"{"status":"ok","id_scheme":"room-v1","multi_room":"open"}"#
        );
    }

    fn test_state() -> AppState {
        AppState {
            live_gate: None,
            profile: HostProfile::Desktop,
            runtime: SearchRuntime::new(),
            status: Arc::new(RwLock::new(DaemonStatus::starting("0.1.0"))),
            holder_gate: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn governed_search_live_check_safety_tick_rearms_missing_config_watch() {
        exercise_config_safety_ticks(true).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn governed_search_live_check_safety_tick_keeps_unchanged_gate_open() {
        exercise_config_safety_ticks(false).await;
    }

    #[cfg(target_os = "linux")]
    async fn exercise_config_safety_ticks(start_without_parent: bool) {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        let directory = tempdir().unwrap();
        let control = directory.path().join("control");
        let paths = Paths::resolve(
            Some(control.join("config.toml")),
            Some(directory.path().join("data")),
        )
        .unwrap();
        let room = directory.path().join("room");
        fs::create_dir(&room).unwrap();
        fs::write(room.join("note.md"), "marigold").unwrap();
        let mut config = Config::default();
        config.server.profile = HostProfile::OpenClast;
        config.server.profile_required = true;
        let mut auth = openclast_auth_config(directory.path());
        auth.legacy_identity_accept_until = Some(0);
        auth.workload_subject_allowlist = vec!["workload:synthetic-search".into()];
        config.auth.openclast = Some(auth);
        config.vaults.push(VaultRegistration {
            id: "A".repeat(22),
            path: room,
            room: Some("B".repeat(22)),
            snapshot_id: Some("a".repeat(64).parse().unwrap()),
        });
        kwiry_core::save_config(&paths.config, &config).unwrap();
        let mut config = load_config_for_paths(&paths).unwrap();
        let resource = config.resource_key(&config.vaults[0]).unwrap();
        let gate = Arc::new(ConfigGate::default());
        let mut state = test_state();
        state.profile = HostProfile::OpenClast;
        state.live_gate = Some(gate.clone());
        state.runtime.set_openclast_registrations(&config);
        let (mut index, _) = boot_index(&config, &paths, &state.runtime).await.unwrap();
        index.reconcile(config.clone()).unwrap();
        let (manager, actor) = spawn_manager(index, state.runtime.clone());
        let search = || {
            live_check::search(
                State(state.clone()),
                Extension(Principal {
                    profile: HostProfile::OpenClast,
                    resources: vec![resource.clone()],
                    max_limit: 1,
                    ..Principal::desktop()
                }),
                Request::post("/v0/search")
                    .header("kwiry-profile", "live-check-v1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"q":"marigold","mode":"lexical","limit":1}"#))
                    .unwrap(),
            )
        };
        let wait_for_open = || async {
            timeout(Duration::from_secs(5), async {
                while !gate.open() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        };
        let moved = directory.path().join("control-offline");
        if start_without_parent {
            fs::rename(&control, &moved).unwrap();
        }
        let (watcher, ticks) = crate::watcher::spawn_watcher_with_test_ticks(
            paths.clone(),
            config.clone(),
            manager.clone(),
            state.status.clone(),
            gate.clone(),
        );
        if start_without_parent {
            assert!(!gate.open());
            let refused = search().await;
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
            let error: ApiErrorEnvelope =
                serde_json::from_slice(&refused.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(error.error.code, "resource_unavailable");
            assert_eq!(error.error.resource_indexes, None);
            fs::rename(&moved, &control).unwrap();
            ticks.send(()).await.unwrap();
            wait_for_open().await;
            assert_eq!(search().await.status(), StatusCode::OK);
        } else {
            assert!(gate.open());
            for _ in 0..2 {
                // Wait for each full room reconcile; no native events are delivered.
                state.status.write().await.generation = None;
                ticks.send(()).await.unwrap();
                timeout(Duration::from_secs(5), async {
                    while state.status.read().await.generation.is_none() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(gate.invalidations(), 0);
                assert_eq!(search().await.status(), StatusCode::OK);
            }
            let new_label = "b".repeat(64);
            config.vaults[0].snapshot_id = Some(new_label.parse().unwrap());
            kwiry_core::save_config(&paths.config, &config).unwrap();
            assert_eq!(gate.invalidations(), 0, "no config event was delivered");
            ticks.send(()).await.unwrap();
            timeout(Duration::from_secs(5), async {
                while gate.invalidations() == 0 {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            wait_for_open().await;
            let response = search().await;
            assert_eq!(response.status(), StatusCode::OK);
            let answer: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(answer["resource_snapshots"][0]["snapshot_id"], new_label);
        }
        watcher.shutdown().await;
        manager.shutdown().await.unwrap();
        actor.await.unwrap();
    }

    /// A full pass reads every note under a live native watcher. Its own opens
    /// must not overflow the watcher queue, close the gate, or start another
    /// full pass; a real edit must still be picked up.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn governed_search_live_check_large_room_stays_open_across_safety_ticks() {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        const NOTES: usize = 2_000;
        let directory = tempdir().unwrap();
        let paths = Paths::resolve(
            Some(directory.path().join("control").join("config.toml")),
            Some(directory.path().join("data")),
        )
        .unwrap();
        let room = directory.path().join("room");
        for folder in 0..20 {
            fs::create_dir_all(room.join(format!("f{folder:02}"))).unwrap();
        }
        for note in 0..NOTES {
            let path = room.join(format!("f{:02}/note-{note:04}.md", note % 20));
            fs::write(path, format!("marigold filler{note}\n")).unwrap();
        }
        let mut config = Config::default();
        config.server.profile = HostProfile::OpenClast;
        config.server.profile_required = true;
        let mut auth = openclast_auth_config(directory.path());
        auth.legacy_identity_accept_until = Some(0);
        auth.workload_subject_allowlist = vec!["workload:synthetic-search".into()];
        config.auth.openclast = Some(auth);
        config.vaults.push(VaultRegistration {
            id: "A".repeat(22),
            path: room.clone(),
            room: Some("B".repeat(22)),
            snapshot_id: Some("a".repeat(64).parse().unwrap()),
        });
        kwiry_core::save_config(&paths.config, &config).unwrap();
        let config = load_config_for_paths(&paths).unwrap();
        let resource = config.resource_key(&config.vaults[0]).unwrap();
        let gate = Arc::new(ConfigGate::default());
        let mut state = test_state();
        state.profile = HostProfile::OpenClast;
        state.live_gate = Some(gate.clone());
        state.runtime.set_openclast_registrations(&config);
        let (mut index, _) = boot_index(&config, &paths, &state.runtime).await.unwrap();
        index.reconcile(config.clone()).unwrap();
        let (manager, actor) = spawn_manager(index, state.runtime.clone());
        let search = |query: &'static str| {
            live_check::search(
                State(state.clone()),
                Extension(Principal {
                    profile: HostProfile::OpenClast,
                    resources: vec![resource.clone()],
                    max_limit: 1,
                    ..Principal::desktop()
                }),
                Request::post("/v0/search")
                    .header("kwiry-profile", "live-check-v1")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"q":"{query}","mode":"lexical","limit":1}}"#
                    )))
                    .unwrap(),
            )
        };
        // (hit count, freshness header) of a 200 answer.
        let answer = |response: Response| async move {
            assert_eq!(response.status(), StatusCode::OK);
            let freshness = response.headers()[INDEX_FRESHNESS_HEADER]
                .to_str()
                .unwrap()
                .to_owned();
            let answer: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            (answer["hits"].as_array().unwrap().len(), freshness)
        };
        let current = || (1, "current; basis=strict_hash".to_owned());
        let pass_finished = || async {
            timeout(Duration::from_secs(20), async {
                while state.status.read().await.generation.is_none() {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("pass finished");
        };
        // After a pass, nothing may follow it: no overflow, no invalidation,
        // no back-to-back full pass on an unchanged room.
        let settled = || async {
            state.status.write().await.generation = None;
            sleep(Duration::from_millis(1_500)).await;
            assert_eq!(gate.invalidations(), 0, "the gate was closed");
            assert!(gate.open());
            assert!(
                state.status.read().await.generation.is_none(),
                "another pass ran on an unchanged room"
            );
        };

        let (watcher, ticks) = crate::watcher::spawn_native_watcher_with_test_ticks(
            paths.clone(),
            config.clone(),
            manager.clone(),
            state.status.clone(),
            gate.clone(),
        );
        assert!(gate.open());
        assert_eq!(answer(search("marigold").await).await, current());
        for _ in 0..3 {
            state.status.write().await.generation = None;
            ticks.send(()).await.unwrap();
            pass_finished().await;
            settled().await;
            assert_eq!(answer(search("marigold").await).await, current());
        }

        // A real modification during steady state still makes the room
        // non-current at once (before the debounced pass) and is picked up.
        assert_eq!(answer(search("zinnia").await).await.0, 0);
        fs::write(room.join("f07/note-0007.md"), "marigold zinnia\n").unwrap();
        timeout(Duration::from_secs(2), async {
            while answer(search("marigold").await).await == current() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the edit made the room non-current");
        timeout(Duration::from_secs(10), async {
            loop {
                let response = search("zinnia").await;
                if response.status() == StatusCode::OK && answer(response).await == current() {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("edit became searchable");
        settled().await;

        watcher.shutdown().await;
        manager.shutdown().await.unwrap();
        actor.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn governed_search_live_check_holder_revocation_discards_staged_success() {
        use kwiry_holdings::testkit::Rig;
        let directory = tempdir().unwrap();
        let root = directory.path().join("room");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("note.md"), "marigold").unwrap();
        let data = directory.path().join("data");
        let mut config = Config::default();
        config.server.profile = HostProfile::OpenClast;
        config.auth.openclast = Some(openclast_auth_config(directory.path()));
        config.vaults.push(VaultRegistration {
            id: "garden".into(),
            room: Some("orchard".into()),
            snapshot_id: Some("a".repeat(64).parse().unwrap()),
            path: root,
        });
        let resource = config.resource_key(&config.vaults[0]).unwrap();
        build_index(&config, &data).unwrap();
        let mut state = test_state();
        state.profile = HostProfile::OpenClast;
        state.live_gate = Some(Arc::new(ConfigGate::default()));
        state.live_gate.as_ref().unwrap().validated(0);
        let mut manager = IndexManager::open(config.clone(), &data, state.runtime.clone()).unwrap();
        manager.reconcile(config).unwrap();
        let mut rig = Rig::new(&directory.path().join("holder"));
        state.holder_gate = Some(rig.gate());
        let result = state
            .runtime
            .search_labeled_resource("marigold", 10, &resource)
            .unwrap();
        assert_eq!(result.hits.len(), 1);
        let emit = || {
            live_check::finish(
                &state,
                &resource,
                &result.generation,
                Json(&result.hits).into_response(),
            )
        };
        assert!(emit().is_ok());
        drop(rig.take_holder());
        let refusal = emit().unwrap_err();
        assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal.body.error.resource_indexes, None);
        manager.shutdown().unwrap();
    }

    #[tokio::test]
    async fn a_holder_fail_stop_aborts_the_server_and_reports_it() {
        let fail_stop = Arc::new(crate::holdings::driver::FailStop::default());
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let server: ServerTask = tokio::spawn(async move {
            let _guard = dropped_tx;
            std::future::pending::<()>().await;
            Ok(())
        });
        let tripper = fail_stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            tripper.trip();
        });
        let served = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            serve_until_fail_stop(server, Some(fail_stop)),
        )
        .await
        .unwrap();
        assert!(matches!(served, Served::FailStopped));
        // The server task was aborted, not left running.
        assert!(dropped_rx.await.is_err());
    }

    #[tokio::test]
    async fn without_a_holder_the_server_result_passes_through() {
        let server: ServerTask = tokio::spawn(async { Ok(()) });
        assert!(matches!(
            serve_until_fail_stop(server, None).await,
            Served::Stopped(Ok(Ok(())))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_revoked_holder_gate_refuses_every_search() {
        use kwiry_holdings::testkit::Rig;
        let directory = tempfile::tempdir().unwrap();
        let mut rig = Rig::with_profile(
            &directory.path().join("holder"),
            crate::holdings::openclast_profile(),
            "openclast-lifecycle/v1",
        );
        let gate = rig.gate();
        drop(rig.take_holder());
        assert!(crate::holdings::driver::gate_revoked(&gate));
        let mut state = test_state();
        state.holder_gate = Some(gate);
        let app = build_router(
            state,
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        let response = app
            .oneshot(
                axum::http::Request::post("/v0/search")
                    .header("authorization", "Bearer secret")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"q":"x","mode":"lexical","limit":5}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_search_admitted_before_holder_revocation_releases_no_results() {
        use kwiry_holdings::testkit::Rig;
        use std::future::Future;
        use std::task::{Context, Waker};

        let directory = tempdir().unwrap();
        let vault = directory.path().join("vault");
        let data = directory.path().join("data");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join("note.md"), "# Search\nrevocationprobe").unwrap();
        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "fixture".into(),
                path: vault,
                room: None,
            }],
            ..Config::default()
        };
        build_index(&config, &data).unwrap();
        let mut state = test_state();
        let manager = IndexManager::open(config, &data, state.runtime.clone()).unwrap();
        let mut rig = Rig::new(&directory.path().join("holder"));
        state.holder_gate = Some(rig.gate());
        let status = state.status.clone();
        let request =
            serde_json::from_str(r#"{"q":"revocationprobe","mode":"lexical","limit":5}"#).unwrap();

        // Hold the freshness read so one poll takes the request through
        // admission but cannot let it finish, regardless of search timing.
        let hold = status.write().await;
        let mut pending = std::pin::pin!(search(
            State(state),
            Extension(Principal::desktop()),
            Ok(Json(request)),
        ));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(rig.take_holder());
        drop(hold);

        let response = pending
            .await
            .expect_err("revoked search returned hits")
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            r#"{"error":{"code":"resource_unavailable","message":"an authorized resource is not available for search"}}"#
        );
        manager.shutdown().unwrap();
    }

    #[test]
    fn unavailable_authorized_resource_is_an_explicit_nonrevealing_503() {
        let error = map_core_error(
            kwiry_core::Error::ResourceUnavailable,
            HostProfile::OpenClast,
        );
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.body.error.code, "resource_unavailable");
        assert!(!error.body.error.message.contains("room"));
    }

    #[tokio::test]
    async fn unavailable_resource_indexes_are_exact_and_nonrevealing() {
        let response = map_core_error(
            kwiry_core::Error::UnavailableResourceIndexes(vec![0, 2]),
            HostProfile::OpenClast,
        )
        .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            r#"{"error":{"code":"resource_unavailable","message":"an authorized resource is not available for search","resource_indexes":[0,2]}}"#
        );
    }

    #[test]
    fn lexical_match_quality_header_is_closed_and_mode_aware() {
        fn value(mode: SearchMode, quality: Option<LexicalMatchQuality>) -> &'static str {
            let Ok(value) = lexical_match_quality_header(mode, quality) else {
                panic!("valid match quality must map to a header value");
            };
            value
        }

        for (quality, expected) in [
            (LexicalMatchQuality::StandardOnly, "standard_only"),
            (LexicalMatchQuality::Mixed, "mixed"),
            (LexicalMatchQuality::PartialOnly, "partial_only"),
            (LexicalMatchQuality::None, "none"),
        ] {
            assert_eq!(value(SearchMode::Lexical, Some(quality)), expected);
        }
        assert_eq!(value(SearchMode::Semantic, None), "not_applicable");
        assert_eq!(
            value(SearchMode::Hybrid, Some(LexicalMatchQuality::PartialOnly)),
            "not_applicable"
        );
        let Err(error) = lexical_match_quality_header(SearchMode::Lexical, None) else {
            panic!("missing lexical quality must fail closed");
        };
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.body.error.code, "internal_error");
    }

    #[test]
    fn freshness_tracks_the_generation_and_reconciliation_state() {
        assert!(
            Principal::desktop().resources.is_empty(),
            "desktop must take its explicit profile branch even with resources: []"
        );
        let mut status = DaemonStatus::starting("0.1.0");
        status.generation = Some("generation-a".to_owned());
        status.dirty = false;
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Lexical,
                false,
            )
            .header_value(),
            "current; basis=strict_hash"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::MetadataAudit,
                SearchMode::Lexical,
                false,
            )
            .header_value(),
            "current; basis=metadata_audit"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Lexical,
                true,
            )
            .header_value(),
            "current; basis=strict_hash"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Semantic,
                true,
            )
            .header_value(),
            "reconciling; basis=strict_hash"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Hybrid,
                true,
            )
            .header_value(),
            "reconciling; basis=strict_hash"
        );

        status.rebuilding = true;
        status.dirty = true;
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Lexical,
                false,
            )
            .header_value(),
            "reconciling; basis=strict_hash"
        );

        status.rebuilding = false;
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Lexical,
                false,
            )
            .header_value(),
            "stale; basis=strict_hash"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-a",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Semantic,
                true,
            )
            .header_value(),
            "stale; basis=strict_hash"
        );
        assert_eq!(
            response_freshness(
                &status,
                "generation-b",
                IndexFreshnessBasis::StrictHash,
                SearchMode::Lexical,
                false,
            )
            .header_value(),
            "stale; basis=strict_hash"
        );
    }

    #[tokio::test]
    async fn health_is_public_and_status_requires_authentication() {
        let app = build_router(
            test_state(),
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let status = app
            .oneshot(
                Request::builder()
                    .uri("/v0/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(status.headers().get(WWW_AUTHENTICATE).unwrap(), "Bearer");
    }

    #[tokio::test]
    async fn routing_failures_use_json_error_envelopes() {
        let app = build_router(
            test_state(),
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = missing.into_body().collect().await.unwrap().to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "not_found");

        let wrong_method = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
        let body = wrong_method.into_body().collect().await.unwrap().to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "method_not_allowed");
    }

    #[tokio::test]
    async fn lexical_search_keeps_the_frozen_success_shape() {
        let temporary = tempdir().unwrap();
        let vault = temporary.path().join("vault");
        let data = temporary.path().join("data");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join("note.md"), "# Search\nshapeprobe").unwrap();
        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "fixture".into(),
                path: vault,
                room: None,
            }],
            ..Config::default()
        };
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config, &data, runtime.clone()).unwrap();
        let generation = runtime.generation().unwrap();
        let mut status = DaemonStatus::starting("0.1.0");
        status.state = DaemonState::Ready;
        status.generation = Some(generation.clone());
        status.dirty = false;
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::Desktop,
                runtime,
                status: Arc::new(RwLock::new(status)),
                holder_gate: None,
            },
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"q":">body shapeprobe","mode":"lexical","limit":20}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(INDEX_FRESHNESS_HEADER).unwrap(),
            "current; basis=strict_hash"
        );
        assert_eq!(
            response.headers().get(GENERATION_HEADER).unwrap(),
            generation.as_str()
        );
        assert_eq!(
            response.headers().get(LEXICAL_PROFILE_HEADER).unwrap(),
            "lexical-v2"
        );
        assert_eq!(
            response
                .headers()
                .get(LEXICAL_MATCH_QUALITY_HEADER)
                .unwrap(),
            "standard_only"
        );
        assert_eq!(response.headers().get(FIELD_SCOPE_HEADER).unwrap(), "none");
        assert_eq!(
            response.headers().get(FIELD_EMPHASIS_HEADER).unwrap(),
            "body"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let response_keys: BTreeSet<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        // The envelope gains exactly one field: the policy identity of the
        // index these hits came out of. Deliberately not per-hit — an index is
        // a single-profile artifact, so a per-hit copy could only repeat itself.
        assert_eq!(
            response_keys,
            BTreeSet::from(["extraction_policy_fingerprint", "hits", "next_cursor"])
        );
        assert_eq!(
            value["extraction_policy_fingerprint"],
            kwiry_core::extraction_policy_fingerprint()
        );
        let hit_keys: BTreeSet<_> = value["hits"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            hit_keys,
            BTreeSet::from([
                "chunk_id",
                "coverage",
                "excerpt",
                "format",
                "frontmatter",
                "heading_path",
                "locator",
                "path",
                "score",
                "vault_id",
            ])
        );
        manager.shutdown().unwrap();
    }

    #[tokio::test]
    async fn lexical_search_discloses_partial_only_best_attempts_in_a_header() {
        let temporary = tempdir().unwrap();
        let vault = temporary.path().join("vault");
        let data = temporary.path().join("data");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join("target.md"), "amberstone birchwood dunefield").unwrap();
        fs::write(vault.join("support.md"), "cedarleaf").unwrap();
        let config = Config {
            vaults: vec![VaultRegistration {
                snapshot_id: None,
                id: "fixture".into(),
                path: vault,
                room: None,
            }],
            ..Config::default()
        };
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config, &data, runtime.clone()).unwrap();
        let generation = runtime.generation().unwrap();
        let mut status = DaemonStatus::starting("0.1.0");
        status.state = DaemonState::Ready;
        status.generation = Some(generation);
        status.dirty = false;
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::Desktop,
                runtime,
                status: Arc::new(RwLock::new(status)),
                holder_gate: None,
            },
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"q":"amberstone birchwood cedarleaf dunefield","mode":"lexical","limit":20}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(LEXICAL_MATCH_QUALITY_HEADER)
                .unwrap(),
            "partial_only"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let response: ApiSearchResponse = serde_json::from_slice(&body).unwrap();
        // The bounded exploratory partial pass surfaces every candidate that
        // carries at least one optional term, not only the best-attempt
        // preselected winner: target.md (three of the four terms) and
        // support.md (one term) both surface, with more overlap ranking
        // first.
        assert_eq!(response.hits.len(), 2);
        assert_eq!(response.hits[0].path, "target.md");
        assert_eq!(response.hits[1].path, "support.md");
        manager.shutdown().unwrap();
    }

    #[tokio::test]
    async fn unavailable_mode_uses_frozen_error_envelope() {
        let app = build_router(
            test_state(),
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"q":"notes"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "mode_unavailable");
    }

    #[tokio::test]
    async fn field_controls_are_rejected_by_mode_before_mode_availability() {
        let app = build_router(
            test_state(),
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        for body in [
            r#"{"q":"in:title Vendor7 meeting","mode":"hybrid","limit":20}"#,
            r#"{"q":">body Vendor7 meeting","mode":"semantic","limit":20}"#,
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v0/search")
                        .header(AUTHORIZATION, "Bearer secret")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
            assert_eq!(error.error.code, "invalid_field_control");
        }
    }

    #[tokio::test]
    async fn missing_generation_returns_typed_index_building_error() {
        let app = build_router(
            test_state(),
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"q":"notes","mode":"lexical","limit":20}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "index_building");
    }

    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "secure OpenClast ingestion is Linux-only pending platform guidance"
    )]
    #[tokio::test]
    async fn openclast_surface_has_no_desktop_auth_or_status_fallback() {
        let temporary = tempdir().unwrap();
        let auth_config = openclast_auth_config(temporary.path());
        let verifier = CapabilityVerifier::load(&auth_config, temporary.path()).unwrap();
        let resource = ResourceKey {
            tenant_id: "tenant_AAAAAAAAAAAAAAAAAAAA".into(),
            vault_id: "VaultOne_0123456789abc".into(),
            room_id: "RoomAaaa_0123456789abc".into(),
        };
        let token = search_capability(&resource, 20);
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::OpenClast,
                runtime: SearchRuntime::new(),
                status: Arc::new(RwLock::new(DaemonStatus::starting("0.1.0"))),
                holder_gate: None,
            },
            AuthState::openclast(verifier),
            HostProfile::OpenClast,
        );

        let health = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert_eq!(
            health.into_body().collect().await.unwrap().to_bytes(),
            r#"{"status":"ok","id_scheme":"room-v1","multi_room":"open"}"#
        );

        let status = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/status")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::NOT_FOUND);

        let desktop_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, "Bearer secret")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"q":"notes","mode":"lexical","limit":20}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(desktop_token.status(), StatusCode::UNAUTHORIZED);
        assert_open_room_headers(&desktop_token); // N32: 401 inside admission component

        let semantic = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"q":"notes","mode":"semantic","limit":20}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(semantic.status(), StatusCode::NOT_IMPLEMENTED);
        let body = semantic.into_body().collect().await.unwrap().to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "mode_unavailable");
    }

    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "secure OpenClast ingestion is Linux-only pending platform guidance"
    )]
    #[tokio::test]
    async fn openclast_search_enforces_signed_resources_and_limit() {
        let temporary = tempdir().unwrap();
        let vault = temporary.path().join("vault");
        let data = temporary.path().join("data");
        fs::create_dir(&vault).unwrap();
        fs::write(vault.join("note.md"), "# Search\nauthorizedprobe").unwrap();
        let auth_config = openclast_auth_config(temporary.path());
        let resource = ResourceKey {
            tenant_id: "tenant_AAAAAAAAAAAAAAAAAAAA".into(),
            vault_id: "VaultOne_0123456789abc".into(),
            room_id: "RoomAaaa_0123456789abc".into(),
        };
        let mut config = Config::default();
        config.server.profile = HostProfile::OpenClast;
        config.auth.openclast = Some(auth_config.clone());
        config.vaults = vec![VaultRegistration {
            snapshot_id: None,
            id: resource.vault_id.clone(),
            path: vault,
            room: Some(resource.room_id.clone()),
        }];
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let mut manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        manager.reconcile(config).unwrap();
        let generation = runtime
            .search_authorized_with_generation(
                "authorizedprobe",
                20,
                &kwiry_core::SearchFilters::default(),
                std::slice::from_ref(&resource),
            )
            .unwrap()
            .generation;
        let mut status = DaemonStatus::starting("0.1.0");
        status.state = DaemonState::Ready;
        status.generation = Some(generation.clone());
        status.dirty = false;
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::OpenClast,
                runtime,
                status: Arc::new(RwLock::new(status)),
                holder_gate: None,
            },
            AuthState::openclast(CapabilityVerifier::load(&auth_config, temporary.path()).unwrap()),
            HostProfile::OpenClast,
        );
        let token = search_capability(&resource, 20);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"q":"authorizedprobe","mode":"lexical","limit":20}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["kwiry-id-scheme"], "room-v1");
        assert_eq!(
            response.headers().get(INDEX_FRESHNESS_HEADER).unwrap(),
            "current; basis=strict_hash"
        );
        assert_eq!(
            response.headers().get(GENERATION_HEADER).unwrap(),
            generation.as_str()
        );
        assert_eq!(
            response.headers().get(LEXICAL_PROFILE_HEADER).unwrap(),
            "lexical-v2"
        );
        assert_eq!(
            response
                .headers()
                .get(LEXICAL_MATCH_QUALITY_HEADER)
                .unwrap(),
            "standard_only"
        );
        assert_eq!(response.headers().get(FIELD_SCOPE_HEADER).unwrap(), "none");
        assert_eq!(
            response.headers().get(FIELD_EMPHASIS_HEADER).unwrap(),
            "none"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let response: ApiSearchResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].vault_id, resource.vault_id);
        assert_eq!(
            response.hits[0].room_id.as_deref(),
            Some(resource.room_id.as_str())
        );

        let excessive_limit = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v0/search")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"q":"authorizedprobe","mode":"lexical","limit":21}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(excessive_limit.status(), StatusCode::FORBIDDEN);
        let body = excessive_limit
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let error: ApiErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.error.code, "limit_exceeded");
        manager.shutdown().unwrap();
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn component_holdings_format_p1_to_p4_p9_p15_p17_p18_n32() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let mut config = Config::default();
        config.server.profile = HostProfile::OpenClast;
        let mut auth_config = openclast_auth_config(directory.path());
        auth_config.legacy_identity_accept_until = Some(0);
        auth_config.workload_subject_allowlist = vec!["workload:synthetic-search".into()];
        config.auth.openclast = Some(auth_config.clone());
        for index in 0..256 {
            let path = directory.path().join(format!("room-{index}"));
            fs::create_dir(&path).unwrap();
            if index < 7 {
                fs::write(
                    path.join("index.md"),
                    format!("shared synthetic room {index}"),
                )
                .unwrap();
            }
            let (vault, room) = match index {
                0 => (
                    "VaultOne_0123456789abc".into(),
                    "RoomAaaa_0123456789abc".into(),
                ),
                1 => (
                    "VaultOne_0123456789abc".into(),
                    "RoomBbbb_0123456789abc".into(),
                ),
                2 => (
                    "VaultTwo_0123456789abc".into(),
                    "RoomDddd_0123456789abc".into(),
                ),
                3 => (
                    "VaultOne_0123456789abc".into(),
                    "roomAaaa_0123456789abc".into(),
                ),
                4 => (
                    "VaultOne_0123456789abc".into(),
                    "RoomXxxx_0123456789abc".into(),
                ),
                5 => (
                    "VaultOne_0123456789abc".into(),
                    "RoomXxxx_0123456789abd".into(),
                ),
                _ => ("VaultTwo_0123456789abc".into(), format!("Room_{index:017}")),
            };
            config.vaults.push(VaultRegistration {
                snapshot_id: None,
                id: vault,
                path,
                room: Some(room),
            });
        }
        let resources: Vec<_> = config
            .vaults
            .iter()
            .map(|vault| config.resource_key(vault).unwrap())
            .collect();
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        runtime.set_openclast_registrations(&config);
        let mut manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        manager.reconcile(config.clone()).unwrap();
        let status = Arc::new(RwLock::new(DaemonStatus::starting("0.1.0")));
        let verifier = CapabilityVerifier::load(&auth_config, &data).unwrap();
        let epoch: u64 = fs::read_to_string(data.join("replay-epoch"))
            .unwrap()
            .parse()
            .unwrap();
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::OpenClast,
                runtime: runtime.clone(),
                status: status.clone(),
                holder_gate: None,
            },
            AuthState::openclast(verifier),
            HostProfile::OpenClast,
        );
        assert_open_health(&app).await; // P17: populated generation
        status.write().await.rebuilding = true;
        assert_open_health(&app).await; // P17: rebuilding, not a production Holdings integration
        let iat = loop {
            let now = crate::capability::unix_time().unwrap();
            if now > epoch {
                break now;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        let sign = |set: &[ResourceKey], jti: usize| {
            let mut set = set.to_vec();
            set.sort();
            let claims = json!({
                "iss": "issuer", "aud": "kwiry-search", "sub": "workload:synthetic-search",
                "jti": format!("component-{jti}"), "iat": iat, "nbf": iat, "exp": iat + 60,
                "tenant": "tenant_AAAAAAAAAAAAAAAAAAAA", "actions": ["search:lexical"],
                "resources": set, "constraints": {"max_limit": 20},
            });
            let mut header = Header::new(Algorithm::EdDSA);
            header.kid = Some("ed01".into());
            header.typ = Some("kwiry-cap+jwt".into());
            encode(
                &header,
                &claims,
                &EncodingKey::from_ed_der(ED25519_PRIVATE_DER),
            )
            .unwrap()
        };
        let request = |set: &[ResourceKey], jti, limit| {
            Request::builder()
                .method("POST")
                .uri("/v0/search")
                .header(AUTHORIZATION, format!("Bearer {}", sign(set, jti)))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"q":"shared", "mode":"lexical", "limit":limit}).to_string(),
                ))
                .unwrap()
        };
        for (jti, set, hits) in [
            (1, resources[..1].to_vec(), 1),
            (2, resources[..2].to_vec(), 2),
            (3, resources[..3].to_vec(), 3),
            (4, resources.clone(), 7),
            (9, vec![resources[0].clone(), resources[3].clone()], 2),
            (15, resources[4..=5].to_vec(), 2),
        ] {
            let response = app.clone().oneshot(request(&set, jti, 20)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "P{jti}");
            assert_open_room_headers(&response);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let response: ApiSearchResponse = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(response.hits.len(), hits);
            let ids: std::collections::BTreeSet<_> =
                response.hits.iter().map(|hit| &hit.chunk_id).collect();
            assert_eq!(ids.len(), hits); // P2 ties verifier admission to the real id derivation.
            for hit in response.hits {
                assert!(set.iter().any(|key| hit.vault_id == key.vault_id
                    && hit.room_id.as_ref() == Some(&key.room_id)));
                assert_eq!(hit.path, "index.md");
            }
        }
        let response = app
            .clone()
            .oneshot(request(&resources[..2], 40, 21))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_open_room_headers(&response);
        // R17: removing a registration refuses the whole set even while the
        // prior generation still has that partition and a hit from another room.
        config.vaults.remove(1);
        runtime.set_openclast_registrations(&config);
        let response = app.oneshot(request(&resources[..2], 41, 20)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_open_room_headers(&response);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            r#"{"error":{"code":"resource_unavailable","message":"an authorized resource is not available for search","resource_indexes":[1]}}"#
        );
        manager.shutdown().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn spawn_server_installs_sigterm_handler_before_returning() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = spawn_server(listener, Router::new());
            // On a current-thread runtime the spawned server task has not been
            // polled yet. Raising SIGTERM now reproduces a caller signaling the
            // daemon right after reading its startup line: without eager
            // handler installation, SIGTERM either kills the process or is lost
            // before the shutdown future registers its listener.
            let rc = unsafe { libc::kill(std::process::id() as libc::pid_t, libc::SIGTERM) };
            assert_eq!(rc, 0, "failed to deliver SIGTERM to self");
            let served = tokio::time::timeout(std::time::Duration::from_secs(2), server)
                .await
                .expect("server did not observe SIGTERM sent before first poll")
                .expect("server task panicked");
            served.expect("server returned an I/O error during graceful shutdown");
        });
    }

    #[tokio::test]
    async fn semantic_and_hybrid_report_reconciling_during_backfill_while_lexical_stays_current() {
        let temporary = tempfile::tempdir().unwrap();
        let vault = temporary.path().join("vault");
        let data = temporary.path().join("data");
        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("note.md"), "heliograph lantern").unwrap();
        let config = Config {
            vaults: vec![kwiry_core::VaultRegistration {
                snapshot_id: None,
                id: "notes".into(),
                path: vault,
                room: None,
            }],
            ..Config::default()
        };
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        let status_value = status_from_manifest(
            &config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        );
        let status = Arc::new(RwLock::new(status_value));
        let (manager_handle, manager_task) = spawn_manager(manager, runtime.clone());
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::Desktop,
                runtime: runtime.clone(),
                status: status.clone(),
                holder_gate: None,
            },
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );

        let resume_backfill = manager_handle.pause_for_test().await;
        let store_path = data.join("semantic").join("semantic.db");
        let loader = tokio::spawn(run_semantic_loader(
            runtime.clone(),
            status.clone(),
            manager_handle.clone(),
            move |runtime| {
                let semantic = kwiry_core::SemanticRuntime::open(
                    &store_path,
                    Box::new(kwiry_core::HashEmbedder::new()),
                )?;
                runtime.install_semantic(Arc::new(semantic));
                Ok(())
            },
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while status.read().await.model.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("semantic loader should publish model before backfill finishes");

        let search_freshness = |app: Router, mode: &'static str| async move {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/v0/search")
                        .header("authorization", "Bearer secret")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "q": "heliograph",
                                "mode": mode,
                                "limit": 10
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "mode={mode}");
            response
                .headers()
                .get(INDEX_FRESHNESS_HEADER)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };

        let semantic_during = search_freshness(app.clone(), "semantic").await;
        let hybrid_during = search_freshness(app.clone(), "hybrid").await;
        let lexical_during = search_freshness(app.clone(), "lexical").await;

        let _ = resume_backfill.send(());
        loader.await.unwrap();

        assert_eq!(semantic_during, "reconciling; basis=strict_hash");
        assert_eq!(hybrid_during, "reconciling; basis=strict_hash");
        assert_eq!(lexical_during, "current; basis=strict_hash");

        assert_eq!(
            search_freshness(app.clone(), "semantic").await,
            "current; basis=strict_hash"
        );
        assert_eq!(
            search_freshness(app.clone(), "hybrid").await,
            "current; basis=strict_hash"
        );
        assert_eq!(
            search_freshness(app, "lexical").await,
            "current; basis=strict_hash"
        );
        assert_eq!(
            runtime
                .search_semantic("heliograph", 10, &kwiry_core::SearchFilters::default())
                .unwrap()
                .len(),
            1
        );

        shutdown_manager(manager_handle, manager_task)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn semantic_backfill_uses_current_config_instead_of_startup_config() {
        let temporary = tempfile::tempdir().unwrap();
        let vault_a = temporary.path().join("vault-a");
        let vault_b = temporary.path().join("vault-b");
        let data = temporary.path().join("data");
        std::fs::create_dir(&vault_a).unwrap();
        std::fs::create_dir(&vault_b).unwrap();
        std::fs::write(vault_a.join("a.md"), "alphavaultterm").unwrap();
        std::fs::write(vault_b.join("b.md"), "betavaultterm").unwrap();

        let startup_config = Config {
            vaults: vec![kwiry_core::VaultRegistration {
                snapshot_id: None,
                id: "vault-a".into(),
                path: vault_a.clone(),
                room: None,
            }],
            ..Config::default()
        };
        let updated_config = Config {
            vaults: vec![
                startup_config.vaults[0].clone(),
                kwiry_core::VaultRegistration {
                    snapshot_id: None,
                    id: "vault-b".into(),
                    path: vault_b,
                    room: None,
                },
            ],
            ..Config::default()
        };

        build_index(&startup_config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(startup_config.clone(), &data, runtime.clone()).unwrap();
        let status = Arc::new(RwLock::new(status_from_manifest(
            &startup_config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        )));
        let (manager_handle, manager_task) = spawn_manager(manager, runtime.clone());

        let (load_entered_tx, load_entered_rx) = std::sync::mpsc::channel();
        let (load_resume_tx, load_resume_rx) = std::sync::mpsc::channel();
        let store_path = data.join("semantic").join("semantic.db");
        let loader = tokio::spawn(run_semantic_loader(
            runtime.clone(),
            status.clone(),
            manager_handle.clone(),
            move |runtime| {
                let _ = load_entered_tx.send(());
                let _ = load_resume_rx.recv();
                let semantic = kwiry_core::SemanticRuntime::open(
                    &store_path,
                    Box::new(kwiry_core::HashEmbedder::new()),
                )?;
                runtime.install_semantic(Arc::new(semantic));
                Ok(())
            },
        ));

        tokio::task::spawn_blocking(move || {
            load_entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("semantic loader should begin loading");
        })
        .await
        .unwrap();

        // Simulate a live config reload adding vault-b while the model loads.
        manager_handle
            .reconcile_scoped(updated_config, ReconcileScope::Full)
            .await
            .unwrap();
        assert_eq!(
            runtime
                .search_filtered("betavaultterm", 10, &kwiry_core::SearchFilters::default())
                .unwrap()
                .len(),
            1
        );

        let _ = load_resume_tx.send(());
        loader.await.unwrap();

        let filters = kwiry_core::SearchFilters::default();
        assert_eq!(
            runtime
                .search_filtered("betavaultterm", 10, &filters)
                .unwrap()
                .len(),
            1,
            "vault added while model loaded must stay in the lexical index"
        );
        let semantic_hits = runtime
            .search_semantic("betavaultterm", 10, &filters)
            .unwrap();
        assert!(
            semantic_hits.iter().any(|hit| hit.vault_id == "vault-b"),
            "vault added while model loaded must be embedded during backfill: {semantic_hits:?}"
        );

        shutdown_manager(manager_handle, manager_task)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn semantic_backfilling_clears_on_later_full_pass_after_initial_catch_up_fails() {
        let temporary = tempfile::tempdir().unwrap();
        let vault = temporary.path().join("vault");
        let data = temporary.path().join("data");
        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("note.md"), "recovery lantern").unwrap();
        let config = Config {
            vaults: vec![kwiry_core::VaultRegistration {
                snapshot_id: None,
                id: "notes".into(),
                path: vault,
                room: None,
            }],
            ..Config::default()
        };
        build_index(&config, &data).unwrap();
        let runtime = SearchRuntime::new();
        let manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
        let status = Arc::new(RwLock::new(status_from_manifest(
            &config,
            manager.manifest(),
            &VaultStatusNotes::default(),
            runtime.generation(),
        )));
        let (manager_handle, manager_task) = spawn_manager(manager, runtime.clone());
        let app = build_router(
            AppState {
                live_gate: None,
                profile: HostProfile::Desktop,
                runtime: runtime.clone(),
                status: status.clone(),
                holder_gate: None,
            },
            AuthState::desktop("secret".to_owned()),
            HostProfile::Desktop,
        );

        manager_handle.fail_next_reconcile_for_test().await;
        let store_path = data.join("semantic").join("semantic.db");
        run_semantic_loader(
            runtime.clone(),
            status.clone(),
            manager_handle.clone(),
            move |runtime| {
                let semantic = kwiry_core::SemanticRuntime::open(
                    &store_path,
                    Box::new(kwiry_core::HashEmbedder::new()),
                )?;
                runtime.install_semantic(Arc::new(semantic));
                Ok(())
            },
        )
        .await;

        let freshness = |app: Router, mode: &'static str| async move {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/v0/search")
                        .header("authorization", "Bearer secret")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "q": "recovery",
                                "mode": mode,
                                "limit": 10
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "mode={mode}");
            response
                .headers()
                .get(INDEX_FRESHNESS_HEADER)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };

        assert!(runtime.semantic_backfilling());
        assert_eq!(
            freshness(app.clone(), "semantic").await,
            "reconciling; basis=strict_hash"
        );
        assert_eq!(
            freshness(app.clone(), "hybrid").await,
            "reconciling; basis=strict_hash"
        );
        assert_eq!(
            freshness(app.clone(), "lexical").await,
            "current; basis=strict_hash"
        );

        // A path-scoped pass does not claim full semantic catch-up.
        manager_handle
            .reconcile_scoped(
                config.clone(),
                ReconcileScope::Paths(std::collections::BTreeSet::from([(
                    "notes".into(),
                    "note.md".into(),
                )])),
            )
            .await
            .unwrap();
        assert!(runtime.semantic_backfilling());

        // A later clean full pass catches up embeddings and clears the flag.
        manager_handle
            .reconcile_scoped(config, ReconcileScope::Full)
            .await
            .unwrap();
        assert!(!runtime.semantic_backfilling());
        assert_eq!(
            freshness(app.clone(), "semantic").await,
            "current; basis=strict_hash"
        );
        assert_eq!(freshness(app, "hybrid").await, "current; basis=strict_hash");
        assert_eq!(
            runtime
                .search_semantic("recovery", 10, &kwiry_core::SearchFilters::default())
                .unwrap()
                .len(),
            1
        );

        shutdown_manager(manager_handle, manager_task)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    const WATCH_ARMING_DIR_ENV: &str = "KWIRY_TEST_WATCH_ARMING_DIR";
    #[cfg(unix)]
    const WATCH_ARMING_ADDR_ENV: &str = "KWIRY_TEST_WATCH_ARMING_ADDR";

    #[cfg(unix)]
    #[test]
    #[ignore = "child process of desktop_state_waits_for_watch_arming_before_ready"]
    fn watch_arming_child() {
        let Some(root) = std::env::var_os(WATCH_ARMING_DIR_ENV) else {
            return;
        };
        let addr = std::env::var(WATCH_ARMING_ADDR_ENV).unwrap();
        let root = std::path::PathBuf::from(root);
        let entered = root.join("entered");
        let release = root.join("release");
        *crate::watcher::BEFORE_ARMING.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                fs::write(&entered, b"").unwrap();
                while !release.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        }));
        let paths =
            Paths::resolve(Some(root.join("config.toml")), Some(root.join("data"))).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(super::serve(paths, Some(addr), false))
            .unwrap();
    }

    /// Holds initial watch arming via a test-only hook and proves that status
    /// stays Starting (not Ready, search not current) until watches are armed,
    /// that a change right after Ready is caught without waiting for the 60 s
    /// safety pass, and that SIGTERM during the wait exits cleanly.
    #[cfg(unix)]
    #[test]
    fn desktop_state_waits_for_watch_arming_before_ready() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        struct RestoreMode(std::path::PathBuf, u32);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
            }
        }

        let http = |addr: SocketAddr, token: &str, method: &str, path: &str, body: Option<&str>| {
            let body = body.unwrap_or_default();
            let timeout = Duration::from_secs(2);
            let mut stream = TcpStream::connect_timeout(&addr, timeout).unwrap();
            stream.set_read_timeout(Some(timeout)).unwrap();
            stream.set_write_timeout(Some(timeout)).unwrap();
            write!(
                stream,
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            let status: u16 = headers
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (status, body.to_owned(), headers.to_owned())
        };
        let get_status = |addr: SocketAddr, token: &str| -> DaemonStatus {
            let (code, body, _) = http(addr, token, "GET", "/v0/status", None);
            assert_eq!(code, 200, "{body}");
            serde_json::from_str(&body).unwrap()
        };
        let do_search = |addr: SocketAddr, token: &str, query: &str| -> (usize, String) {
            let payload = json!({ "q": query, "mode": "lexical", "limit": 20 }).to_string();
            let (code, body, headers) = http(addr, token, "POST", "/v0/search", Some(&payload));
            assert_eq!(code, 200, "{body}");
            let freshness = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("x-kwiry-index-freshness")
                        .then(|| {
                            value
                                .split(';')
                                .next()
                                .unwrap_or_default()
                                .trim()
                                .to_owned()
                        })
                })
                .unwrap_or_default();
            let hits = serde_json::from_str::<ApiSearchResponse>(&body)
                .unwrap()
                .hits
                .len();
            (hits, freshness)
        };
        fn wait_until(mut pred: impl FnMut() -> bool, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                if pred() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!("timed out waiting for {what}");
        }
        let spawn_child = |root: &Path| -> (ChildGuard, SocketAddr) {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = probe.local_addr().unwrap();
            drop(probe);
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "server::tests::watch_arming_child"])
                .env(WATCH_ARMING_DIR_ENV, root)
                .env(WATCH_ARMING_ADDR_ENV, addr.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            (ChildGuard(child), addr)
        };

        let root = tempdir().unwrap();
        let vault = root.path().join("vault");
        let data = root.path().join("data");
        fs::create_dir(&vault).unwrap();
        let note = vault.join("note.md");
        let locked = vault.join("locked.md");
        fs::write(&note, "beforearmingtoken").unwrap();
        fs::write(&locked, "lockedarmingtoken").unwrap();
        let paths =
            Paths::resolve(Some(root.path().join("config.toml")), Some(data.clone())).unwrap();
        let mut config = Config::default();
        config.vaults.push(VaultRegistration {
            id: "notes".into(),
            path: vault.clone(),
            room: None,
            snapshot_id: None,
        });
        kwiry_core::save_config(&paths.config, &config).unwrap();
        let token = bootstrap_desktop(&paths).unwrap().token().to_owned();

        let entered = root.path().join("entered");
        let release = root.path().join("release");
        let (mut child, addr) = spawn_child(root.path());
        wait_until(
            || {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "child exited before arming hook"
                );
                entered.exists()
            },
            "watch arming hook",
        );

        // Give an unfixed daemon plenty of time to race ahead to Ready.
        std::thread::sleep(Duration::from_millis(150));
        let while_arming = get_status(addr, &token);
        assert_eq!(while_arming.state, DaemonState::Starting);
        assert!(while_arming.generation.is_none());
        assert!(while_arming.dirty);
        assert!(!data.join("connection.json").exists());
        let (hits, freshness) = do_search(addr, &token, "beforearmingtoken");
        assert_eq!(hits, 1);
        assert_eq!(freshness, "stale");

        fs::write(&release, b"").unwrap();
        wait_until(
            || get_status(addr, &token).state == DaemonState::Ready,
            "DaemonState::Ready after releasing watch arming",
        );

        // Immediately after Ready, changes must be noticed without waiting for
        // the 60-second safety pass.
        if unsafe { libc::geteuid() != 0 } {
            let restore = RestoreMode(locked.clone(), 0o600);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            wait_until(
                || get_status(addr, &token).state == DaemonState::Degraded,
                "Degraded after immediate chmod 000",
            );
            drop(restore);
            wait_until(
                || get_status(addr, &token).state == DaemonState::Ready,
                "Ready after restoring permissions",
            );
        }
        fs::write(&note, "afterreadyimmediatetoken").unwrap();
        wait_until(
            || do_search(addr, &token, "afterreadyimmediatetoken") == (1, "current".to_owned()),
            "immediate edit after Ready",
        );

        assert_eq!(
            unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
        wait_until(
            || child.0.try_wait().unwrap().is_some(),
            "clean exit after SIGTERM",
        );
        assert!(child.0.wait().unwrap().success());

        // Second start (existing index): SIGTERM while waiting on watch arming
        // must end the process cleanly without reporting Ready.
        fs::remove_file(&entered).unwrap();
        fs::remove_file(&release).unwrap();
        let (mut child, addr) = spawn_child(root.path());
        wait_until(
            || {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "child exited before second arming hook"
                );
                entered.exists()
            },
            "second watch arming hook",
        );
        assert_eq!(get_status(addr, &token).state, DaemonState::Starting);
        assert_eq!(
            unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
        wait_until(
            || child.0.try_wait().unwrap().is_some(),
            "prompt exit on SIGTERM during watch arming wait",
        );
        assert!(child.0.wait().unwrap().success());
    }
}
