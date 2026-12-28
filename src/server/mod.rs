mod acme;
pub(crate) mod backup;
mod deploy;
mod ipc;
mod process;
mod proxy;
mod sandbox;
pub(crate) mod service;
mod sidecar;
mod state;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::Mutex;

use crate::cli::{
    AppsArgs, InternalBackupArgs, InternalDeployArgs, InternalLogsArgs, InternalRollbackArgs,
    InternalSecretAction, InternalSecretArgs, ServeArgs, SetupArgs,
};
use crate::config::{AppType, Manifest, ServerConfig};

/// Start the vela server daemon (proxy + process manager + IPC).
pub fn run(args: ServeArgs) -> Result<()> {
    // Install the rustls CryptoProvider before any TLS usage (ACME, cert loading, etc.)
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();

    let config = ServerConfig::load(&args.config)?;

    tracing::info!(
        data_dir = %config.data_dir.display(),
        http_port = config.proxy.http_port,
        https_port = config.proxy.https_port,
        "starting vela server"
    );

    // Ensure directories exist
    std::fs::create_dir_all(config.apps_dir())?;
    std::fs::create_dir_all(config.secrets_dir())?;
    std::fs::create_dir_all(config.logs_dir())?;
    std::fs::create_dir_all(config.services_dir())?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let state = state::ServerState::open(&config)?;
        let route_table = proxy::RouteTable::new();
        let challenge_store = acme::ChallengeStore::new();
        let process_manager = Arc::new(Mutex::new(process::ProcessManager::new(config.logs_dir())));
        let service_manager = Arc::new(Mutex::new(service::ServiceManager::new(&config.data_dir)));

        // Restore services before apps (services must be running first)
        {
            let mut sm = service_manager.lock().await;
            if let Err(e) = sm.restore().await {
                tracing::error!(err = %e, "failed to restore services");
            }
        }

        // Restore previously active apps
        restore_apps(
            &config,
            &state,
            &process_manager,
            &service_manager,
            &route_table,
        )
        .await?;

        // Set up ACME / dynamic TLS if configured
        let (cert_resolver, cert_requests) = if let Some(email) = config.tls.acme_email.clone() {
            let resolver = Arc::new(acme::CertResolver::new());

            // Load any existing certs from disk before the proxy starts serving
            for domain in active_domains(&state) {
                let paths = acme::CertPaths::for_domain(&config.data_dir, &domain);
                if paths.exists()
                    && let Err(e) = resolver.load_cert(&domain, &paths.cert, &paths.key)
                {
                    tracing::warn!(domain, err = %e, "failed to load existing cert");
                }
            }

            let (requests, rx) = acme::CertRequests::channel();
            let task = CertTask {
                data_dir: config.data_dir.clone(),
                email,
                staging: config.tls.staging,
                challenge_store: challenge_store.clone(),
                resolver: resolver.clone(),
                state: state::ServerState::open(&config)?,
            };
            tokio::spawn(task.run(rx));

            (Some(resolver), Some(requests))
        } else {
            (None, None)
        };

        // Start the reverse proxy
        let _proxy_handle = proxy::start_proxy(
            &config,
            route_table.clone(),
            challenge_store.clone(),
            cert_resolver,
        )?;

        // Start the IPC server (Unix socket for _deploy/_rollback communication)
        let sock_path = config.socket_path();
        let ipc_pm = process_manager.clone();
        let ipc_rt = route_table.clone();
        let ipc_sm = service_manager.clone();
        let ipc_sock = sock_path.clone();
        let ipc_data_dir = config.data_dir.clone();
        tokio::spawn(async move {
            if let Err(e) = ipc::start_ipc_server(
                &ipc_sock,
                ipc_pm,
                ipc_rt,
                ipc_sm,
                ipc_data_dir,
                cert_requests,
            )
            .await
            {
                tracing::error!(err = %e, "IPC server exited with error");
            }
        });

        // Spawn process supervision loop (check every 10s, restart crashed processes)
        let supervision_pm = process_manager.clone();
        let supervision_rt = route_table.clone();
        let supervision_sm = service_manager.clone();
        let supervision_state = state::ServerState::open(&config)?;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                interval.tick().await;

                // Supervise app processes
                let mut pm = supervision_pm.lock().await;
                let restarted = pm.check_and_restart().await;
                for app_name in &restarted {
                    if let Some(port) = pm.active_port(app_name)
                        && let Ok(Some(app_config)) = supervision_state.get_app(app_name)
                    {
                        supervision_rt.set(&app_config.domain, port);
                    }
                }
                drop(pm);

                // Supervise service processes (NATS)
                let mut sm = supervision_sm.lock().await;
                sm.check_and_restart().await;
            }
        });

        // Spawn backup scheduler if configured
        if let Some(ref backup_config) = config.backup {
            let interval_secs = backup::schedule_to_interval_secs(&backup_config.schedule);
            let backup_cfg = backup_config.clone();
            let backup_apps_dir = config.apps_dir();
            let backup_services_dir = config.services_dir();
            let backup_data_dir = config.data_dir.clone();

            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_secs(interval_secs));
                interval.tick().await; // skip first immediate tick
                loop {
                    interval.tick().await;
                    let state = match state::ServerState::open(&crate::config::ServerConfig {
                        data_dir: backup_data_dir.clone(),
                        ..Default::default()
                    }) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::error!(err = %e, "backup: failed to open state");
                            continue;
                        }
                    };

                    if let Err(e) = backup::run_backup(
                        &backup_cfg,
                        &backup_apps_dir,
                        &backup_services_dir,
                        &state,
                    )
                    .await
                    {
                        tracing::error!(err = %e, "scheduled backup failed");
                    }
                }
            });

            tracing::info!(
                schedule = %backup_config.schedule,
                destination = %backup_config.destination,
                "backup scheduler started"
            );
        }

        tracing::info!("vela server ready");

        // Wait for shutdown
        tokio::signal::ctrl_c().await?;
        tracing::info!("shutting down");

        // Graceful shutdown: stop all apps first, then services
        let mut pm = process_manager.lock().await;
        let active_names: Vec<String> = pm
            .list_active()
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect();
        for name in &active_names {
            let _ = pm.stop(name).await;
        }
        drop(pm);

        // Stop services after apps
        let mut sm = service_manager.lock().await;
        sm.stop_all().await;
        drop(sm);

        // Clean up socket file
        let _ = std::fs::remove_file(&sock_path);

        Ok(())
    })
}

