mod auth;
mod capability;
mod checkroom;
mod engine;
mod holdings;
mod logging;
#[cfg(unix)]
mod provider_helper;
mod replay;
mod runtime;
mod server;
mod service;
pub mod setup;
mod watcher;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use kwiry_core::{
    DaemonState, DataRoot, HostProfile, IndexFreshnessBasis, LexicalSearchRequest, Paths,
    acquire_setup_lock, build_index, load_config, load_config_for_paths, register_vault,
    search_index, update_config,
};
use serde::Serialize;

#[cfg(windows)]
use crate::service::ProcessCommandRunner;
use crate::service::{ServiceManager, ServiceManagerKind, ServiceSpec, ServiceStatus};
use crate::setup::{
    ActionDisposition, HttpReadinessProbe, NoPrompt, Prompt, ServiceInstallSpec,
    SetupDaemonSnapshot, SetupErrorCode, SetupExecutor, SetupPlan, SetupRequest,
    SetupServiceManager, SetupServiceState, SetupSnapshot, StdioPrompt, plan_setup,
    resolve_setup_input,
};

#[derive(Debug, Parser)]
#[command(name = "kwiry", version, about = "Knowledge workspace search")]
struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[arg(long, global = true, value_name = "DIRECTORY")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Configure a tree and install the per-user daemon service.
    Setup(SetupArgs),
    /// Manage the per-user daemon service.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Manage registered trees.
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },
    /// Inspect or change daemon configuration without editing files.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Rebuild the disposable lexical index from registered files.
    Index,
    /// Run the long-lived HTTP search daemon and filesystem reconciler.
    Serve {
        #[arg(long, value_name = "ADDRESS")]
        bind: Option<String>,
        /// Load the local embedding model and serve semantic/hybrid modes.
        /// Downloads the model on first use; embeddings backfill at boot.
        #[arg(long)]
        semantic: bool,
    },
    /// Operate the resource-lifecycle holder configured in `[holder]`.
    Holder {
        #[command(subcommand)]
        command: holdings::cli::HolderCommand,
    },
    /// Check, without serving, that this host and config can run the
    /// governed profile. Read-only apart from a removed write probe in the
    /// data directory; no network access. Exits 0 only if every check passes.
    Selfcheck {
        /// Print the human lines on stderr and one JSON summary on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Check, offline and read-only, whether a room directory would receive
    /// its publication label, and which files prevent it. Exits 0 if it
    /// would, 1 if not, 2 on a usage or setup error.
    Checkroom(CheckroomArgs),
    /// EXPERIMENTAL (trial): serve the push-fed search provider contract on a
    /// local Unix socket. Desktop, non-governed, no TCP listener, no network,
    /// no workspace reads; indexes only what a host sends. Requires
    /// `--data-dir`, which holds disposable indexes and is cleared at start.
    /// See docs/provider-helper-trial.md.
    #[cfg(unix)]
    ProviderHelper {
        /// Socket file to create (mode 0600). Its directory must be owned by
        /// this user and not group- or world-writable.
        #[arg(long, value_name = "PATH")]
        socket: PathBuf,
        /// Directory holding the pinned embedding model files (see
        /// docs/provider-helper-trial.md). With it, `semantic` and `hybrid`
        /// are offered; a missing or different file refuses to start. The
        /// model is never downloaded.
        #[arg(long, value_name = "DIR")]
        model_dir: Option<PathBuf>,
        /// ONNX threads for background embedding (default: all CPUs).
        #[arg(long, value_name = "N", requires = "model_dir")]
        embed_threads: Option<usize>,
    },
    /// Search the lexical index.
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, value_name = "VAULT_ID")]
        vault: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct SetupArgs {
    #[arg(value_name = "TREE")]
    tree: Option<PathBuf>,
    #[arg(long, value_name = "VAULT_ID")]
    id: Option<String>,
    #[arg(long, conflicts_with = "no_semantic")]
    semantic: bool,
    #[arg(long, conflicts_with = "semantic")]
    no_semantic: bool,
    /// Accept the final setup plan without prompting.
    #[arg(long)]
    yes: bool,
    /// Print the setup plan without changing files or services.
    #[arg(long)]
    dry_run: bool,
    /// Emit one versioned JSON document on stdout.
    #[arg(long)]
    json: bool,
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
}

