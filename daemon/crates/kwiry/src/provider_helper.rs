//! Experimental provider-helper mode (trial only): the search provider
//! contract (DRAFT v1, wire form §2.3) as HTTP/1.1 + JSON on a local Unix
//! domain socket, in front of `kwiry_core::ProviderStore`.
//!
//! Desktop and non-governed. No TCP listener, no outbound network, no
//! secrets, no workspace reads: the helper indexes only the bytes a host
//! pushes. Every name the contract may still rename (routes, headers, JSON
//! keys and shapes, error tokens and their HTTP statuses) lives in [`wire`];
//! the store speaks in Rust types and enums and knows none of them. The one
//! exception is the exclusion reason classes `status` counts by (for example
//! `over_transport_cap`), which are Kwiry's own and come from the store.
//! See `docs/provider-helper-trial.md`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::serve::IncomingStream;
use kwiry_core::{
    PROVIDER_MATCHER, PROVIDER_MAX_ITEM_BYTES, ProviderError, ProviderErrorCode, ProviderQuery,
    ProviderStore,
};
use serde_json::{Value, json};
use tokio::net::UnixListener;

/// Everything the partner's contract may rename or reshape.
pub(crate) mod wire {
    use axum::http::StatusCode;
    use kwiry_core::{
        PROVIDER_MATCHER, PROVIDER_MATCHER_UNICODE_VERSION, PROVIDER_MAX_ITEM_BYTES,
        PROVIDER_MAX_LIMIT, PROVIDER_MAX_QUERY_PARTITIONS, ProviderAsOf, ProviderErrorCode,
        ProviderFeedMode, ProviderKind, ProviderKindStatus, ProviderMode, ProviderQueryOutcome,
        ProviderState, ProviderStatus,
    };
    use serde::Deserialize;
    use serde_json::{Value, json};

    pub const CONTRACT: &str = "search-provider/1";
    pub const PROFILE_HEADER: &str = "search-provider-profile";
    pub const PROFILE: &str = "v1";
    pub const HEADER_ITEM_VERSION: &str = "provider-item-version";
    pub const HEADER_ITEM_PATH: &str = "provider-item-path";

    pub const ROUTE_HELLO: &str = "/v1/hello";
    pub const ROUTE_QUERY: &str = "/v1/query";
    pub const ROUTE_PARTITION: &str = "/v1/partitions/{partition}";
    pub const ROUTE_BEGIN: &str = "/v1/partitions/{partition}/begin";
    pub const ROUTE_ITEM: &str = "/v1/partitions/{partition}/items/{id}";
    pub const ROUTE_CHECKPOINT: &str = "/v1/partitions/{partition}/checkpoint";
    pub const ROUTE_COMMIT: &str = "/v1/partitions/{partition}/commit";
    pub const ROUTE_STATUS: &str = "/v1/partitions/{partition}/status";

    /// Largest JSON request body (§2.3: a 4,096-byte query plus 128 terms fits).
    pub const MAX_JSON_BODY_BYTES: usize = 65_536;
    /// Search modes. `semantic` and `hybrid` are offered only with a loaded
    /// model; anything not offered is `mode_unavailable`.
    pub const LEXICAL: &str = "lexical";
    pub const SEMANTIC: &str = "semantic";
    pub const HYBRID: &str = "hybrid";
    pub const DEFAULT_DEADLINE_MS: u64 = 10_000;
    pub const MAX_DEADLINE_MS: u64 = 60_000;

