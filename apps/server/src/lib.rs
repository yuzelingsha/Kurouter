//! The local service: gateway, web manager, MCP and the command line. The
//! server binary runs it alone, the desktop window hosts it in its own process.
mod credentials;
mod host;
mod mcp;
mod plugin_cli;
mod tunnels;
pub mod update;
mod web;
use anyhow::{Context, Result, bail};
use kurouter_core::{
    AppConfig, Gateway, Store,
    config::data_dir,
    oauth::{AccountKind, Accounts},
    tool_config::{self, ToolKind, ToolTarget},
};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

pub use host::Host;

const HELP: &str = "Kurouter - native Rust local AI gateway

Usage: kurouter [COMMAND] [--data-dir PATH] [--config FILE]

Commands:
  plugin new <proxy|python|rust> <id> [DIR]  Start a plugin: proxy puts an existing service behind the gateway
  plugin check FILE.json [--call MODEL] [--account FILE.json [--refresh] [--action ID]] [--trace]
                    Check a trusted local plugin. Offline, or with a real account and network.
                    --login [--site ID] --account NEW.json signs in first and saves the account there
                    --refresh renews the account and writes it back, --trace shows what the plugin prints
                    --online calls the real service of a plugin that needs no account
  plugin install FILE.json --channel-dir DIR [--program-dir DIR]  Check and publish a version
  plugin list --channel-dir DIR        List local channel manifests
  plugin remove ID --channel-dir DIR   Move the manifest to the sibling removed directory
  cpa-preview Preview a local CPA YAML + auth directory, without writes or network
  cpa-import  Merge the CPA configuration into an offline Kurouter data directory
  run         Start gateway + Web manager, reload saved routes without interrupting streams
  mcp         Serve management tools on stdio for run/web (--read-only disables changes)
  admin-key   Privately display the Web login key for an initialized data directory
  serve       Run on 127.0.0.1 (default); Ctrl+C stops all requests
  web         Run the local management service at http://127.0.0.1:8318 (--web-port PORT)
  init        Create encrypted configuration and a local gateway API key [--gateway-port PORT]
  set-gateway-port DATA_DIR REVISION OLD_PORT NEW_PORT
              Change only the saved inference port while the managed server is stopped
  check       Validate configuration, including environment secret references
  import      Save --config FILE, backing up the previous configuration
  restore     Restore the previous saved configuration
  models      List enabled public models and their protocol
  key         Privately display the gateway key from an existing installation or --config
  login-antigravity  Sign in through Google's official authorization page
  login-chatgpt     Sign in through OpenAI's official authorization page
  accounts          List saved official accounts (no tokens)
  credentials-export  Export official accounts and API suppliers as JSON
  credentials-preview Preview a JSON credential file without importing
  credentials-import  Merge JSON credentials, preserving existing entries
  account-models    Fetch official models; requires --account ID
  account-test      Test official inference; --account ID [--model NATIVE_ID]
  account-enable    Enable an account; requires --account ID
  account-disable   Disable an account; requires --account ID
  account-delete    Revoke and delete an account; requires --account ID
  tool-list         Detect coding-tool files and list encrypted backup IDs
  tool-switch       Back up and switch --tool using --model; defaults to the local gateway
  tool-restore      Restore --backup ID without overwriting later file edits
  wsl-list          List installed WSL distributions (Windows only)
  wsl-run           Bridge a WSL loopback port to the running Windows gateway
  wsl-disable       Disable automatic WSL connection on the next gateway start
  tunnel-info       Show stored tunnel configuration and detect cloudflared
  tunnel-config     Save encrypted tunnel settings; does not start a tunnel
  tunnel-restore    Restore previous encrypted tunnel settings
  tunnel-install    Download verified official cloudflared; requires --yes
  tunnel-run        Run a connector for an already-running local gateway; Ctrl+C stops it

CPA import: --config FILE.yaml [--auth-dir DIR] [--catalog FILE.json]
  [--gateway-port PORT] [--skip-clients] [--allow-partial] [--update-existing]
  --update-existing uses source credentials and enablement for matching identities.
  --catalog is a local /v1/models JSON response. No plugins run during import.
  --codex-catalog FILE.json imports trusted public /v1/models?client_version= metadata.
  Source listener and administration secrets are never inherited.
