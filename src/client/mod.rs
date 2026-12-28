mod ssh;

use anyhow::{Context, Result};
use std::io::{IsTerminal, Read};
use std::path::Path;

use crate::cli::{
    BackupArgs, DeployArgs, InitArgs, LogsArgs, RollbackArgs, SecretAction, SecretArgs, StatusArgs,
};
use crate::config::Manifest;

pub fn init(args: InitArgs) -> Result<()> {
    let name = args.name.unwrap_or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "myapp".to_string())
    });

    let domain = args.domain.unwrap_or_else(|| format!("{name}.example.com"));

    let content = format!(
        r#"[app]
name = "{name}"
domain = "{domain}"

[deploy]
server = "root@your-server.example.com"
type = "binary"
binary = "{name}"
health = "/health"
# strategy = "blue-green"  # or "sequential" for SQLite apps

[env]
# DATABASE_PATH = "${{data_dir}}/{name}.db"

[resources]
# memory = "512M"
"#
    );

    let path = Path::new("Vela.toml");
    if path.exists() {
        anyhow::bail!("Vela.toml already exists");
    }

    std::fs::write(path, &content)?;
    println!("created Vela.toml for '{name}'");
    println!("edit [deploy].server and run: vela deploy ./target/release/{name}");
    Ok(())
}

pub fn deploy(args: DeployArgs) -> Result<()> {
    let manifest = Manifest::load(&args.manifest)?;
    let server = args
        .server
        .or(manifest.deploy.server.clone())
        .context("no server specified (use --server or set deploy.server in Vela.toml)")?;

    let app_name = &manifest.app.name;

    // Check for remote build mode
    if let Some(ref build) = manifest.build
        && build.remote
    {
        return deploy_remote_build(&args.manifest, &manifest, &server, app_name, build);
    }

    let artifact = args
        .artifact
        .as_ref()
        .context("artifact path required (or use [build] remote = true)")?;
    if !artifact.exists() {
        anyhow::bail!("artifact not found: {}", artifact.display());
    }

    println!("deploying {app_name} to {server}");

    // 1. Create a tarball of the artifact
    let tarball = ssh::create_tarball(artifact, app_name)?;

    // 2. Upload via scp
    println!("  uploading artifact...");
    ssh::upload(&server, &tarball, app_name)?;

    // 3. Tell the server to activate this deploy
    println!("  activating...");
    let manifest_toml = std::fs::read_to_string(&args.manifest)?;
    ssh::activate(&server, app_name, &manifest_toml)?;

    println!("deployed {app_name} to {server}");

    // Cleanup local tarball
    let _ = std::fs::remove_file(&tarball);

    Ok(())
}

/// Deploy using remote build: upload source, then let `sudo vela _deploy`
/// handle the build + activation on the server (runs as root via scoped sudo).
fn deploy_remote_build(
    manifest_path: &Path,
    _manifest: &Manifest,
    server: &str,
    app_name: &str,
    _build: &crate::config::BuildConfig,
) -> Result<()> {
    println!("deploying {app_name} to {server} (remote build)");

    // 1. Upload source via git archive → deploy tarball location
    //    _deploy will detect [build] in the manifest and treat it as source.
    println!("  uploading source...");
    ssh::upload_source(server, app_name)?;

    // 2. Activate via sudo vela _deploy — handles build + deploy as root
    println!("  building & activating on server...");
    let manifest_toml = std::fs::read_to_string(manifest_path)?;
    ssh::activate(server, app_name, &manifest_toml)?;

    println!("deployed {app_name} to {server}");

    Ok(())
}

pub fn status(args: StatusArgs) -> Result<()> {
    let server = resolve_server(args.server, &args.manifest)?;
    if args.json {
        ssh::run_vela(&server, &["apps", "--json"])?;
    } else {
        ssh::run_vela(&server, &["apps", "--verbose"])?;
    }
    Ok(())
}

pub fn logs(args: LogsArgs) -> Result<()> {
    let server = resolve_server(args.server, &args.manifest)?;
    let lines = args.lines.to_string();
    let mut cmd = vec!["_logs", &args.app, "-n", &lines];
    if args.follow {
        cmd.push("-f");
    }
    ssh::run_vela_interactive(&server, &cmd)?;
    Ok(())
}