#[derive(Debug, Args)]
struct CheckroomArgs {
    /// The room directory to check.
    #[arg(value_name = "DIRECTORY")]
    room: PathBuf,
    /// Check the room as if this registration in `--config` pointed at it:
    /// other registered rooms and Kwiry state are then checked for overlap.
    #[arg(long, value_name = "VAULT_ID")]
    vault: Option<String>,
    /// Print one JSON object on stdout instead of human lines.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    Install(ServiceMutationArgs),
    Start(ServiceMutationArgs),
    Stop(ServiceMutationArgs),
    Restart(ServiceMutationArgs),
    Status {
        #[arg(long)]
        json: bool,
    },
    Uninstall(ServiceMutationArgs),
}

#[derive(Debug, Args)]
struct ServiceMutationArgs {
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum VaultCommand {
    /// Register a Markdown/text tree.
    Add {
        #[arg(long)]
        id: String,
        #[arg(long, value_name = "DIRECTORY")]
        path: PathBuf,
        #[arg(long)]
        room: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the effective validated configuration.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Set reconciliation freshness-basis options. A running daemon applies
    /// them on its next reconcile pass without a restart.
    SetIndexing {
        /// Evidence basis: strict-hash reads every source each pass;
        /// metadata-audit reuses settled unchanged sources and audits.
        #[arg(long, value_enum)]
        basis: Option<BasisArg>,
        /// Rolling-audit source budget per pass (1-256).
        #[arg(long, value_name = "COUNT")]
        audit_sources: Option<usize>,
        /// Rolling-audit byte budget per pass.
        #[arg(long, value_name = "BYTES")]
        audit_bytes: Option<u64>,
        /// Sources modified within this window are always re-read.
        #[arg(long, value_name = "MILLISECONDS")]
        racy_window_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BasisArg {
    StrictHash,
    MetadataAudit,
}

impl From<BasisArg> for IndexFreshnessBasis {
    fn from(value: BasisArg) -> Self {
        match value {
            BasisArg::StrictHash => Self::StrictHash,
            BasisArg::MetadataAudit => Self::MetadataAudit,
        }
    }
}

#[derive(Debug, Serialize)]
struct ServiceReport {
    schema_version: u32,
    command: &'static str,
    ok: bool,
    dry_run: bool,
    manager: &'static str,
    status: ServiceStatusReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ServiceStatusReport {
    installed: bool,
    enabled: bool,
    running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

impl From<ServiceStatus> for ServiceStatusReport {
    fn from(status: ServiceStatus) -> Self {
        Self {
            installed: status.installed,
            enabled: status.enabled,
            running: status.running,
            detail: status.detail,
        }
    }
}

struct SetupServiceAdapter<'a> {
    manager: &'a dyn ServiceManager,
    executable: PathBuf,
}

impl SetupServiceManager for SetupServiceAdapter<'_> {
    fn install(&mut self, spec: &ServiceInstallSpec) -> Result<(), SetupErrorCode> {
        let spec = ServiceSpec::new(
            self.executable.clone(),
            spec.config_path.clone(),
            spec.data_dir.clone(),
        )
        .map_err(|_| SetupErrorCode::ServiceInstallFailed)?;
        self.manager
            .install(&spec)
            .map_err(|_| SetupErrorCode::ServiceInstallFailed)
    }

    fn start(&mut self) -> Result<(), SetupErrorCode> {
        self.manager
            .start()
            .map_err(|_| SetupErrorCode::ServiceStartFailed)
    }

    fn restart(&mut self) -> Result<(), SetupErrorCode> {
        self.manager
            .restart()
            .map_err(|_| SetupErrorCode::ServiceRestartFailed)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = match cli.command {
        Command::Checkroom(args) => {
            std::process::exit(checkroom::run(cli.config, cli.data_dir, &args))
        }
        #[cfg(unix)]
        Command::ProviderHelper {
            socket,
            model_dir,
            embed_threads,
        } => {
            // Independent of the daemon's config and data root on purpose.
            let data_dir = cli
                .data_dir
                .ok_or_else(|| anyhow!("provider-helper requires --data-dir"))?;
            return provider_helper::run(
                socket,
                data_dir,
                provider_helper::ModelOptions {
                    model_dir,
                    embed_threads,
                },
            )
            .await;
        }
        command => command,
    };
    let paths = Paths::resolve(cli.config, cli.data_dir)?;

    match command {
        Command::Setup(args) => {
            require_desktop_profile(&paths)?;
            run_setup(&paths, args)?;
        }
        Command::Service { command } => {
            require_desktop_profile(&paths)?;
            run_service(&paths, command)?;
        }
        Command::Vault {
            command: VaultCommand::Add { id, path, room },
        } => {
            if private_cli(&paths)? {
                register_vault(&paths, id, path, room)
                    .map_err(|_| anyhow!("registration_failed"))?;
                println!("room registered");
                return Ok(());
            }
            let registration = register_vault(&paths, id, path, room)?;
            println!(
                "Registered vault '{}' at {}",
                registration.id,
                registration.path.display()
            );
        }
        Command::Config { command } => run_config(&paths, command)?,
        Command::Index => {
            let config = load_config_for_paths(&paths).with_context(|| {
                format!(
                    "failed to load configuration from {}",
                    paths.config.display()
                )
            })?;
            if config.server.profile_required {
                private_panic_hook();
                build_index(&config, &paths.data_dir).map_err(|_| anyhow!("index_failed"))?;
                println!("generation published; rooms={}", config.vaults.len());
                return Ok(());
            }
            let stats = build_index(&config, &paths.data_dir)?;
            for warning in &stats.warnings {
                eprintln!("warning: {}: {}", warning.path.display(), warning.message);
            }
            let ignore_note = if stats.ignore_rules_vaults.is_empty() {
                ""
            } else {
                "; ignore rules active"
            };
            println!(
                "Indexed {} documents into {} chunks at {} ({} warnings{})",
                stats.documents,
                stats.chunks,
                paths.data_dir.display(),
                stats.warnings.len(),
                ignore_note,
            );
        }
        Command::Serve { bind, semantic } => server::serve(paths, bind, semantic).await?,
        Command::Holder { command } => {
            tokio::task::spawn_blocking(move || holdings::cli::run(&paths, command))
                .await
                .context("holder command failed")??;
        }
        Command::Checkroom(_) => unreachable!("checkroom returns before path resolution"),
        #[cfg(unix)]
        Command::ProviderHelper { .. } => {
            unreachable!("provider-helper returns before path resolution")
        }
        Command::Selfcheck { json } => {
            if !run_selfcheck(&paths, json) {
                std::process::exit(1);
            }
        }
        Command::Search {
            query,
            limit,
            vault,
            json,
        } => {
            if private_cli(&paths)? {
                bail!("profile_required");
            }
            let hits = search_index(
                &paths.data_dir,
                &LexicalSearchRequest {
                    query,
                    limit,
                    vault_id: vault,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else if hits.is_empty() {
                println!("No results.");
            } else {
                for (index, hit) in hits.iter().enumerate() {
                    let heading = if hit.heading_path.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", hit.heading_path.join(" > "))
                    };
                    println!(
                        "{}. [{:.4}] {}:{}{}\n   {}",
                        index + 1,
                        hit.score,
                        hit.vault_id,
                        hit.path,
                        heading,
                        hit.excerpt.replace('\n', " ")
                    );
                }
            }
        }
    }

    Ok(())
}

fn run_config(paths: &Paths, command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Show { json } => {
            let config = load_config_for_paths(paths)?;
            if config.server.profile_required {
                println!("profile required; rooms={}", config.vaults.len());
            } else if json {
                println!("{}", serde_json::to_string_pretty(&config)?);
            } else {
                print!("{}", toml::to_string_pretty(&config)?);
            }
        }
        ConfigCommand::SetIndexing {
            basis,
            audit_sources,
            audit_bytes,
            racy_window_ms,
        } => {
            if basis.is_none()
                && audit_sources.is_none()
                && audit_bytes.is_none()
                && racy_window_ms.is_none()
            {
                bail!(
                    "nothing to change; pass --basis, --audit-sources, --audit-bytes, or --racy-window-ms"
                );
            }
            let private = private_cli(paths)?;
            let indexing = update_config(&paths.config, |config| {
                if let Some(basis) = basis {
                    config.indexing.basis = basis.into();
                }
                if let Some(value) = audit_sources {
                    config.indexing.audit_sources_per_pass = value;
                }
                if let Some(value) = audit_bytes {
                    config.indexing.audit_bytes_per_pass = value;
                }
                if let Some(value) = racy_window_ms {
                    config.indexing.racy_window_millis = value;
                }
                Ok(config.indexing.clone())
            });
            if private {
                indexing.map_err(|_| anyhow!("config_update_failed"))?;
                println!("indexing configured");
                return Ok(());
            }
            let indexing = indexing?;
            println!(
                "Indexing configured: basis={}, audit {} sources / {} bytes per pass, racy window {} ms. A running daemon applies this on its next reconcile.",
                match indexing.basis {
                    IndexFreshnessBasis::StrictHash => "strict_hash",
                    IndexFreshnessBasis::MetadataAudit => "metadata_audit",
                    IndexFreshnessBasis::ProducerManifest => "producer_manifest",
                },
                indexing.audit_sources_per_pass,
                indexing.audit_bytes_per_pass,
                indexing.racy_window_millis
            );
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SelfcheckReport<'a> {
    schema_version: u32,
    ok: bool,
    checks: &'a [kwiry_core::HostCheck],
    engine: engine::Engine,
}

/// Core checks, then the signing key set (parsed by the verifier startup
/// uses, without opening replay state) and the build's room format. Returns
/// whether every check passed.
fn run_selfcheck(paths: &Paths, json: bool) -> bool {
    // Same rule as the private service: no dependency panic text.
    private_panic_hook();
    let mut report = kwiry_core::governed_host_checks(paths);
    match report
        .config
        .as_ref()
        .map(|config| config.auth.openclast.as_ref())
    {
        None => report.skip("jwks_readable", "config did not parse"),
        Some(None) => report.push(
            "jwks_readable",
            Err("auth.openclast is not configured".into()),
        ),
        Some(Some(auth)) => report.push(
            "jwks_readable",
            capability::CapabilityVerifier::check_jwks(auth),
        ),
    }
    // A property of this build, required by profile-required startup.
    report.push(
        "room_format",
        if matches!(
            capability::ROOM_FORMAT,
            kwiry_core::OpenClastRoomFormat::Closed
        ) {
            Ok(())
        } else {
            Err("this build does not use the closed room-v1 format".into())
        },
    );
    let config = report.config.take();
    kwiry_core::redact_paths(&mut report, config.as_ref(), paths);
    let ok = report.passed();
    let mut lines = String::new();
    for check in &report.checks {
        let status = match check.status {
            kwiry_core::HostCheckStatus::Pass => "pass",
            kwiry_core::HostCheckStatus::Fail => "FAIL",
            kwiry_core::HostCheckStatus::Skipped => "skip",
        };
        match &check.detail {
            Some(detail) => lines.push_str(&format!("{status} {}: {detail}\n", check.name)),
            None => lines.push_str(&format!("{status} {}\n", check.name)),
        }
    }
    lines.push_str(if ok {
        "selfcheck: ok\n"
    } else {
        "selfcheck: failed\n"
    });
    if json {
        eprint!("{lines}");
        let summary = SelfcheckReport {
            schema_version: 1,
            ok,
            checks: &report.checks,
            engine: engine::engine(),
        };
        println!(
            "{}",
            serde_json::to_string(&summary).expect("selfcheck summary serializes")
        );
    } else {
        print!("{lines}");
    }
    ok
}

fn private_cli(paths: &Paths) -> Result<bool> {
    let private = load_config_for_paths(paths)?.server.profile_required;
    if private {
        private_panic_hook();
    }
    Ok(private)
}

fn private_panic_hook() {
    std::panic::set_hook(Box::new(|_| {
        eprintln!("kwiry: private service task failed")
    }));
}

fn require_desktop_profile(paths: &Paths) -> Result<()> {
    if load_config(&paths.config)?.server.profile != HostProfile::Desktop {
        bail!("setup and per-user service commands are unavailable for the openclast profile");
    }
    Ok(())
}

fn run_setup(paths: &Paths, args: SetupArgs) -> Result<()> {
    if !args.dry_run && ensure_native_lifecycle_supported().is_err() {
        return emit_setup_error(
            SetupErrorCode::UnsupportedEnvironment,
            args.json,
            args.dry_run,
        );
    }

    let manager = create_service_manager()?;
    let executable = std::env::current_exe().context("could not resolve the kwiry executable")?;
    let service_spec = ServiceSpec::new(
        executable.clone(),
        paths.config.clone(),
        paths.data_dir.clone(),
    )?;
    let snapshot = setup_snapshot(paths, manager.as_ref(), &service_spec, args.dry_run)
        .map_err(|code| anyhow!(code))?;
    let interactive = !args.json && io::stdin().is_terminal() && io::stderr().is_terminal();
    if !interactive && !args.dry_run && !args.yes {
        return emit_setup_error(SetupErrorCode::PromptRequired, args.json, args.dry_run);
    }

    let semantic = if args.semantic {
        Some(true)
    } else if args.no_semantic {
        Some(false)
    } else if interactive {
        None
    } else if snapshot.config_exists {
        Some(snapshot.config.semantic.enabled)
    } else {
        Some(true)
    };
    let request = SetupRequest {
        vault_path: args.tree,
        vault_id: args.id,
        room: None,
        semantic,
        dry_run: args.dry_run,
    };

    let resolved = if interactive {
        let mut prompt = StdioPrompt;
        resolve_setup_input(&request, &snapshot, &mut prompt)
    } else {
        resolve_setup_input(&request, &snapshot, &mut NoPrompt)
    };
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(code) => return emit_setup_error(code, args.json, args.dry_run),
    };
    let plan = match plan_setup(resolved, &snapshot, paths) {
        Ok(plan) => plan,
        Err(code) => return emit_setup_error(code, args.json, args.dry_run),
    };

    if interactive && !args.json {
        print_setup_plan(&plan);
        if !args.yes && !args.dry_run {
            let mut prompt = StdioPrompt;
            if !prompt
                .confirm("Apply this setup plan?", true)
                .map_err(|code| anyhow!(code))?
            {
                println!("Setup cancelled; no changes were made.");
                return Ok(());
            }
        }
    }

    if !args.json && !args.dry_run {
        for action in plan
            .actions
            .iter()
            .filter(|action| action.disposition == ActionDisposition::Apply)
        {
            eprintln!("setup: {}", action.reason);
        }
    }

    let mut service = SetupServiceAdapter {
        manager: manager.as_ref(),
        executable,
    };
    let timeout = Duration::from_secs(args.timeout.unwrap_or(if plan.input.semantic_enabled {
        900
    } else {
        60
    }));
    let mut readiness =
        HttpReadinessProbe::new(timeout, Duration::from_millis(250), Duration::from_secs(1));
    let report = SetupExecutor::new(paths, &mut service, &mut readiness).execute(&plan);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_setup_report(paths, &report);
    }
    if !report.ok {
        bail!("Kwiry setup did not complete");
    }
    Ok(())
}

fn setup_snapshot(
    paths: &Paths,
    manager: &dyn ServiceManager,
    spec: &ServiceSpec,
    allow_unknown_service: bool,
) -> Result<SetupSnapshot, SetupErrorCode> {
    let config_exists = paths.config.is_file();
    let config = load_config(&paths.config).map_err(|_| SetupErrorCode::ConfigUpdateFailed)?;
    let bootstrap_ready = config.auth.token_file.is_some() && paths.token_path(&config).is_file();
    let index_ready = DataRoot::new(&paths.data_dir)
        .active()
        .map(|active| active.is_some())
        .unwrap_or(false);
    let native = manager.status();
    let service = match &native {
        Ok(status) if !status.installed => SetupServiceState::NotInstalled,
        Ok(status) if status.running => SetupServiceState::Running,
        Ok(_) => SetupServiceState::Stopped,
        Err(_) if allow_unknown_service => SetupServiceState::Unknown,
        Err(_) => return Err(SetupErrorCode::ServiceInspectFailed),
    };
    let running = native.as_ref().is_ok_and(|status| status.running);
    let service_definition_current = if native.as_ref().is_ok_and(|status| status.installed) {
        match manager.definition_matches(spec) {
            Ok(matches) => matches,
            Err(_) if allow_unknown_service => false,
            Err(_) => return Err(SetupErrorCode::ServiceInspectFailed),
        }
    } else {
        false
    };
    Ok(SetupSnapshot {
        config_exists,
        daemon: SetupDaemonSnapshot {
            reachable: running,
            state: running.then_some(DaemonState::Ready),
            semantic_ready: running && config.semantic.enabled,
        },
        config,
        bootstrap_ready,
        index_ready,
        service,
        service_definition_current,
    })
}

fn emit_setup_error(code: SetupErrorCode, json: bool, dry_run: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema_version": 1,
                "ok": false,
                "dry_run": dry_run,
                "issues": [{ "code": code, "message": code.message() }]
            }))?
        );
    }
    Err(anyhow!(code))
}