/// Domains of all apps that have an active release.
fn active_domains(state: &state::ServerState) -> Vec<String> {
    match state.list_active_apps() {
        Ok(apps) => apps.into_iter().map(|a| a.domain).collect(),
        Err(e) => {
            tracing::error!(err = %e, "failed to list active apps for certificates");
            Vec::new()
        }
    }
}

/// Background task that keeps TLS certificates loaded and provisioned.
///
/// It runs for all active domains at start-up and every 12 hours (renewals),
/// for a single domain whenever an app is activated, and for all active
/// domains again on SIGHUP (`systemctl reload vela`), which also picks up
/// certificate files placed in the tls directory by hand.
struct CertTask {
    data_dir: PathBuf,
    email: String,
    staging: bool,
    challenge_store: acme::ChallengeStore,
    resolver: Arc<acme::CertResolver>,
    state: state::ServerState,
}

impl CertTask {
    async fn run(self, mut requests: tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::signal::unix::{SignalKind, signal};

        let mut hangup = match signal(SignalKind::hangup()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(err = %e, "cannot listen for SIGHUP, certificate reload disabled");
                None
            }
        };

        // The first tick fires immediately and does the initial provisioning.
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(12 * 3600));

        loop {
            let domains = tokio::select! {
                _ = interval.tick() => {
                    tracing::debug!("checking certificates for all active apps");
                    active_domains(&self.state)
                }
                Some(domain) = requests.recv() => vec![domain],
                () = next_hangup(&mut hangup) => {
                    tracing::info!("SIGHUP received, reloading certificates");
                    active_domains(&self.state)
                }
            };

            if let Err(e) = acme::provision_and_load_certs(
                &self.data_dir,
                &domains,
                &self.email,
                &self.challenge_store,
                &self.resolver,
                self.staging,
            )
            .await
            {
                tracing::error!(err = %e, "certificate provisioning failed");
            }
        }
    }
}