    pub fn retrieval(semantic: bool) -> Vec<&'static str> {
        if semantic {
            vec![LEXICAL, SEMANTIC, HYBRID]
        } else {
            vec![LEXICAL]
        }
    }

    pub fn hello(semantic: bool) -> Value {
        let engine = crate::engine::engine();
        let (major, minor, patch) = PROVIDER_MATCHER_UNICODE_VERSION;
        json!({
            "contract": CONTRACT,
            "name": env!("CARGO_PKG_NAME"),
            "version": engine.version,
            "capabilities": {
                "retrieval": retrieval(semantic),
                "matchers": [PROVIDER_MATCHER],
                "matcherUnicodeVersion": format!("{major}.{minor}.{patch}"),
                "ordering": "relevance",
                "maxLimit": PROVIDER_MAX_LIMIT,
                "maxPartitions": PROVIDER_MAX_QUERY_PARTITIONS,
                "maxNoteBytes": PROVIDER_MAX_ITEM_BYTES,
            },
            "experimental": true,
            "build": {"commit": engine.commit, "target": engine.build},
        })
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct BeginBody {
        pub epoch: u64,
        pub mode: String,
    }

    pub fn search_mode(mode: &str) -> Option<ProviderMode> {
        match mode {
            LEXICAL => Some(ProviderMode::Lexical),
            SEMANTIC => Some(ProviderMode::Semantic),
            HYBRID => Some(ProviderMode::Hybrid),
            _ => None,
        }
    }

    pub fn mode_name(mode: ProviderMode) -> &'static str {
        match mode {
            ProviderMode::Lexical => LEXICAL,
            ProviderMode::Semantic => SEMANTIC,
            ProviderMode::Hybrid => HYBRID,
        }
    }

    /// The coverage `mode` of one kind of index (a `hybrid` answer reports
    /// a lexical and a semantic entry for every partition).
    pub fn kind_name(kind: ProviderKind) -> &'static str {
        match kind {
            ProviderKind::Lexical => LEXICAL,
            ProviderKind::Semantic => SEMANTIC,
        }
    }

    pub fn feed_mode(mode: &str) -> Option<ProviderFeedMode> {
        match mode {
            "full" => Some(ProviderFeedMode::Full),
            "delta" => Some(ProviderFeedMode::Delta),
            _ => None,
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct CheckpointBody {
        pub n: u64,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct CommitBody {}

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Question {
        pub text: String,
        #[serde(default)]
        pub mode: Option<String>,
    }

    /// The host's matcher tokens of `q.text`: a plain list (draft v1) or
    /// `{"matcher": "current-body-words-v1", "list": [...]}` (draft v2).
    #[derive(Deserialize)]
    #[serde(untagged)]
    pub enum Terms {
        List(Vec<String>),
        Named(NamedTerms),
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct NamedTerms {
        pub matcher: String,
        pub list: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    pub struct QueryBody {
        pub partitions: Vec<String>,
        pub q: Question,
        /// Authoritative for the lexical recall obligation. Absent or empty:
        /// derived from `q.text` with the same matcher.
        #[serde(default)]
        pub terms: Option<Terms>,
        pub limit: usize,
        /// Absolute Unix time in milliseconds.
        #[serde(default)]
        pub deadline_ms: Option<u64>,
    }

    /// Error tokens raised by the adapter itself, not by the store.
    pub const FORBIDDEN: &str = "forbidden";
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    pub const MODE_UNAVAILABLE: &str = "mode_unavailable";
    pub const MATCHER_UNAVAILABLE: &str = "matcher_unavailable";

    /// The contract's status and token for a store refusal.
    pub fn refusal(code: ProviderErrorCode) -> (StatusCode, &'static str) {
        match code {
            ProviderErrorCode::BadRequest => (StatusCode::BAD_REQUEST, "bad_request"),
            ProviderErrorCode::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            ProviderErrorCode::NoOpenFeed => (StatusCode::CONFLICT, "no_open_feed"),
            ProviderErrorCode::EpochMismatch => (StatusCode::CONFLICT, "epoch_mismatch"),
            ProviderErrorCode::EpochRegressed => (StatusCode::CONFLICT, "epoch_regressed"),
            ProviderErrorCode::CheckpointNotIncreasing => {
                (StatusCode::CONFLICT, "checkpoint_not_increasing")
            }
            ProviderErrorCode::VersionMismatch => {
                (StatusCode::UNPROCESSABLE_ENTITY, "version_mismatch")
            }
            ProviderErrorCode::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            ProviderErrorCode::ModeUnavailable => (StatusCode::BAD_REQUEST, MODE_UNAVAILABLE),
            ProviderErrorCode::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            ProviderErrorCode::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }

    fn state(state: ProviderState) -> &'static str {
        match state {
            ProviderState::Ready => "ready",
            ProviderState::Building => "building",
            ProviderState::Unavailable => "unavailable",
        }
    }

    pub fn as_of(as_of: Option<ProviderAsOf>) -> Value {
        as_of.map_or(
            Value::Null,
            |as_of| json!({"epoch": as_of.epoch, "n": as_of.n}),
        )
    }

    pub fn commit_reply(committed: ProviderAsOf) -> Value {
        json!({"asOf": as_of(Some(committed))})
    }

    pub fn query_reply(outcome: &ProviderQueryOutcome) -> Value {
        let coverage: Vec<_> = outcome
            .coverage
            .iter()
            .map(|c| {
                json!({"partition": c.partition, "mode": kind_name(c.kind), "state": state(c.state), "asOf": as_of(c.as_of)})
            })
            .collect();
        let refs: Vec<_> = outcome
            .refs
            .iter()
            .map(|r| json!({"partition": r.partition, "id": r.id, "version": r.version}))
            .collect();
        json!({"mode": mode_name(outcome.mode), "coverage": coverage, "refs": refs})
    }

    pub fn status_reply(status: &ProviderStatus) -> Value {
        let mut reply = json!({
            "state": state(status.state),
            "asOf": as_of(status.as_of),
            "notes": status.notes,
            "excluded": status.excluded,
            "partial": status.partial,
            "indexBytes": status.index_bytes,
        });
        // Present only when an embedding model is loaded.
        if let Some(semantic) = &status.semantic {
            reply["semantic"] = kind_status(semantic);
        }
        reply
    }

    fn kind_status(status: &ProviderKindStatus) -> Value {
        json!({
            "state": state(status.state),
            "asOf": as_of(status.as_of),
            "pendingNotes": status.pending_notes,
        })
    }

    pub fn error_body(code: &str) -> Value {
        json!({"error": {"code": code}})
    }
}

type Store = Arc<ProviderStore>;

/// The connecting process's user, from `SO_PEERCRED`.
#[derive(Clone, Copy, Debug)]
struct PeerUid(Option<u32>);

impl Connected<IncomingStream<'_, UnixListener>> for PeerUid {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Self(stream.io().peer_cred().ok().map(|cred| cred.uid()))
    }
}

/// Embedding model options. Without `model_dir` the helper is lexical only.
pub(crate) struct ModelOptions {
    pub model_dir: Option<PathBuf>,
    pub embed_threads: Option<usize>,
}

pub(crate) async fn run(socket: PathBuf, data_dir: PathBuf, model: ModelOptions) -> Result<()> {
    // Everything this mode writes (index files, vector files, the marker,
    // the socket) is for this user only. The helper is its own process, so
    // the mask is set once, before the first file is created.
    // SAFETY: umask only swaps the process file-mode mask.
    unsafe { libc::umask(0o077) };
    // Taken before the store touches anything: a second helper on the same
    // directory, under any socket name, refuses instead of changing a live
    // index. Never dropped, so the kernel releases it when the process exits:
    // blocking store work can outlive this function, and a successor must not
    // reopen the directory while that work still writes to it.
    std::mem::forget(lock_data_dir(&data_dir).await?);
    let store = tokio::task::spawn_blocking(move || open_store(&data_dir, model)).await??;
    serve_store(store, &socket).await
}

/// SIGTERM and SIGINT handlers installed synchronously before embedding starts,
/// so a stop during start-up is queued until graceful shutdown runs
/// [`ProviderStore::close`].
struct ShutdownSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn install() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())
                .context("failed to install SIGTERM handler")?,
            interrupt: signal(SignalKind::interrupt())
                .context("failed to install SIGINT handler")?,
        })
    }

    async fn wait(mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {},
            _ = self.interrupt.recv() => {},
        }
    }
}