run/web: --sync-cpa-keys FILE.yaml mirrors only downstream keys.
  KUROUTER_TAILSCALE_IP=IPv4 adds a direct inference listener on the host's
  Tailscale address using the same port as the loopback gateway. The manager stays local.
  KUROUTER_LISTEN=0.0.0.0 listens on all interfaces, for containers. Default 127.0.0.1.
  --no-refresh suppresses host-initiated OAuth rotation when running alongside CPA.
  Linux: --follow-cpa /run/observer.sock follows the private read-only projection.
  Linux: chatgpt-handoff inspect|take|return DATA_DIR PRIVATE_DIR (one detached account).

Credential flags: --credentials FILE.json. Supports Antigravity account JSON.
Export/import include linked model routes; gateway key/tunnel token are excluded.
Optionally select a single --account ID or API --provider ID. Default: all entries.

Tunnel flags: --tunnel named|quick, --public-url https://DOMAIN,
  --tunnel-token-env VARIABLE (read token without putting it in command arguments),
  --cloudflared ABSOLUTE_PATH, --clear-tunnel-token, --yes (install confirmation).
serve --tunnel named|quick starts a connector with the gateway. Default: no tunnel.
serve --request-log emits bounded metadata-only request diagnostics to stderr.

Tool flags: --tool claude|codex, --tools-home PATH, --wsl DISTRIBUTION (Windows only),
  --model NAME, --provider ID (optional direct API-key supplier),
  --backup ID,
  --no-subtask-model (leave Claude subtask model choices unchanged).

WSL: tool-list/switch/restore --wsl Ubuntu target Linux configuration.
WSL ports are assigned per distribution, starting at Windows port + 1; loopback only.
Switching a WSL tool to the local gateway enables its bridge on the next gateway start.
wsl-run --wsl Ubuntu connects to an already-running gateway; Ctrl+C closes the bridge.

--config FILE supplies a JSON configuration for serve/check/models/key.
It is not saved unless the import command is used.
Keys may use env:VARIABLE_NAME. No credentials are printed during serve.
run/web use the saved configuration and admin-key. --web-port sets the management port.
run/web accept --channel-dir /trusted/packages or repeated --plugin /absolute/path/to/trusted-plugin.so arguments.
mcp connects only to this local manager, using the same --data-dir and --web-port.
";