/// Resolve on the next SIGHUP; never resolves if signals are unavailable.
async fn next_hangup(hangup: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(sig) = hangup
        && sig.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

/// Restore apps that were active before a restart.
async fn restore_apps(
    config: &ServerConfig,
    state: &state::ServerState,
    process_manager: &Arc<Mutex<process::ProcessManager>>,
    service_manager: &Arc<Mutex<service::ServiceManager>>,
    route_table: &proxy::RouteTable,
) -> Result<()> {
    let active_apps = state.list_active_apps()?;

    for app in &active_apps {
        let release_id = match state.get_active_release(&app.name)? {
            Some(id) => id,
            None => continue,
        };

        let release_dir = config
            .apps_dir()
            .join(&app.name)
            .join("releases")
            .join(&release_id);

        if !release_dir.exists() {
            tracing::warn!(app = %app.name, release = %release_id, "release directory missing, skipping restore");
            continue;
        }

        let binary_name = app.binary_name.as_deref().unwrap_or(&app.name);
        let app_type = AppType::from_str_loose(&app.app_type);
        let data_dir = deploy::ensure_data_dir(&config.apps_dir(), &app.name)?;

        // Same environment as a deploy: manifest env, secrets, service exports
        let secrets = state.get_secrets(&app.name)?;
        let mut env_vars = app_env(&app.env, &secrets, &data_dir);
        match resolve_service_secrets(&app.services, &secrets) {
            Ok(services) => {
                let mut sm = service_manager.lock().await;
                for (svc_type, svc_config) in &services {
                    match sm.ensure_service(svc_type, svc_config).await {
                        Ok(vars) => add_missing_env(&mut env_vars, vars),
                        Err(e) => tracing::error!(
                            app = %app.name, service = %svc_type, err = %e,
                            "failed to restore service for app"
                        ),
                    }
                }
            }
            Err(e) => tracing::error!(app = %app.name, err = %e, "invalid services config"),
        }

        let mut pm = process_manager.lock().await;
        match pm
            .start(
                &app.name,
                &release_dir,
                binary_name,
                app_type,
                &data_dir,
                &env_vars,
            )
            .await
        {
            Ok(port) => {
                pm.promote_pending_to_active(&app.name);
                route_table.set(&app.domain, port);
                tracing::info!(app = %app.name, port, release = %release_id, "restored app");
            }
            Err(e) => {
                tracing::error!(app = %app.name, err = %e, "failed to restore app");
            }
        }
    }

    if !active_apps.is_empty() {
        tracing::info!(count = active_apps.len(), "restored active apps");
    }

    Ok(())
}

/// List apps (server-side CLI command).
pub fn apps(args: AppsArgs) -> Result<()> {
    if args.json || args.verbose {
        return apps_live(args.json);
    }

    let config = ServerConfig::default();
    let state = state::ServerState::open(&config)?;
    let apps = state.list_apps()?;

    if apps.is_empty() {
        println!("no apps deployed");
        return Ok(());
    }

    for app in &apps {
        println!(
            "{:<20} {:<30} {:<18} {}",
            app.name, app.domain, app.current_release, app.status
        );
    }

    Ok(())
}

/// Query the daemon for live process info and output as JSON or human-readable.
fn apps_live(json: bool) -> Result<()> {
    let config = ServerConfig::default();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let sock_path = config.socket_path();
        let response = ipc::send_command(&sock_path, &ipc::DaemonRequest::Status).await?;

        if !response.success {
            anyhow::bail!("status query failed: {}", response.message);
        }

        let apps = response.apps.unwrap_or_default();
        let services = response.services.unwrap_or_default();

        if json {
            let output = serde_json::to_string_pretty(&apps)?;
            println!("{output}");
        } else {
            if apps.is_empty() && services.is_empty() {
                println!("no apps running");
                return Ok(());
            }

            let version = env!("CARGO_PKG_VERSION");
            println!("vela {version} — active, {} app(s)\n", apps.len());

            for app in &apps {
                let health_display = match app.health.as_str() {
                    "healthy" => "healthy (HTTP 200)",
                    "unhealthy" => "unhealthy",
                    _ => "no health check",
                };
                let uptime = format_uptime(app.uptime_seconds);
                let pid = app.pid.map_or("-".to_string(), |p| format!("pid {p}"));
                println!(
                    "  {:<16} {:<24} {:<22} {:<12} up {}",
                    app.name, app.domain, health_display, pid, uptime
                );
            }

            if !services.is_empty() {
                println!("\n  services:");
                for svc in &services {
                    let state = if svc.running { "running" } else { "stopped" };
                    let pid = svc.pid.map_or("-".to_string(), |p| format!("pid {p}"));
                    let restarts = match svc.restarts {
                        0 => String::new(),
                        n => format!(", {n} restart(s)"),
                    };
                    println!(
                        "  {:<16} {:<24} {:<22} {:<12} up {}{}",
                        svc.name,
                        "",
                        state,
                        pid,
                        format_uptime(svc.uptime_seconds),
                        restarts
                    );
                }
            }
        }

        Ok(())
    })
}

fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86400;
    let hours = (seconds % 86400) / 3600;
    let mins = (seconds % 3600) / 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Internal deploy command — called by the client over SSH.
/// Reads the manifest from stdin, extracts the pre-uploaded tarball,
/// then delegates process management to the daemon via IPC.
pub fn internal_deploy(args: InternalDeployArgs) -> Result<()> {
    let config = ServerConfig::load(&args.config)?;
    let app_name = &args.app;

    // Read manifest from stdin
    let mut manifest_str = String::new();
    std::io::stdin()
        .read_to_string(&mut manifest_str)
        .context("failed to read manifest from stdin")?;

    let manifest = Manifest::from_toml_str(&manifest_str)?;

    // Remote build: if manifest has [build], build from source first
    if let Some(ref build) = manifest.build
        && build.remote
    {
        let source_path = format!("/tmp/vela-source-{app_name}.tar.gz");
        let source = Path::new(&source_path);
        if !source.exists() {
            anyhow::bail!("source tarball not found at {source_path}");
        }

        let build_dir = PathBuf::from(format!("/tmp/vela-build-{app_name}"));
        if build_dir.exists() {
            std::fs::remove_dir_all(&build_dir)?;
        }
        std::fs::create_dir_all(&build_dir)?;

        // Extract source
        let status = std::process::Command::new("tar")
            .args(["xzf", &source_path, "-C", &build_dir.to_string_lossy()])
            .status()
            .context("failed to extract source")?;
        if !status.success() {
            anyhow::bail!("failed to extract source tarball");
        }

        // Run build command with build env vars
        eprintln!("  building from source...");
        let mut cmd = std::process::Command::new("bash");
        cmd.args(["-c", &build.command]);
        cmd.current_dir(&build_dir);
        for (k, v) in &build.env {
            cmd.env(k, v);
        }

        let status = cmd.status().context("failed to run build command")?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&build_dir);
            let _ = std::fs::remove_file(source);
            anyhow::bail!(
                "build failed with exit code {}",
                status.code().unwrap_or(-1)
            );
        }

        // Package build output as deploy tarball
        let deploy_tarball_path = format!("/tmp/vela-deploy-{app_name}.tar.gz");
        let status = std::process::Command::new("tar")
            .args([
                "czf",
                &deploy_tarball_path,
                "-C",
                &build_dir.to_string_lossy(),
                ".",
            ])
            .status()
            .context("failed to create deploy tarball")?;
        if !status.success() {
            anyhow::bail!("failed to create deploy tarball from build output");
        }

        let _ = std::fs::remove_dir_all(&build_dir);
        let _ = std::fs::remove_file(source);
        eprintln!("  build complete");
    }

    // Find the uploaded (or just-built) tarball
    let tarball_path = format!("/tmp/vela-deploy-{app_name}.tar.gz");
    let tarball = Path::new(&tarball_path);
    if !tarball.exists() {
        anyhow::bail!("tarball not found at {tarball_path} — was the upload successful?");
    }

    let state = state::ServerState::open(&config)?;

    // Register/update the app
    let app_type = manifest.deploy.r#type;
    let strategy = manifest.deploy.strategy;
    let binary_name = manifest
        .deploy
        .binary
        .as_deref()
        .unwrap_or(&manifest.app.name);
    let health_path = manifest.deploy.health.as_deref();
    let drain = manifest.deploy.drain;

    state.register_app(
        app_name,
        &manifest.app.domain,
        app_type.as_str(),
        Some(binary_name),
        health_path,
        strategy.as_str(),
        drain,
        manifest.env.clone(),
    )?;
    state.set_app_services(app_name, manifest.services.clone())?;
    state.set_app_backup_data(app_name, manifest.backup.app_data)?;

    // Generate release ID and extract
    let release_id = deploy::generate_release_id();
    let release_dir = deploy::extract_release(&config.apps_dir(), app_name, &release_id, tarball)?;

    // Ensure data directory exists and sandbox the release
    let data_dir = deploy::ensure_data_dir(&config.apps_dir(), app_name)?;
    sandbox::prepare_sandbox(app_name, &release_dir, &data_dir)?;

    // Collect env vars (manifest env + secrets), the same for hooks and app
    let secrets = state.get_secrets(app_name)?;
    let env_vars = app_env(&manifest.env, &secrets, &data_dir);

    // Run pre_start hook if configured
    if let Some(ref pre_start) = manifest.deploy.pre_start {
        eprintln!("  running pre_start hook...");
        let status = std::process::Command::new("sh")
            .args(["-c", pre_start])
            .current_dir(&release_dir)
            .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env("VELA_DATA_DIR", &data_dir)
            .env("VELA_APP_NAME", app_name)
            .status()
            .context("failed to run pre_start hook")?;

        if !status.success() {
            let _ = sandbox::release_sandbox(&release_dir);
            let _ = std::fs::remove_dir_all(&release_dir);
            let _ = std::fs::remove_file(tarball);
            anyhow::bail!(
                "pre_start hook failed with exit code {}",
                status.code().unwrap_or(-1)
            );
        }
    }

    let post_deploy_cmd = manifest.deploy.post_deploy.clone();

    // Send deploy request to the daemon via IPC
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let sock_path = config.socket_path();

        eprintln!("  activating {app_name} (this may take up to 30s for health check)...");

        let response = ipc::send_command(
            &sock_path,
            &ipc::DaemonRequest::Deploy {
                app: app_name.to_string(),
                release_dir: release_dir.clone(),
                binary_name: binary_name.to_string(),
                app_type: app_type.as_str().to_string(),
                strategy: strategy.as_str().to_string(),
                data_dir: data_dir.clone(),
                env_vars: env_vars.clone(),
                health_path: health_path.map(String::from),
                drain_seconds: drain,
                domain: manifest.app.domain.clone(),
                services: resolve_service_secrets(&manifest.services, &secrets)?,
            },
        )
        .await?;

        if response.success {
            // Update symlink and clean up
            deploy::link_current(&config.apps_dir(), app_name, &release_id)?;

            let port = response.port.unwrap_or(0);
            eprintln!("  release {release_id} is active on port {port}");

            deploy::cleanup_old_releases(&config.apps_dir(), app_name, 5)?;

            // Run post_deploy hook if configured
            if let Some(ref post_deploy) = post_deploy_cmd {
                eprintln!("  running post_deploy hook...");
                let status = std::process::Command::new("sh")
                    .args(["-c", post_deploy])
                    .current_dir(&release_dir)
                    .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .env("VELA_DATA_DIR", &data_dir)
                    .env("VELA_APP_NAME", app_name)
                    .env("PORT", port.to_string())
                    .status();

                match status {
                    Ok(s) if s.success() => {
                        eprintln!("  post_deploy hook completed");
                    }
                    Ok(s) => {
                        eprintln!(
                            "  warning: post_deploy hook exited with code {}",
                            s.code().unwrap_or(-1)
                        );
                    }
                    Err(e) => {
                        eprintln!("  warning: post_deploy hook failed: {e}");
                    }
                }
            }
        } else {
            // Clean up failed release
            let _ = sandbox::release_sandbox(&release_dir);
            let _ = std::fs::remove_dir_all(&release_dir);
            let _ = std::fs::remove_file(tarball);
            anyhow::bail!("deploy failed: {}", response.message);
        }

        // Clean up tarball
        let _ = std::fs::remove_file(tarball);

        Ok(())
    })
}