/// Ensures [`ProviderStore::close`] runs on any deliberate exit path once
/// embedding has started, clearing the current attempt marker.
struct CloseOnDrop(Store);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
static AFTER_RESUME: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

async fn serve_store(store: ProviderStore, socket: &Path) -> Result<()> {
    let (listener, bound) = bind_socket(socket).await?;
    let shutdown = match ShutdownSignals::install() {
        Ok(shutdown) => shutdown,
        Err(error) => {
            drop(listener);
            bound.remove().await;
            return Err(error);
        }
    };
    let store = Arc::new(store);
    let _close = CloseOnDrop(Arc::clone(&store));
    store.resume_embedding();
    #[cfg(test)]
    if let Some(hook) = AFTER_RESUME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        hook();
    }
    eprintln!(
        "provider helper (experimental) pid {} listening on {} (retrieval: {})",
        std::process::id(),
        socket.display(),
        wire::retrieval(store.semantic_enabled()).join(", ")
    );
    let service = router(Arc::clone(&store)).into_make_service_with_connect_info::<PeerUid>();
    let result = axum::serve(listener, service)
        .with_graceful_shutdown(shutdown.wait())
        .await;
    // This exit is deliberate, whatever is still being embedded.
    store.close();
    // The listener is closed by now; remove the path only if it still names
    // the socket this process bound, never a successor's.
    bound.remove().await;
    result.context("provider helper server failed")
}

/// How long a start waits for a lock a cooperating helper holds: long enough
/// for an old helper's graceful exit during a restart, short enough that a
/// refused start is reported promptly.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// How long a liveness probe of an existing socket may take.
const PROBE_WAIT: Duration = Duration::from_secs(2);

/// Creates the data directory (mode 0700) if needed and takes an exclusive
/// lock on the directory itself for the life of the process. Nothing is
/// written into the directory, so the store's own emptiness and marker checks
/// are unchanged.
async fn lock_data_dir(data_dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)
        .with_context(|| format!("data directory {} is not usable", data_dir.display()))?;
    let dir = std::fs::File::open(data_dir)
        .with_context(|| format!("data directory {} is not usable", data_dir.display()))?;
    if !dir.metadata()?.is_dir() {
        bail!("data directory {} is not a directory", data_dir.display());
    }
    if !wait_for_lock(&dir).await? {
        bail!(
            "data directory {} is in use by another provider helper; refusing to start",
            data_dir.display()
        );
    }
    Ok(dir)
}

/// Takes `file`'s exclusive lock, waiting up to [`LOCK_WAIT`]. `false` when
/// another holder kept it the whole time.
async fn wait_for_lock(file: &std::fs::File) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(false);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// The lock serialising every change to one socket path among cooperating
/// helpers: `<socket>.lock` beside it, mode 0600, never removed (removing a
/// lock file would let two holders lock different files).
async fn lock_socket_path(socket: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut name = socket.as_os_str().to_owned();
    name.push(".lock");
    let path = PathBuf::from(name);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("socket lock {} is not usable", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("socket lock {} is not a regular file", path.display());
    }
    if !wait_for_lock(&file).await? {
        bail!(
            "socket {} is being set up by another provider helper; refusing to start",
            socket.display()
        );
    }
    Ok(file)
}