fn print_setup_plan(plan: &SetupPlan) {
    println!("\nSetup plan for '{}':", plan.input.vault.id);
    println!("  Tree: {}", plan.input.vault.path.display());
    println!(
        "  Semantic search: {}",
        if plan.input.semantic_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    for action in &plan.actions {
        let marker = match action.disposition {
            ActionDisposition::Apply => "will",
            ActionDisposition::AlreadySatisfied => "ready",
            ActionDisposition::Skipped => "skip",
        };
        println!("  - {marker}: {}", action.reason);
    }
    println!();
}

fn print_setup_report(paths: &Paths, report: &crate::setup::SetupReport) {
    if report.dry_run {
        println!("Dry run complete; no changes were made.");
    } else if report.ok {
        println!("Kwiry setup complete.");
    } else {
        println!("Kwiry setup stopped before readiness.");
    }
    println!(
        "Tree: {} ({})",
        report.vault_path.display(),
        report.vault_id
    );
    println!(
        "Semantic search: {}",
        if report.semantic_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    if let Some(connection) = &report.connection {
        println!("Daemon: {}", connection.url);
    }
    println!(
        "Connection descriptor: {}",
        paths.connection_path().display()
    );
    println!("Logs: {}", paths.logs_dir().display());
    for issue in &report.issues {
        eprintln!("setup error: {}", issue.message);
    }
}

fn run_service(paths: &Paths, command: ServiceCommand) -> Result<()> {
    let manager = create_service_manager()?;
    match command {
        ServiceCommand::Status { json } => {
            let status = manager.status()?;
            emit_service_report("status", false, json, manager.kind(), status, None)
        }
        ServiceCommand::Install(args) => {
            run_service_mutation(paths, manager.as_ref(), "install", args, |manager, spec| {
                manager.install(spec)
            })
        }
        ServiceCommand::Start(args) => {
            run_service_mutation(paths, manager.as_ref(), "start", args, |manager, _| {
                manager.start()
            })
        }
        ServiceCommand::Stop(args) => {
            run_service_mutation(paths, manager.as_ref(), "stop", args, |manager, _| {
                manager.stop()
            })
        }
        ServiceCommand::Restart(args) => {
            run_service_mutation(paths, manager.as_ref(), "restart", args, |manager, _| {
                manager.restart()
            })
        }
        ServiceCommand::Uninstall(args) => {
            run_service_mutation(paths, manager.as_ref(), "uninstall", args, |manager, _| {
                manager.uninstall()
            })
        }
    }
}

fn run_service_mutation(
    paths: &Paths,
    manager: &dyn ServiceManager,
    command: &'static str,
    args: ServiceMutationArgs,
    operation: impl FnOnce(&dyn ServiceManager, &ServiceSpec) -> Result<()>,
) -> Result<()> {
    let executable = std::env::current_exe().context("could not resolve the kwiry executable")?;
    let spec = ServiceSpec::new(executable, paths.config.clone(), paths.data_dir.clone())?;
    if args.dry_run {
        let status = manager
            .status()
            .unwrap_or_else(|_| ServiceStatus::not_installed(manager.kind()));
        return emit_service_report(command, true, args.json, manager.kind(), status, None);
    }
    if let Err(error) = ensure_native_lifecycle_supported() {
        let status = manager
            .status()
            .unwrap_or_else(|_| ServiceStatus::not_installed(manager.kind()));
        emit_service_report(
            command,
            false,
            args.json,
            manager.kind(),
            status,
            Some(error.to_string()),
        )?;
        return Err(error);
    }
    let _setup_lock =
        acquire_setup_lock(paths).context("another setup or service operation is running")?;
    if let Err(error) = operation(manager, &spec) {
        let status = manager
            .status()
            .unwrap_or_else(|_| ServiceStatus::not_installed(manager.kind()));
        emit_service_report(
            command,
            false,
            args.json,
            manager.kind(),
            status,
            Some(error.to_string()),
        )?;
        return Err(error);
    }
    let status = manager.status()?;
    emit_service_report(command, false, args.json, manager.kind(), status, None)
}

fn emit_service_report(
    command: &'static str,
    dry_run: bool,
    json: bool,
    manager: ServiceManagerKind,
    status: ServiceStatus,
    error: Option<String>,
) -> Result<()> {
    let report = ServiceReport {
        schema_version: 1,
        command,
        ok: error.is_none(),
        dry_run,
        manager: service_manager_name(manager),
        status: status.into(),
        error,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.dry_run {
        println!("Would {command} the {} service.", report.manager);
    } else {
        println!(
            "Kwiry service: installed={}, enabled={}, running={} ({})",
            report.status.installed, report.status.enabled, report.status.running, report.manager
        );
        if let Some(detail) = &report.status.detail {
            println!("{detail}");
        }
        if let Some(error) = &report.error {
            eprintln!("service error: {error}");
        }
    }
    Ok(())
}

fn service_manager_name(kind: ServiceManagerKind) -> &'static str {
    match kind {
        #[cfg(any(target_os = "linux", test))]
        ServiceManagerKind::SystemdUser => "systemd_user",
        #[cfg(any(windows, test))]
        ServiceManagerKind::TaskScheduler => "task_scheduler",
    }
}

#[cfg(target_os = "linux")]
fn create_service_manager() -> Result<Box<dyn ServiceManager>> {
    Ok(Box::new(
        service::linux::LinuxSystemdManager::for_current_user()?,
    ))
}

#[cfg(windows)]
fn create_service_manager() -> Result<Box<dyn ServiceManager>> {
    Ok(Box::new(service::windows::WindowsTaskScheduler::new(
        ProcessCommandRunner,
    )))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn create_service_manager() -> Result<Box<dyn ServiceManager>> {
    bail!("per-user service management is supported on native Windows and Linux only")
}

#[cfg(target_os = "linux")]
fn ensure_native_lifecycle_supported() -> Result<()> {
    match service::linux::LinuxEnvironment::detect() {
        service::linux::LinuxEnvironment::Native => Ok(()),
        service::linux::LinuxEnvironment::Wsl { marker } => bail!(
            "unsupported_environment: setup and service changes are disabled under WSL ({marker}); use the native Windows binary or run `kwiry serve` manually for development"
        ),
    }
}

#[cfg(windows)]
fn ensure_native_lifecycle_supported() -> Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn ensure_native_lifecycle_supported() -> Result<()> {
    bail!("per-user service management is supported on native Windows and Linux only")
}