pub fn rollback(args: RollbackArgs) -> Result<()> {
    let server = resolve_server(args.server, &args.manifest)?;
    let app_name = args
        .app
        .or_else(|| Manifest::load(&args.manifest).ok().map(|m| m.app.name))
        .context("specify app name or have a Vela.toml")?;

    println!("rolling back {app_name} on {server}");
    ssh::run_vela(&server, &["_rollback", &app_name])?;
    Ok(())
}

pub fn secret(args: SecretArgs) -> Result<()> {
    match args.action {
        SecretAction::Set {
            app,
            key,
            server,
            manifest,
        } => {
            check_secret_app_arg(&app)?;
            let (key, value) = match key.split_once('=') {
                Some((key, value)) => (key.to_string(), value.to_string()),
                None => {
                    let value = read_secret_value(&key)?;
                    (key, value)
                }
            };
            let server = resolve_server(server, &manifest)?;
            // The value goes over stdin: sudo logs the command line. The line
            // ending tells an empty value from no value at all.
            let input = format!("{value}\n");
            ssh::run_vela_with_input(&server, &["_secret", "set", &app, &key], input.as_bytes())?;
        }
        SecretAction::List {
            app,
            server,
            manifest,
        } => {
            check_secret_app_arg(&app)?;
            let server = resolve_server(server, &manifest)?;
            ssh::run_vela(&server, &["_secret", "list", &app])?;
        }
        SecretAction::Remove {
            app,
            key,
            server,
            manifest,
        } => {
            check_secret_app_arg(&app)?;
            let server = resolve_server(server, &manifest)?;
            ssh::run_vela(&server, &["_secret", "remove", &app, &key])?;
        }
    }
    Ok(())
}

/// Catch a missing app name (`vela secret set KEY=VALUE ...`) before connecting.
fn check_secret_app_arg(app: &str) -> Result<()> {
    if app.contains('=') {
        anyhow::bail!("'{app}' is not an app name; usage: vela secret set <app> KEY");
    }
    Ok(())
}

/// Read a secret value from stdin: one line typed at a prompt with echo off,
/// or everything piped in.
fn read_secret_value(key: &str) -> Result<String> {
    let stdin = std::io::stdin();
    let mut input = String::new();
    if stdin.is_terminal() {
        eprint!("value for {key}: ");
        let _ = std::process::Command::new("stty").arg("-echo").status();
        let read = stdin.read_line(&mut input);
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
        read.context("failed to read secret value")?;
    } else {
        stdin
            .lock()
            .read_to_string(&mut input)
            .context("failed to read secret value from stdin")?;
    }
    parse_secret_value(key, &input)
}

/// One line without its line ending; empty and multi-line values are refused.
fn parse_secret_value(key: &str, input: &str) -> Result<String> {
    let value = input.strip_suffix('\n').unwrap_or(input);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if value.is_empty() {
        anyhow::bail!("no value for {key} on stdin (use {key}= to set an empty value)");
    }
    if value.contains(['\n', '\r']) {
        anyhow::bail!("secret value for {key} must be a single line");
    }
    Ok(value.to_string())
}

pub fn backup(args: BackupArgs) -> Result<()> {
    let server = resolve_server(args.server, &args.manifest)?;
    println!("running backup on {server}");
    ssh::run_vela(&server, &["_backup"])?;
    Ok(())
}

fn resolve_server(server: Option<String>, manifest_path: &Path) -> Result<String> {
    if let Some(s) = server {
        return Ok(s);
    }
    let manifest = Manifest::load(manifest_path)?;
    manifest
        .deploy
        .server
        .context("no server specified (use --server or set deploy.server in Vela.toml)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_app_arg_rejects_key_value_pair() {
        assert!(check_secret_app_arg("SECRET_KEY_BASE=abc").is_err());
        assert!(check_secret_app_arg("cyanea").is_ok());
    }

    #[test]
    fn secret_value_strips_one_line_ending() {
        assert_eq!(parse_secret_value("K", "s3cr=t\n").unwrap(), "s3cr=t");
        assert_eq!(parse_secret_value("K", "s3cr3t\r\n").unwrap(), "s3cr3t");
        assert_eq!(parse_secret_value("K", "s3cr3t").unwrap(), "s3cr3t");
        assert_eq!(parse_secret_value("K", " pad ").unwrap(), " pad ");
    }

    #[test]
    fn secret_value_rejects_empty_and_multi_line() {
        assert!(parse_secret_value("K", "").is_err());
        assert!(parse_secret_value("K", "\n").is_err());
        assert!(parse_secret_value("K", "a\nb\n").is_err());
    }
}