/// Environment for an app process and its deploy hooks, the same for deploy,
/// rollback and restore: the manifest `[env]` with `${secret:KEY}` resolved,
/// then every secret whose key the manifest does not set, all with
/// `${data_dir}` expanded. Service exports are added after this, only for keys
/// still unset. Sorted by key so restarts are deterministic.
fn app_env(
    env: &std::collections::HashMap<String, String>,
    secrets: &[(String, String)],
    data_dir: &Path,
) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| {
            let mut value = value.clone();
            for (secret_key, secret_val) in secrets {
                value = value.replace(&format!("${{secret:{secret_key}}}"), secret_val);
            }
            (key.clone(), value)
        })
        .collect();
    vars.sort();
    add_missing_env(&mut vars, secrets.iter().cloned());
    let data_dir = data_dir.to_string_lossy();
    for (_, value) in &mut vars {
        *value = value.replace("${data_dir}", &data_dir);
    }
    vars
}

/// Append variables whose keys are not set yet.
fn add_missing_env(
    vars: &mut Vec<(String, String)>,
    extra: impl IntoIterator<Item = (String, String)>,
) {
    for (key, value) in extra {
        if !vars.iter().any(|(k, _)| *k == key) {
            vars.push((key, value));
        }
    }
}

/// Resolve `${secret:KEY}` references in generic sidecar specs with the
/// app's secrets, so secrets never have to be written into `Vela.toml`.
fn resolve_service_secrets(
    services: &std::collections::HashMap<String, toml::Value>,
    secrets: &[(String, String)],
) -> Result<std::collections::HashMap<String, toml::Value>> {
    services
        .iter()
        .map(|(name, config)| {
            if !sidecar::is_sidecar(config) {
                return Ok((name.clone(), config.clone()));
            }
            let mut spec: sidecar::SidecarSpec = config
                .clone()
                .try_into()
                .with_context(|| format!("invalid [services.{name}] config"))?;
            sidecar::resolve_secrets(&mut spec, secrets);
            let value = toml::Value::try_from(spec)
                .with_context(|| format!("failed to encode [services.{name}]"))?;
            Ok((name.clone(), value))
        })
        .collect()
}