/// What a connection attempt says about an existing socket file.
enum Probe {
    /// Something accepted the connection: the socket is in use.
    Live,
    /// Connection refused: nobody is listening, the file is left over.
    Stale,
    /// The path disappeared before the attempt.
    Gone,
}

/// Connects to `socket` to learn whether anything listens on it. Every
/// answer other than accepted, refused or gone is ambiguous and refused.
async fn probe(socket: &Path) -> Result<Probe> {
    use std::io::ErrorKind;

    match tokio::time::timeout(PROBE_WAIT, tokio::net::UnixStream::connect(socket)).await {
        Ok(Ok(_)) => Ok(Probe::Live),
        Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused => Ok(Probe::Stale),
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound => Ok(Probe::Gone),
        Ok(Err(error)) => bail!(
            "cannot tell whether socket {} is in use ({error}); refusing to replace it",
            socket.display()
        ),
        Err(_) => bail!(
            "socket {} did not answer a connection attempt in time; refusing to replace it",
            socket.display()
        ),
    }
}

/// A socket file by identity, independent of the path that names it now.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

/// Removes `path` only while it still names the socket `identity`; anything
/// else there (a successor's socket, another file, nothing) is left alone.
fn remove_if_same(path: &Path, identity: FileIdentity) -> std::io::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    match std::fs::symlink_metadata(path) {
        Ok(now) if now.file_type().is_socket() && FileIdentity::of(&now) == identity => {
            std::fs::remove_file(path)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The socket this process bound.
struct BoundSocket {
    path: PathBuf,
    identity: FileIdentity,
}

impl BoundSocket {
    /// Unlinks the socket path at exit, under the path's lock, only if it
    /// still names this process's socket. Best effort: when the lock or the
    /// check fails the file is left in place, which a later start treats as
    /// stale.
    async fn remove(self) {
        match lock_socket_path(&self.path).await {
            Ok(_lock) => {
                if let Err(error) = remove_if_same(&self.path, self.identity) {
                    eprintln!(
                        "provider helper could not remove {}: {error}",
                        self.path.display()
                    );
                }
            }
            Err(error) => eprintln!(
                "provider helper left {} in place: {error:#}",
                self.path.display()
            ),
        }
    }
}

/// Opens the store. With a model directory, every pinned model file must be
/// there and byte-identical, or the helper refuses to start: it never
/// downloads a model and never silently drops to lexical only.
fn open_store(data_dir: &Path, model: ModelOptions) -> Result<ProviderStore> {
    let anyhow = |error: ProviderError| anyhow::anyhow!("{error}");
    let Some(model_dir) = model.model_dir else {
        return ProviderStore::open(data_dir).map_err(anyhow);
    };
    #[cfg(feature = "semantic-onnx")]
    {
        // Queries embed a few words; a small thread count keeps them off the
        // cores the background worker is using.
        let query = kwiry_core::load_pinned_embedder(&model_dir, Some(2))
            .map_err(anyhow)
            .context("semantic search refused")?;
        // Loaded now, and again if the background worker crashes.
        let index =
            Box::new(move || kwiry_core::load_pinned_embedder(&model_dir, model.embed_threads));
        ProviderStore::open_with_semantic(data_dir, query, index)
            .map_err(anyhow)
            .context("semantic search refused")
    }
    #[cfg(not(feature = "semantic-onnx"))]
    {
        let _ = (model_dir, model.embed_threads, data_dir);
        bail!("--model-dir needs a build with the semantic-onnx feature")
    }
}

/// Binds the socket with mode 0600, in a directory that only the current user
/// can write to. Under the path's lock, an existing socket file is probed: one
/// that accepts a connection is in use and refused, one that refuses it is
/// stale and replaced, and an ambiguous answer is refused. Any other file is
/// refused.
async fn bind_socket(socket: &Path) -> Result<(UnixListener, BoundSocket)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let parent = socket
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("socket path must name a file inside a directory")?;
    let metadata = std::fs::metadata(parent)
        .with_context(|| format!("socket directory {} is not usable", parent.display()))?;
    if !metadata.is_dir() || metadata.uid() != own_uid() || metadata.mode() & 0o022 != 0 {
        bail!(
            "socket directory {} must be a directory owned by this user and not group- or world-writable",
            parent.display()
        );
    }
    let _lock = lock_socket_path(socket).await?;
    match std::fs::symlink_metadata(socket) {
        Ok(existing) if existing.file_type().is_socket() => match probe(socket).await? {
            Probe::Live => bail!(
                "socket {} is in use by a running process; refusing to take it over",
                socket.display()
            ),
            Probe::Gone => {}
            Probe::Stale => match std::fs::symlink_metadata(socket) {
                // Unlink only the file that was probed.
                Ok(now)
                    if now.file_type().is_socket()
                        && FileIdentity::of(&now) == FileIdentity::of(&existing) =>
                {
                    std::fs::remove_file(socket)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => bail!(
                    "socket {} changed while it was checked; refusing to replace it",
                    socket.display()
                ),
                Err(error) => return Err(error.into()),
            },
        },
        Ok(_) => bail!("{} exists and is not a socket", socket.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // SAFETY: umask only swaps the process file-mode mask; restored below.
    let previous = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(socket);
    // SAFETY: as above.
    unsafe { libc::umask(previous) };
    let listener = bound.with_context(|| format!("failed to bind {}", socket.display()))?;
    let identity = FileIdentity::of(&std::fs::symlink_metadata(socket)?);
    if let Err(error) = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = remove_if_same(socket, identity);
        return Err(error.into());
    }
    let bound = BoundSocket {
        path: socket.to_owned(),
        identity,
    };
    Ok((listener, bound))
}

fn own_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

pub(crate) fn router(store: Store) -> Router {
    Router::new()
        .route(wire::ROUTE_HELLO, get(hello))
        .route(wire::ROUTE_QUERY, post(query))
        .route(wire::ROUTE_PARTITION, axum::routing::delete(retire))
        .route(wire::ROUTE_BEGIN, post(begin))
        .route(wire::ROUTE_ITEM, put(put_item).delete(delete_item))
        .route(wire::ROUTE_CHECKPOINT, post(checkpoint))
        .route(wire::ROUTE_COMMIT, post(commit))
        .route(wire::ROUTE_STATUS, get(status))
        .fallback(|| async { refuse(ProviderErrorCode::NotFound) })
        .method_not_allowed_fallback(|| async {
            failure(StatusCode::METHOD_NOT_ALLOWED, wire::METHOD_NOT_ALLOWED)
        })
        .layer(DefaultBodyLimit::max(wire::MAX_JSON_BODY_BYTES))
        .layer(middleware::from_fn(contract_envelope))
        .with_state(store)
}

/// Adapter rules around every exchange: same-user peers only, the profile
/// header both ways, and contract-shaped bodies for errors raised outside the
/// handlers (extractor rejections, body limits).
async fn contract_envelope(request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<PeerUid>>()
        .map(|info| info.0.0);
    let mut response = if peer.is_some_and(|uid| uid != Some(own_uid())) {
        failure(StatusCode::FORBIDDEN, wire::FORBIDDEN)
    } else if request
        .headers()
        .get(wire::PROFILE_HEADER)
        .is_none_or(|value| value != wire::PROFILE)
    {
        refuse(ProviderErrorCode::BadRequest)
    } else {
        let response = next.run(request).await;
        let is_json = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
        if is_json || response.status().is_success() {
            response
        } else {
            match response.status() {
                StatusCode::NOT_FOUND => refuse(ProviderErrorCode::NotFound),
                StatusCode::METHOD_NOT_ALLOWED => {
                    failure(StatusCode::METHOD_NOT_ALLOWED, wire::METHOD_NOT_ALLOWED)
                }
                StatusCode::PAYLOAD_TOO_LARGE => refuse(ProviderErrorCode::TooLarge),
                status if status.is_server_error() => refuse(ProviderErrorCode::Internal),
                _ => refuse(ProviderErrorCode::BadRequest),
            }
        }
    };
    response.headers_mut().insert(
        wire::PROFILE_HEADER,
        HeaderValue::from_static(wire::PROFILE),
    );
    response
}

fn failure(status: StatusCode, code: &str) -> Response {
    let mut response = (status, axum::Json(wire::error_body(code))).into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

/// The contract-shaped reply for a store refusal.
fn refuse(code: ProviderErrorCode) -> Response {
    let (status, token) = wire::refusal(code);
    failure(status, token)
}

struct WireError(Box<Response>);

impl WireError {
    fn from_response(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<ProviderError> for WireError {
    fn from(error: ProviderError) -> Self {
        if error.code == ProviderErrorCode::Internal {
            eprintln!("provider helper internal error: {}", error.detail);
        }
        Self::from_response(refuse(error.code))
    }
}

impl IntoResponse for WireError {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn bad_request() -> WireError {
    WireError::from_response(refuse(ProviderErrorCode::BadRequest))
}

type WireResult = std::result::Result<Response, WireError>;

/// Runs blocking store work off the executor and renders its JSON reply.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::result::Result<T, ProviderError> + Send + 'static,
    render: impl FnOnce(T) -> Value,
) -> WireResult {
    let value = tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| WireError::from_response(refuse(ProviderErrorCode::Internal)))??;
    Ok(axum::Json(render(value)).into_response())
}

fn empty<T>(_: T) -> Value {
    json!({})
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> std::result::Result<T, WireError> {
    serde_json::from_slice(body).map_err(|_| bad_request())
}

async fn hello(State(store): State<Store>) -> Response {
    axum::Json(wire::hello(store.semantic_enabled())).into_response()
}

async fn begin(
    State(store): State<Store>,
    UrlPath(partition): UrlPath<String>,
    body: Bytes,
) -> WireResult {
    let wire::BeginBody { epoch, mode } = parse(&body)?;
    let mode = wire::feed_mode(&mode).ok_or_else(bad_request)?;
    blocking(move || store.begin(&partition, epoch, mode), empty).await
}

async fn put_item(
    State(store): State<Store>,
    UrlPath((partition, id)): UrlPath<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> WireResult {
    let max = PROVIDER_MAX_ITEM_BYTES;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let too_large = |store: Store, partition: String, id: String| async move {
        // Counted as excluded, never silently dropped (§2.3 size caps). With
        // no open feed there is nothing to count it in: the refusal is the
        // same `no_open_feed` any other put gets.
        let recorded =
            tokio::task::spawn_blocking(move || store.exclude_over_transport_cap(&partition, &id))
                .await;
        match recorded {
            Ok(Ok(())) => WireError::from_response(refuse(ProviderErrorCode::TooLarge)),
            Ok(Err(error)) => WireError::from(error),
            Err(_) => WireError::from_response(refuse(ProviderErrorCode::Internal)),
        }
    };
    if declared.is_some_and(|length| length > max) {
        return Err(too_large(store, partition, id).await);
    }
    let version = text_header(&headers, wire::HEADER_ITEM_VERSION)?;
    let path =
        percent_decode(&text_header(&headers, wire::HEADER_ITEM_PATH)?).ok_or_else(bad_request)?;
    // Reads at most the cap; a longer stream stops there without being drained.
    let bytes = match to_bytes(body, max as usize).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let over_limit = std::error::Error::source(&error)
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>());
            return Err(if over_limit {
                too_large(store, partition, id).await
            } else {
                bad_request()
            });
        }
    };
    blocking(
        move || store.put(&partition, &id, &version, &path, &bytes),
        empty,
    )
    .await
}

async fn delete_item(
    State(store): State<Store>,
    UrlPath((partition, id)): UrlPath<(String, String)>,
) -> WireResult {
    blocking(move || store.delete(&partition, &id), empty).await
}

async fn checkpoint(
    State(store): State<Store>,
    UrlPath(partition): UrlPath<String>,
    body: Bytes,
) -> WireResult {
    let wire::CheckpointBody { n } = parse(&body)?;
    blocking(move || store.checkpoint(&partition, n), empty).await
}

async fn commit(
    State(store): State<Store>,
    UrlPath(partition): UrlPath<String>,
    body: Bytes,
) -> WireResult {
    if !body.is_empty() {
        let wire::CommitBody {} = parse(&body)?;
    }
    blocking(move || store.commit(&partition), wire::commit_reply).await
}

async fn retire(State(store): State<Store>, UrlPath(partition): UrlPath<String>) -> WireResult {
    blocking(move || store.retire(&partition), empty).await
}

async fn status(State(store): State<Store>, UrlPath(partition): UrlPath<String>) -> WireResult {
    blocking(
        move || store.status(&partition),
        |status| wire::status_reply(&status),
    )
    .await
}

async fn query(State(store): State<Store>, body: Bytes) -> WireResult {
    let wire::QueryBody {
        partitions,
        q,
        terms,
        limit,
        deadline_ms,
    } = parse(&body)?;
    let offered = wire::retrieval(store.semantic_enabled());
    let requested = q.mode.as_deref().unwrap_or(wire::LEXICAL);
    let Some(mode) = wire::search_mode(requested).filter(|_| offered.contains(&requested)) else {
        // Never a silent switch to another kind of search.
        return Err(WireError::from_response(refuse(
            ProviderErrorCode::ModeUnavailable,
        )));
    };
    let terms = match terms {
        None => None,
        Some(wire::Terms::List(list)) => Some(list),
        Some(wire::Terms::Named(named)) => {
            if named.matcher != PROVIDER_MATCHER {
                return Err(WireError::from_response(failure(
                    StatusCode::BAD_REQUEST,
                    wire::MATCHER_UNAVAILABLE,
                )));
            }
            Some(named.list)
        }
    }
    // An empty list carries no terms: derive them from the text.
    .filter(|list| !list.is_empty());
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let budget_ms = match deadline_ms {
        Some(deadline) => deadline.saturating_sub(now_ms).min(wire::MAX_DEADLINE_MS),
        None => wire::DEFAULT_DEADLINE_MS,
    };
    if budget_ms == 0 {
        return Err(WireError::from_response(refuse(
            ProviderErrorCode::Unavailable,
        )));
    }
    let text = q.text;
    let search = blocking(
        move || {
            store.ask(&ProviderQuery {
                partitions: &partitions,
                text: &text,
                mode,
                terms: terms.as_deref(),
                limit,
            })
        },
        |outcome| wire::query_reply(&outcome),
    );
    match tokio::time::timeout(Duration::from_millis(budget_ms), search).await {
        Ok(result) => result,
        // Past the deadline the host has stopped waiting; the search thread
        // finishes on its own and its answer is dropped.
        Err(_) => Err(WireError::from_response(refuse(
            ProviderErrorCode::Unavailable,
        ))),
    }
}

fn text_header(headers: &HeaderMap, name: &'static str) -> std::result::Result<String, WireError> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(bad_request)
}

/// Decodes `%XX` escapes; any other byte passes through. Refuses a malformed
/// escape or a result that is not UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use kwiry_core::{
        ProviderAsOf, ProviderCoverage, ProviderKind, ProviderKindStatus, ProviderMode,
        ProviderQueryOutcome, ProviderReference, ProviderState, ProviderStatus,
    };
    use serde_json::json;

    use super::{percent_decode, wire};

    #[test]
    fn hybrid_reply_states_each_partition_per_kind() {
        let entry = |kind, state, as_of| ProviderCoverage {
            partition: "p".to_owned(),
            kind,
            state,
            as_of,
        };
        let as_of = Some(ProviderAsOf { epoch: 1, n: 2 });
        let older = Some(ProviderAsOf { epoch: 1, n: 1 });
        let reply = wire::query_reply(&ProviderQueryOutcome {
            mode: ProviderMode::Hybrid,
            coverage: vec![
                entry(ProviderKind::Lexical, ProviderState::Ready, as_of),
                entry(ProviderKind::Semantic, ProviderState::Building, older),
            ],
            refs: vec![ProviderReference {
                partition: "p".to_owned(),
                id: "a".to_owned(),
                version: "v".to_owned(),
            }],
        });
        assert_eq!(
            reply,
            json!({"mode": "hybrid", "refs": [{"partition": "p", "id": "a", "version": "v"}], "coverage": [
                {"partition": "p", "mode": "lexical", "state": "ready", "asOf": {"epoch": 1, "n": 2}},
                {"partition": "p", "mode": "semantic", "state": "building", "asOf": {"epoch": 1, "n": 1}},
            ]})
        );
    }

    #[test]
    fn status_reply_names_the_semantic_kind_only_with_a_model() {
        let mut status = ProviderStatus {
            state: ProviderState::Ready,
            as_of: Some(ProviderAsOf { epoch: 1, n: 2 }),
            notes: 3,
            excluded: Default::default(),
            partial: Default::default(),
            index_bytes: 10,
            semantic: None,
        };
        let lexical_only = wire::status_reply(&status);
        assert!(lexical_only.get("semantic").is_none());
        assert_eq!(lexical_only["asOf"], json!({"epoch": 1, "n": 2}));
        status.semantic = Some(ProviderKindStatus {
            state: ProviderState::Building,
            as_of: None,
            pending_notes: 3,
        });
        assert_eq!(
            wire::status_reply(&status)["semantic"],
            json!({"state": "building", "asOf": null, "pendingNotes": 3})
        );
    }

    #[test]
    fn terms_accept_the_v1_list_and_the_v2_named_form() {
        let parse =
            |body: serde_json::Value| -> wire::QueryBody { serde_json::from_value(body).unwrap() };
        let v1 =
            parse(json!({"partitions": ["p"], "q": {"text": "a"}, "terms": ["a"], "limit": 1}));
        assert!(matches!(v1.terms, Some(wire::Terms::List(list)) if list == ["a"]));
        let v2 = parse(json!({"partitions": ["p"], "q": {"text": "a"},
            "terms": {"matcher": "current-body-words-v1", "list": ["a"]}, "limit": 1}));
        assert!(matches!(v2.terms, Some(wire::Terms::Named(named)) if named.list == ["a"]));
        assert!(
            serde_json::from_value::<wire::QueryBody>(
                json!({"partitions": ["p"], "q": {"text": "a"},
                "terms": {"matcher": "x", "list": [], "extra": 1}, "limit": 1})
            )
            .is_err()
        );
        assert_eq!(
            wire::hello(false)["capabilities"]["retrieval"],
            json!(["lexical"])
        );
        assert_eq!(
            wire::hello(true)["capabilities"]["retrieval"],
            json!(["lexical", "semantic", "hybrid"])
        );
        assert_eq!(
            wire::hello(true)["capabilities"]["matchers"],
            json!(["current-body-words-v1"])
        );
    }

    #[test]
    fn percent_decode_handles_utf8_and_refuses_bad_escapes() {
        assert_eq!(
            percent_decode("Areas/caf%C3%A9%20notes.md").as_deref(),
            Some("Areas/café notes.md")
        );
        assert_eq!(percent_decode("a%2"), None);
        assert_eq!(percent_decode("a%zz"), None);
        assert_eq!(percent_decode("%FF"), None);
    }

    const STARTUP_CHILD_DIR: &str = "KWIRY_PROVIDER_HELPER_STARTUP_CHILD";

    struct FakeEmbedder {
        profile: kwiry_core::EmbeddingProfile,
        gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    }

    impl FakeEmbedder {
        fn new(gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>) -> Self {
            Self {
                profile: kwiry_core::EmbeddingProfile {
                    schema_version: 1,
                    model_id: "fake-test".to_owned(),
                    artifact: "fake".to_owned(),
                    precision: "f32".to_owned(),
                    dimensions: 4,
                    max_tokens: 128,
                    query_prefix: String::new(),
                    passage_prefix: String::new(),
                    pooling: "mean".to_owned(),
                    normalized: true,
                    runtime: "fake".to_owned(),
                },
                gate,
            }
        }
    }

    impl kwiry_core::Embedder for FakeEmbedder {
        fn profile(&self) -> &kwiry_core::EmbeddingProfile {
            &self.profile
        }

        fn embed_passages(&mut self, texts: &[String]) -> kwiry_core::Result<Vec<Vec<f32>>> {
            if let Some((entered, resume)) = self.gate.take() {
                let _ = entered.send(());
                let _ = resume.recv();
            }
            Ok(vec![vec![1.0, 0.0, 0.0, 0.0]; texts.len()])
        }

        fn embed_query(&mut self, _text: &str) -> kwiry_core::Result<Vec<f32>> {
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
    }

    fn has_embedding_attempts(dir: &std::path::Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if has_embedding_attempts(&path) {
                    return true;
                }
            } else if path
                .file_name()
                .is_some_and(|name| name == "embedding-attempts")
            {
                return true;
            }
        }
        false
    }

    #[test]
    #[ignore = "child process of repeated_sigterm_during_startup_does_not_disable_semantic"]
    fn startup_sigterm_child() {
        let Some(root) = std::env::var_os(STARTUP_CHILD_DIR) else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (_resume_tx, resume_rx) = std::sync::mpsc::channel();
        let mut first = Some(FakeEmbedder::new(Some((entered_tx, resume_rx))));
        let store = kwiry_core::ProviderStore::open_with_semantic(
            &root.join("data"),
            Box::new(FakeEmbedder::new(None)),
            Box::new(move || {
                Ok(Box::new(
                    first.take().unwrap_or_else(|| FakeEmbedder::new(None)),
                ))
            }),
        )
        .unwrap();
        let ready = root.join("ready");
        let sent = root.join("sent");
        *super::AFTER_RESUME.lock().unwrap() = Some(Box::new(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("embedding worker started");
            std::fs::write(&ready, b"").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !sent.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "parent never sent SIGTERM"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(super::serve_store(store, &root.join("run/provider.sock")))
            .unwrap();
    }

    /// Repeated SIGTERM during start-up, after the socket is bound and
    /// embedding has started but before `axum::serve` begins, must exit
    /// cleanly, clear the embedding attempt marker, and never disable
    /// semantic search for the generation.
    #[test]
    fn repeated_sigterm_during_startup_does_not_disable_semantic() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();

        {
            let store = kwiry_core::ProviderStore::open(&data).unwrap();
            store
                .begin("p", 1, kwiry_core::ProviderFeedMode::Full)
                .unwrap();
            let body = b"quokka habitat\n";
            store
                .put("p", "a", &kwiry_core::hex_sha256(body), "a.md", body)
                .unwrap();
            store.checkpoint("p", 1).unwrap();
            store.commit("p").unwrap();
        }

        for round in 0..4 {
            let ready = root.path().join("ready");
            let sent = root.path().join("sent");
            let _ = std::fs::remove_file(&ready);
            let _ = std::fs::remove_file(&sent);

            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "provider_helper::tests::startup_sigterm_child",
                ])
                .env(STARTUP_CHILD_DIR, root.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !ready.exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "round {round}: child exited before embedding started"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "round {round}: child never reached startup embedding window"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            // SAFETY: kill only signals our own child process.
            assert_eq!(
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
                0
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::fs::write(&sent, b"").unwrap();

            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "round {round}: child did not exit after SIGTERM"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            assert!(
                status.success(),
                "round {round}: startup SIGTERM killed child uncleanly: {status}"
            );
            assert!(
                !has_embedding_attempts(&data),
                "round {round}: startup SIGTERM left embedding-attempts behind"
            );
            assert!(
                !run.join("provider.sock").exists(),
                "round {round}: startup SIGTERM left socket behind"
            );
        }

        // Semantic search for this generation must still work after 4 startup stops.
        let store = kwiry_core::ProviderStore::open_with_semantic(
            &data,
            Box::new(FakeEmbedder::new(None)),
            Box::new(|| Ok(Box::new(FakeEmbedder::new(None)))),
        )
        .unwrap();
        store.resume_embedding();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let semantic = store.status("p").unwrap().semantic.unwrap();
            if semantic.state == ProviderState::Ready {
                assert_eq!(semantic.pending_notes, 0);
                break;
            }
            assert_ne!(
                semantic.state,
                ProviderState::Unavailable,
                "repeated startup SIGTERM disabled semantic search"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "semantic did not finish embedding: {semantic:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        store.close();
    }
}