/// The whole command line, including the helper processes the service starts
/// from its own executable.
pub fn cli() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == "plugin") {
        return plugin_cli::run(&args[2..]);
    }
    if args.get(1).is_some_and(|a| a == "set-gateway-port") {
        anyhow::ensure!(
            args.len() == 6,
            "set-gateway-port DATA_DIR REVISION OLD_PORT NEW_PORT"
        );
        let revision: i64 = args[3].to_str().context("Invalid revision")?.parse()?;
        let old: u16 = args[4].to_str().context("Invalid old port")?.parse()?;
        let new: u16 = args[5].to_str().context("Invalid new port")?.parse()?;
        let saved = Store::set_gateway_port(std::path::Path::new(&args[2]), revision, old, new)?;
        println!("Gateway port {old} -> {new}, revision {saved}");
        return Ok(());
    }
    if args.get(1).is_some_and(|a| a == "--internal-native-worker") {
        return kurouter_core::plugins::native_worker(std::path::Path::new(
            args.get(2).context("Missing plug-in path")?,
        ));
    }
    #[cfg(target_os = "linux")]
    if let Some(kind) = args.get(1).and_then(|s| s.to_str()).filter(|s| s.ends_with("-handoff")) {
        anyhow::ensure!(
            args.len() == 5,
            "{kind} inspect|take|return DATA_DIR PRIVATE_DIR"
        );
        return kurouter_core::plugins::account_handoff(
            kind,
            args[2].to_str().unwrap_or(""),
            &PathBuf::from(&args[3]),
            &PathBuf::from(&args[4]),
        );
    }
    #[cfg(target_os = "linux")]
    if args.get(1).is_some_and(|arg| arg == "cpa-observer-scope") {
        anyhow::ensure!(args.len() == 3, "cpa-observer-scope DATA_DIR");
        return kurouter_core::cpa::observe::write_scope(&PathBuf::from(&args[2]));
    }
    #[cfg(target_os = "linux")]
    if args.get(1).is_some_and(|arg| arg == "cpa-observer") {
        anyhow::ensure!(
            args.len() == 5,
            "cpa-observer CONFIG AUTH_DIR SCOPE requires a systemd socket"
        );
        return kurouter_core::cpa::observe::serve(
            kurouter_core::cpa::Options {
                path: PathBuf::from(&args[2]),
                auth_dir: Some(PathBuf::from(&args[3])),
                ..Default::default()
            },
            &PathBuf::from(&args[4]),
        );
    }
    if args.iter().any(|v| v == "--plugin" || v == "--channel-dir") {
        let root = args
            .windows(2)
            .rev()
            .find(|a| a[0] == "--data-dir")
            .map(|a| PathBuf::from(&a[1]))
            .unwrap_or_else(data_dir);
        // Some libraries read their paths from the environment, which can only
        // be prepared before Tokio or any third-party runtime starts.
        kurouter_core::plugins::isolate(&root)?;
    }
    run()
}
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn run() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--internal-response-worker") => {
            let args: Vec<_> = std::env::args_os().collect();
            anyhow::ensure!(args.len() == 4, "Invalid response worker invocation");
            return kurouter_core::gateway::run_response_worker(
                PathBuf::from(&args[2]),
                args[3].to_str().unwrap_or(""),
            )
            .await;
        }
        Some("--internal-tools") => return tool_config::wsl_helper_main(),
        Some("--internal-wsl-relay") => {
            let port = std::env::args()
                .nth(2)
                .context("Missing relay port")?
                .parse()?;
            return kurouter_core::wsl::relay_helper(port).await;
        }
        _ => {}
    }
    let mut command = "serve".to_owned();
    let mut read_only = false;
    let mut plugins = Vec::new();
    let mut channel_dir = None;
    let mut cpa = kurouter_core::cpa::Options::default();
    let mut sync_keys = None;
    let mut no_refresh = false;
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut follow = false;
    let mut explicit_no_refresh = false;
    let mut directory = data_dir();
    let mut config_path = None;
    let mut account_id = None;
    let mut tools_home = tool_config::home_dir();
    let mut tools_home_explicit = false;
    let mut wsl_distribution = None;
    let mut tool = None;
    let mut tool_model = None;
    let mut tool_provider = None;
    let mut backup_id = None;
    let mut claude_subtasks = true;
    let mut tunnel_args = tunnels::Args::default();
    let mut request_logging = false;
    let mut web_port = None;
    let mut credential_args = credentials::Args::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("Kurouter {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--data-dir" => {
                directory = PathBuf::from(args.next().context("--data-dir requires a path")?)
            }
            "--read-only" => read_only = true,
            "--auth-dir" => {
                cpa.auth_dir = Some(PathBuf::from(
                    args.next().context("Missing --auth-dir path")?,
                ))
            }
            "--catalog" => {
                cpa.catalog = Some(PathBuf::from(
                    args.next().context("Missing --catalog path")?,
                ))
            }
            "--codex-catalog" => {
                cpa.codex_catalog = Some(PathBuf::from(
                    args.next().context("Missing --codex-catalog path")?,
                ))
            }
            "--gateway-port" => {
                cpa.gateway_port = Some(args.next().context("Missing gateway port")?.parse()?)
            }
            "--skip-clients" => cpa.skip_clients = true,
            "--allow-partial" => cpa.allow_partial = true,
            "--update-existing" => cpa.update_existing = true,
            #[cfg(target_os = "linux")]
            "--follow-cpa" => {
                anyhow::ensure!(sync_keys.is_none(), "Choose a single client source");
                let path = PathBuf::from(args.next().context("Missing observer socket")?);
                anyhow::ensure!(
                    path.is_absolute() && path.extension().is_some_and(|ext| ext == "sock"),
                    "Expected an absolute .sock path"
                );
                sync_keys = Some(path);
                follow = true;
                no_refresh = true;
            }
            "--sync-cpa-keys" => {
                anyhow::ensure!(sync_keys.is_none(), "Choose a single client source");
                sync_keys = Some(PathBuf::from(
                    args.next().context("Missing --sync-cpa-keys path")?,
                ))
            }
            "--no-refresh" => {
                no_refresh = true;
                explicit_no_refresh = true;
            }
            "--channel-dir" => {
                anyhow::ensure!(
                    channel_dir.is_none(),
                    "Only one channel directory may be selected"
                );
                channel_dir = Some(PathBuf::from(args.next().context("Missing --channel-dir")?));
            }
            "--plugin" => plugins.push(PathBuf::from(
                args.next()
                    .context("--plugin requires an absolute library path")?,
            )),
            "--web-port" => {
                web_port = Some(
                    args.next()
                        .context("--web-port requires a port")?
                        .parse::<u16>()?,
                );
            }
            "--config" => {
                config_path = Some(PathBuf::from(
                    args.next().context("--config requires a path")?,
                ))
            }
            "--account" => {
                account_id = Some(args.next().context("--account requires an account ID")?)
            }
            "--tools-home" => {
                tools_home = PathBuf::from(args.next().context("--tools-home requires a path")?);
                tools_home_explicit = true;
            }
            "--wsl" => {
                anyhow::ensure!(
                    cfg!(windows),
                    "Use --wsl from the Windows build; Linux tools are managed natively"
                );
                let name = args.next().context("--wsl requires a distribution")?;
                kurouter_core::wsl::validate_distribution(&name)?;
                wsl_distribution = Some(name);
            }
            "--tool" => {
                tool = Some(ToolKind::parse(
                    &args.next().context("--tool requires a name")?,
                )?)
            }
            "--model" => tool_model = Some(args.next().context("--model requires a name")?),
            "--provider" => tool_provider = Some(args.next().context("--provider requires an ID")?),
            "--backup" => backup_id = Some(args.next().context("--backup requires an ID")?),
            "--no-subtask-model" => claude_subtasks = false,
            "--request-log" => request_logging = true,
            "--credentials" => {
                credential_args.path = Some(PathBuf::from(
                    args.next().context("--credentials requires a file path")?,
                ))
            }
            "--tunnel" => {
                tunnel_args.mode = Some(match args.next().as_deref() {
                    Some("named") => kurouter_core::tunnel::Mode::Named,
                    Some("quick") => kurouter_core::tunnel::Mode::Quick,
                    _ => bail!("--tunnel requires named or quick"),
                });
            }
            "--public-url" => {
                tunnel_args.public_url =
                    Some(args.next().context("--public-url requires HTTPS URL")?)
            }
            "--cloudflared" => {
                tunnel_args.executable = Some(PathBuf::from(
                    args.next().context("--cloudflared requires path")?,
                ))
            }
            "--tunnel-token-env" => {
                tunnel_args.token_env = Some(
                    args.next()
                        .context("--tunnel-token-env requires variable name")?,
                )
            }
            "--clear-tunnel-token" => tunnel_args.clear_token = true,
            "--yes" => tunnel_args.confirm_install = true,
            "tunnel-info" | "tunnel-config" | "tunnel-restore" | "tunnel-install"
            | "tunnel-run" => command = arg,
            "tool-list" | "tool-switch" | "tool-restore" => command = arg,
            "wsl-list" | "wsl-run" | "wsl-disable" => command = arg,
            "credentials-export" | "credentials-preview" | "credentials-import" => command = arg,
            "cpa-preview" | "cpa-import" | "run" | "admin-key" | "mcp" | "web" | "serve"
            | "init" | "check" | "import" | "restore" | "models" | "key" => command = arg,
            "login-antigravity" | "login-chatgpt" | "accounts" | "account-models"
            | "account-test" | "account-enable" | "account-disable" | "account-delete" => {
                command = arg
            }
            _ => bail!("Unknown argument. Use --help for usage"),
        }
    }
    let (writer, _logging) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(128)
        .lossy(true)
        .finish(std::io::stderr());
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(if request_logging {
            tracing::Level::INFO
        } else {
            tracing::Level::WARN
        })
        .with_writer(writer)
        .init();
    anyhow::ensure!(
        !(explicit_no_refresh && follow),
        "--no-refresh and --follow-cpa have different ownership policies, choose one"
    );
    anyhow::ensure!(!read_only || command == "mcp", "--read-only requires mcp");
    anyhow::ensure!(
        (plugins.is_empty() && channel_dir.is_none())
            || (matches!(command.as_str(), "run" | "web")
                && (plugins.is_empty() || channel_dir.is_none())),
        "--plugin requires run or web"
    );
    anyhow::ensure!(
        (sync_keys.is_none() && !no_refresh) || matches!(command.as_str(), "run" | "web"),
        "--sync-cpa-keys and --no-refresh require run/web"
    );
    if matches!(command.as_str(), "cpa-preview" | "cpa-import") {
        cpa.path = config_path.context("Provide --config /path/to/config.yaml")?;
        anyhow::ensure!(
            web_port.is_none() && tunnel_args.mode.is_none(),
            "Use --gateway-port for CPA import"
        );
        let report = tokio::task::spawn_blocking(move || {
            kurouter_core::cpa::migrate(&directory, cpa, command == "cpa-import")
        })
        .await??;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    anyhow::ensure!(
        cpa.auth_dir.is_none()
            && cpa.catalog.is_none()
            && cpa.codex_catalog.is_none()
            && (cpa.gateway_port.is_none() || command == "init")
            && !cpa.skip_clients
            && !cpa.allow_partial
            && !cpa.update_existing,
        "CPA import options require cpa-preview or cpa-import"
    );
    if matches!(command.as_str(), "run" | "web" | "mcp" | "admin-key") {
        anyhow::ensure!(
            config_path.is_none() && tunnel_args.mode.is_none(),
            "Management commands use the saved configuration and a separate loopback listener"
        );
        let port = web_port.unwrap_or(8318);
        if command == "mcp" {
            return mcp::stdio(directory, port, read_only).await;
        }
        if command == "admin-key" {
            // An explicit init can precede the first manager launch. Allow it to
            // acquire its initial policy, but never initialize a mistyped path.
            let key = tokio::task::spawn_blocking(move || {
                Store::open_existing(&directory)?.admin_key()
            })
            .await??;
            println!("{key}");
            return Ok(());
        }
        let data = directory.clone();
        let store = Arc::new(tokio::task::spawn_blocking(move || Store::open(&directory)).await??);
        let quit = CancellationToken::new();
        let signal = quit.clone();
        tokio::spawn(async move {
            let _ = shutdown_signal().await;
            signal.cancel();
        });
        web::serve(web::Launch {
            store,
            port,
            other_port: false,
            request_logging,
            auto: command == "run",
            plugins,
            channel_dir,
            sync_keys,
            no_refresh,
            follow,
            ready: None,
            quit,
        })
        .await?;
        return match update::ready() {
            Some(ready) => tokio::task::spawn_blocking(move || ready.replace(&data)).await?,
            None => Ok(()),
        };
    }
    anyhow::ensure!(web_port.is_none(), "--web-port requires run, web or mcp");
    let imported = if let Some(path) = config_path {
        let config = tokio::task::spawn_blocking(move || -> Result<AppConfig> {
            let file = std::fs::File::open(path).context("Open configuration file")?;
            let config: AppConfig = serde_json::from_reader(std::io::Read::take(file, 1024 * 1024))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Invalid configuration JSON at line {}, column {}",
                        e.line(),
                        e.column()
                    )
                })?;
            config.validate()?;
            Ok(config)
        })
        .await??;
        Some(config)
    } else {
        None
    };
    let needs_store = command.starts_with("credentials-")
        || command.starts_with("tunnel-")
        || (command.starts_with("tool-") || command.starts_with("wsl-"))
        || imported.is_none()
        || matches!(
            command.as_str(),
            "import"
                | "restore"
                | "init"
                | "serve"
                | "login-antigravity"
                | "login-chatgpt"
                | "accounts"
                | "account-models"
                | "account-test"
                | "account-enable"
                | "account-disable"
                | "account-delete"
        );
    let store = if needs_store {
        let dir = directory.clone();
        let open = if command == "key" {
            Store::open_existing
        } else {
            Store::open
        };
        Some(Arc::new(tokio::task::spawn_blocking(move || open(&dir)).await??))
    } else {
        None
    };
    if command.starts_with("credentials-") {
        anyhow::ensure!(
            imported.is_none(),
            "Credential commands use saved local configuration; do not pass --config"
        );
        return credentials::command(
            &command,
            store.context("Missing credential storage")?,
            credential_args,
            account_id,
            tool_provider,
        )
        .await;
    }
    if command.starts_with("tunnel-") {
        return tunnels::command(
            &command,
            store.context("Missing tunnel storage")?,
            &directory,
            imported,
            tunnel_args,
        )
        .await;
    }
    if command.starts_with("wsl-") {
        let store = store.context("Missing WSL settings storage")?;
        match command.as_str() {
            "wsl-list" => {
                anyhow::ensure!(cfg!(windows), "Run WSL management from the Windows build");
                let saved_store = store.clone();
                let registered =
                    tokio::task::spawn_blocking(move || saved_store.wsl_distributions()).await??;
                for name in kurouter_core::wsl::distributions().await? {
                    println!("{name}\tauto_connect={}", registered.contains(&name));
                }
            }
            "wsl-disable" => {
                let name = wsl_distribution.context("--wsl is required")?;
                tokio::task::spawn_blocking(move || store.disable_wsl(&name)).await??;
                println!(
                    "WSL automatic connection disabled. Restart a running gateway to close its existing bridge."
                );
            }
            "wsl-run" => {
                let name = wsl_distribution.context("--wsl is required")?;
                let config = match imported {
                    Some(config) => config,
                    None => {
                        let store = store.clone();
                        tokio::task::spawn_blocking(move || store.load())
                            .await??
                            .config
                    }
                };
                let links = kurouter_core::wsl::Links::default();
                let saved_store = store.clone();
                let saved_name = name.clone();
                let slot = tokio::task::spawn_blocking(move || saved_store.enable_wsl(&saved_name))
                    .await??;
                links.connect(&name, config.settings.port, slot).await?;
                println!(
                    "WSL {name} listening on 127.0.0.1:{}; Ctrl+C stops the bridge.",
                    kurouter_core::wsl::relay_port(config.settings.port, slot)
                );
                let result = tokio::select! { result = shutdown_signal() => result, result = links.wait_disconnected() => result };
                links.stop().await;
                result?;
            }
            _ => unreachable!(),
        }
        return Ok(());
    }
    if command.starts_with("tool-") {
        let store = store.context("Missing tool backup storage")?;
        let target = ToolTarget {
            home: if wsl_distribution.is_some() && !tools_home_explicit {
                PathBuf::new()
            } else {
                tools_home
            },
            distribution: wsl_distribution,
        };
        match command.as_str() {
            "tool-list" => {
                let overview = target.inspect(&store).await?;
                println!(
                    "Environment: {} | Home: {}",
                    target.distribution.as_deref().unwrap_or("native"),
                    overview.home.display()
                );
                for item in overview.tools {
                    println!(
                        "{}\tconfigured={}\tcommand_found={}",
                        item.kind.label(),
                        item.configured,
                        item.command_found
                    );
                    for path in item.files {
                        println!("  {}", path.display());
                    }
                    if let Some(conflict) = item.conflict {
                        println!("  Conflict: {conflict}");
                    }
                }
                for backup in overview.backups {
                    println!(
                        "backup={}\t{}\t{}\t{}",
                        backup.id,
                        backup.kind.label(),
                        backup.status,
                        backup.label
                    );
                }
            }
            "tool-switch" => {
                let kind = tool.context("--tool is required")?;
                let protocol = kind.protocols()[0];
                let config = match imported {
                    Some(config) => config,
                    None => {
                        let store = store.clone();
                        tokio::task::spawn_blocking(move || store.load())
                            .await??
                            .config
                    }
                };
                let mut profile = tool_config::profile(
                    &config,
                    kind,
                    protocol,
                    tool_provider.as_deref(),
                    tool_model.as_deref().context("--model is required")?,
                    claude_subtasks,
                )?;
                if tool_provider.is_none() {
                    if let Some(distribution) = &target.distribution {
                        let saved_store = store.clone();
                        let name = distribution.clone();
                        let slot =
                            tokio::task::spawn_blocking(move || saved_store.enable_wsl(&name))
                                .await??;
                        let port = kurouter_core::wsl::relay_port(config.settings.port, slot);
                        profile.base_url = tool_config::endpoint(
                            kind,
                            &format!("http://127.0.0.1:{port}"),
                            protocol,
                        )?;
                    }
                }
                match target.apply(&store, kind, profile).await? {
                    Some(id) => println!(
                        "{} configured. Encrypted backup: {id}. Restart the tool.",
                        kind.label()
                    ),
                    None => println!("{} already uses this configuration.", kind.label()),
                }
                if target.distribution.is_some() && tool_provider.is_none() {
                    println!("Start/restart the Windows gateway or run wsl-run to connect WSL.");
                }
            }
            "tool-restore" => {
                target
                    .restore(
                        &store,
                        backup_id.as_deref().context("--backup is required")?,
                    )
                    .await?;
                println!("Original tool configuration restored. Restart the tool.");
            }
            _ => unreachable!(),
        }
        return Ok(());
    }
    let saved = if let Some(store) = &store {
        let store = store.clone();
        Some(tokio::task::spawn_blocking(move || store.load()).await??)
    } else {
        None
    };
    if command.starts_with("login-") || command == "accounts" || command.starts_with("account-") {
        let accounts = Accounts::new(store.clone().context("Missing account storage")?)?;
        match command.as_str() {
            "login-antigravity" | "login-chatgpt" => {
                let kind = if command == "login-antigravity" {
                    AccountKind::Antigravity
                } else {
                    AccountKind::Chatgpt
                };
                let cancel = CancellationToken::new();
                let login = accounts.begin(kind, account_id, cancel.clone()).await?;
                println!(
                    "Open this official authorization URL in a browser on this computer:\n{}",
                    login.authorization_url()
                );
                let account = tokio::select! {
                    result = accounts.finish(login) => result?,
                    _ = shutdown_signal() => { cancel.cancel(); bail!("Login cancelled"); }
                };
                println!(
                    "Signed in: {}\t{}\tID={}",
                    account.kind.label(),
                    account.email,
                    account.id
                );
            }
            "accounts" => {
                for account in accounts.list().await? {
                    println!(
                        "{}\t{}\t{}\tenabled={}\tlogin_required={}\tinference_authorized={}",
                        account.id,
                        account.kind.label(),
                        account.email,
                        account.enabled,
                        account.needs_login,
                        account.can_infer
                    );
                }
            }
            "account-models" => {
                for model in accounts
                    .models(account_id.as_deref().context("--account ID is required")?)
                    .await?
                {
                    println!("{}\t{}", model.id, model.name);
                }
            }
            "account-test" => {
                let result = accounts
                    .check_connection(
                        account_id.as_deref().context("--account ID is required")?,
                        tool_model.as_deref(),
                    )
                    .await?;
                println!("Connection OK: {}\t{} ms", result.model, result.elapsed_ms);
            }
            "account-enable" | "account-disable" => {
                accounts
                    .enable(
                        account_id.as_deref().context("--account ID is required")?,
                        command == "account-enable",
                    )
                    .await?;
                println!("Account updated.");
            }
            "account-delete" => {
                let revoked = accounts
                    .delete(account_id.as_deref().context("--account ID is required")?)
                    .await?;
                println!(
                    "Local account removed. Official revocation confirmed: {revoked}. Remove its provider/routes from configuration before restarting."
                );
            }
            _ => unreachable!(),
        }
        return Ok(());
    }
    if command == "import" {
        let config = imported.context("import requires --config FILE")?;
        let revision = saved.context("Missing saved configuration")?.revision;
        let store = store.context("Missing configuration storage")?;
        tokio::task::spawn_blocking(move || store.save(&config, revision)).await??;
        println!(
            "Saved encrypted configuration. Previous configuration is available via restore. Restart a running gateway to apply changes."
        );
        return Ok(());
    }
    if command == "restore" {
        let revision = saved.context("Missing saved configuration")?.revision;
        let store = store.context("Missing configuration storage")?;
        tokio::task::spawn_blocking(move || store.restore_previous(revision)).await??;
        println!("Restored previous configuration. Restart a running gateway to apply changes.");
        return Ok(());
    }
    if command == "init"
        && let Some(port) = cpa.gateway_port
    {
        anyhow::ensure!(
            port != 0 && imported.is_none(),
            "需要有效的初始端口，不可同时导入配置"
        );
        let initial = saved.context("缺少初始配置")?;
        let db = store.context("缺少数据目录")?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut cfg = initial.config;
            anyhow::ensure!(
                initial.revision == 0
                    && cfg.providers.is_empty()
                    && cfg.routes.is_empty()
                    && db.account_summaries()?.is_empty(),
                "仅能为新目录设置初始端口"
            );
            cfg.settings.port = port;
            cfg.validate()?;
            db.save(&cfg, initial.revision)?;
            Ok(())
        })
        .await??;
        println!("Initialized encrypted configuration on port {port}");
        return Ok(());
    }
    let config = imported
        .or_else(|| saved.map(|s| s.config))
        .context("No configuration")?;
    if command == "init" {
        println!(
            "Initialized encrypted configuration in {}",
            directory.display()
        );
        println!(
            "Start run or the desktop to add providers. Use admin-key for Web login and key for the default gateway key."
        );
        return Ok(());
    }
    let config = config.resolve_environment()?;
    match command.as_str() {
        "check" => println!(
            "Configuration is valid: {} providers, {} model routes",
            config.providers.len(),
            config.routes.len()
        ),
        "key" => println!("{}", config.gateway_key),
        "models" => {
            for route in config.routes.iter().filter(|r| r.enabled) {
                if let Some(provider) = config
                    .providers
                    .iter()
                    .find(|p| p.id == route.provider_id && p.enabled)
                {
                    println!(
                        "{}\t{}\t{}\t{}\tpriority={}",
                        route.public_model,
                        provider.protocol_labels(),
                        provider.name,
                        route.upstream_model,
                        route.priority
                    );
                }
            }
        }
        "serve" => {
            let store = store.context("Missing account storage")?;
            let accounts = Accounts::new(store.clone())?;
            let mut running = Gateway::start_with_accounts(config, accounts).await?;
            for error in running
                .wsl
                .start_registered(&store, running.address.port())
                .await
            {
                eprintln!("WSL: {error}");
            }
            if request_logging {
                running.gateway.stats.enable_request_logging();
            }
            println!(
                "Kurouter listening on http://{} (loopback only)",
                running.address
            );
            println!(
                "OpenAI: /v1/chat/completions | Claude: /v1/messages | ChatGPT: /v1/responses | Antigravity: /v1beta/models/{{model}}:generateContent | Models: /v1/models"
            );
            let stats = running.gateway.stats.clone();
            let tunnel = if tunnel_args.mode.is_some() {
                let settings = tunnels::settings(store, &tunnel_args).await?;
                Some(
                    kurouter_core::tunnel::RunningTunnel::start(
                        settings,
                        directory,
                        running.address.port(),
                    )
                    .await?,
                )
            } else {
                None
            };
            let result = if let Some(tunnel) = &tunnel {
                tokio::select! {result=shutdown_signal()=>result,result=running.wait()=>result,result=tunnels::watch(tunnel)=>result}
            } else {
                tokio::select! {result=shutdown_signal()=>result,result=running.wait()=>result}
            };
            let tunnel_stopped = if let Some(tunnel) = tunnel {
                tunnel.stop().await
            } else {
                Ok(())
            };
            running.stop().await?;
            result?;
            tunnel_stopped?;
            println!(
                "Stopped. Session statistics: {}",
                serde_json::to_string(&stats.snapshot())?
            );
        }
        _ => unreachable!(),
    }
    Ok(())
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => { result?; }, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