/// Internal rollback command — called by the client over SSH.
pub fn internal_rollback(args: InternalRollbackArgs) -> Result<()> {
    let config = ServerConfig::load(&args.config)?;
    let state = state::ServerState::open(&config)?;
    let app_name = &args.app;

    let app = state
        .get_app(app_name)?
        .context(format!("app '{app_name}' not found"))?;

    let prev_release = state
        .get_previous_release(app_name)?
        .context(format!("no previous release for '{app_name}'"))?;

    let release_dir = config
        .apps_dir()
        .join(app_name)
        .join("releases")
        .join(&prev_release);

    if !release_dir.exists() {
        anyhow::bail!(
            "previous release directory not found: {}",
            release_dir.display()
        );
    }

    let binary_name = app.binary_name.as_deref().unwrap_or(app_name);
    let data_dir = deploy::ensure_data_dir(&config.apps_dir(), app_name)?;
    let secrets = state.get_secrets(app_name)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let sock_path = config.socket_path();

        eprintln!("  rolling back {app_name} to {prev_release}...");

        let response = ipc::send_command(
            &sock_path,
            &ipc::DaemonRequest::Deploy {
                app: app_name.to_string(),
                release_dir: release_dir.clone(),
                binary_name: binary_name.to_string(),
                app_type: app.app_type.clone(),
                strategy: app.deploy_strategy.clone(),
                data_dir: data_dir.clone(),
                env_vars: app_env(&app.env, &secrets, &data_dir),
                health_path: app.health_path.clone(),
                drain_seconds: app.drain_seconds,
                domain: app.domain.clone(),
                services: resolve_service_secrets(&app.services, &secrets)?,
            },
        )
        .await?;

        if response.success {
            deploy::link_current(&config.apps_dir(), app_name, &prev_release)?;
            let port = response.port.unwrap_or(0);
            eprintln!("  rolled back {app_name} to {prev_release} on port {port}");
        } else {
            anyhow::bail!("rollback failed: {}", response.message);
        }

        Ok(())
    })
}

/// Internal secret management — called by the client over SSH.
pub fn internal_secret(args: InternalSecretArgs) -> Result<()> {
    match args.action {
        InternalSecretAction::Set { app, key, config } => {
            let config = ServerConfig::load(&config)?;
            let state = state::ServerState::open(&config)?;

            let (key, value) = match key.split_once('=') {
                // Older clients send KEY=VALUE as an argument.
                Some((key, value)) => {
                    eprintln!(
                        "warning: the value of {key} was passed on the command line, \
                         which sudo logs; upgrade the vela client and rotate this secret"
                    );
                    (key.to_string(), value.to_string())
                }
                None => {
                    let mut input = String::new();
                    std::io::stdin()
                        .read_to_string(&mut input)
                        .context("failed to read secret value from stdin")?;
                    (key, secret_value_from_stdin(&input)?)
                }
            };

            state.set_secret(&app, &key, &value)?;
            println!("set secret {key} for {app}");
        }
        InternalSecretAction::List { app, config } => {
            let config = ServerConfig::load(&config)?;
            let state = state::ServerState::open(&config)?;
            let secrets = state.get_secrets(&app)?;

            if secrets.is_empty() {
                println!("no secrets for {app}");
            } else {
                for (key, _) in &secrets {
                    println!("{key}");
                }
            }
        }
        InternalSecretAction::Remove { app, key, config } => {
            let config = ServerConfig::load(&config)?;
            let state = state::ServerState::open(&config)?;

            if state.remove_secret(&app, &key)? {
                println!("removed secret {key} from {app}");
            } else {
                println!("secret {key} not found for {app}");
            }
        }
    }
    Ok(())
}

/// The secret value piped to `_secret set`, without its trailing line ending.
/// A line ending alone is an empty value; no input at all is an error.
fn secret_value_from_stdin(input: &str) -> Result<String> {
    if input.is_empty() {
        anyhow::bail!("no secret value on stdin");
    }
    let value = input.strip_suffix('\n').unwrap_or(input);
    let value = value.strip_suffix('\r').unwrap_or(value);
    Ok(value.to_string())
}

/// Internal logs command — called by the client over SSH.
pub fn internal_logs(args: InternalLogsArgs) -> Result<()> {
    let config = ServerConfig::load(&args.config)?;
    let log_file = if args.stderr {
        "stderr.log"
    } else {
        "stdout.log"
    };
    let log_path = config.logs_dir().join(&args.app).join(log_file);

    if !log_path.exists() {
        anyhow::bail!("no logs found for '{}' ({})", args.app, log_path.display());
    }

    if args.follow {
        let status = std::process::Command::new("tail")
            .args(["-n", &args.lines.to_string(), "-f"])
            .arg(&log_path)
            .status()?;
        if !status.success() {
            anyhow::bail!("tail exited with {status}");
        }
    } else {
        let status = std::process::Command::new("tail")
            .args(["-n", &args.lines.to_string()])
            .arg(&log_path)
            .status()?;
        if !status.success() {
            anyhow::bail!("tail exited with {status}");
        }
    }

    Ok(())
}

/// Internal backup command — run a backup immediately.
pub fn internal_backup(args: InternalBackupArgs) -> Result<()> {
    let config = ServerConfig::load(&args.config)?;

    let backup_config = config
        .backup
        .as_ref()
        .context("no [backup] section in server.toml")?;

    let state = state::ServerState::open(&config)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        backup::run_backup(
            backup_config,
            &config.apps_dir(),
            &config.services_dir(),
            &state,
        )
        .await
    })?;

    println!("backup completed");
    Ok(())
}

/// Generate and install a systemd service file for `vela serve`.
pub fn setup(args: SetupArgs) -> Result<()> {
    let vela_bin = std::env::current_exe().context("failed to determine vela binary path")?;
    let config = ServerConfig::load(&args.config)?;
    let unit = systemd_unit(&vela_bin, &args.config, &config);

    let service_path = Path::new("/etc/systemd/system/vela.service");

    // Check if we can write to systemd directory
    if service_path.parent().is_some_and(|p| p.exists()) {
        std::fs::write(service_path, &unit).context("failed to write systemd service file")?;
        println!("wrote {}", service_path.display());

        // Reload systemd
        let _ = std::process::Command::new("systemctl")
            .args(["daemon-reload"])
            .status();

        println!("\nto start vela:");
        println!("  sudo systemctl enable --now vela");
    } else {
        // Not on a systemd system or no permissions — just print it
        println!("{unit}");
        println!("# save this to /etc/systemd/system/vela.service");
    }

    Ok(())
}

/// The systemd unit for `vela serve`.
fn systemd_unit(vela_bin: &Path, config_path: &Path, config: &ServerConfig) -> String {
    let vela_bin = vela_bin.display();
    let config_path = config_path.display();
    let nofile = config.limits.nofile;

    format!(
        r#"[Unit]
Description=Vela deployment server
After=network.target

[Service]
Type=simple
ExecStart={vela_bin} serve --config {config_path}
ExecReload=/bin/kill -HUP $MAINPID
Restart=always
RestartSec=5
Environment=RUST_LOG=info
# Apps and services are children of vela and inherit this limit
LimitNOFILE={nofile}

# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/vela
PrivateTmp=true

[Install]
WantedBy=multi-user.target
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn secrets() -> Vec<(String, String)> {
        vec![
            ("API_KEY".into(), "sk-1".into()),
            ("DB_PASS".into(), "pw".into()),
        ]
    }

    #[test]
    fn manifest_env_resolves_secret_refs_and_wins_over_secrets() {
        let env = HashMap::from([
            (
                "DB_URL".to_string(),
                "pg://u:${secret:DB_PASS}@h/db".to_string(),
            ),
            ("API_KEY".to_string(), "from-manifest".to_string()),
        ]);
        let vars = app_env(&env, &secrets(), Path::new("/d"));
        assert_eq!(
            vars,
            vec![
                ("API_KEY".to_string(), "from-manifest".to_string()),
                ("DB_URL".to_string(), "pg://u:pw@h/db".to_string()),
                ("DB_PASS".to_string(), "pw".to_string()),
            ]
        );
    }

    #[test]
    fn service_exports_only_fill_unset_keys() {
        let env = HashMap::from([("DATABASE_URL".to_string(), "mine".to_string())]);
        let mut vars = app_env(&env, &[], Path::new("/d"));
        add_missing_env(
            &mut vars,
            vec![
                ("DATABASE_URL".to_string(), "from-postgres".to_string()),
                ("NATS_URL".to_string(), "nats://localhost:4222".to_string()),
            ],
        );
        assert_eq!(vars[0].1, "mine");
        assert_eq!(vars[1].0, "NATS_URL");
    }

    #[test]
    fn data_dir_is_expanded_for_app_and_hooks() {
        let env = HashMap::from([(
            "DATABASE_PATH".to_string(),
            "${data_dir}/app.db".to_string(),
        )]);
        let secrets = vec![("BACKUP_DIR".to_string(), "${data_dir}/bak".to_string())];
        let vars = app_env(&env, &secrets, Path::new("/var/vela/apps/app/data"));
        assert_eq!(
            vars,
            vec![
                (
                    "DATABASE_PATH".to_string(),
                    "/var/vela/apps/app/data/app.db".to_string()
                ),
                (
                    "BACKUP_DIR".to_string(),
                    "/var/vela/apps/app/data/bak".to_string()
                ),
            ]
        );
    }

    #[test]
    fn secret_value_from_stdin_drops_line_ending() {
        assert_eq!(secret_value_from_stdin("v=1\n").unwrap(), "v=1");
        assert_eq!(secret_value_from_stdin("v\r\n").unwrap(), "v");
        assert_eq!(secret_value_from_stdin("\n").unwrap(), "");
        assert!(secret_value_from_stdin("").is_err());
    }

    #[test]
    fn systemd_unit_sets_nofile_limit() {
        let mut config = ServerConfig::default();
        let unit = systemd_unit(
            Path::new("/usr/local/bin/vela"),
            Path::new("/etc/vela/server.toml"),
            &config,
        );
        assert!(unit.contains("\nLimitNOFILE=65536\n"), "{unit}");
        assert!(
            unit.contains("\nExecStart=/usr/local/bin/vela serve --config /etc/vela/server.toml\n")
        );

        config.limits.nofile = 131072;
        let unit = systemd_unit(Path::new("/v"), Path::new("/c"), &config);
        assert!(unit.contains("\nLimitNOFILE=131072\n"));
    }

    #[test]
    fn plain_services_pass_through_secret_resolution() {
        let services: HashMap<String, toml::Value> =
            toml::from_str("[postgres]\ndatabases = [\"app\"]").unwrap();
        let resolved = resolve_service_secrets(&services, &secrets()).unwrap();
        assert_eq!(resolved, services);
    }
}
