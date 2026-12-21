use ai_pod::{
    cli, commands_cli, config, container, credentials, egress, env_files_cli, image, mount_cli,
    playwright, runtime, server, services_cli, update, workspace,
};

use anyhow::{Context, Result};
use clap::Parser;
use colored::Colorize;
use std::path::Path;

use cli::{
    AllowedAction, Cli, Command, CommandsAction, EgressAction, EnvFilesAction, MaskAction,
    MountAction, ServicesAction,
};
use config::AppConfig;
use mount_cli::MountScope;
use runtime::ContainerRuntime;

/// Validate a mask target: must be a single top-level directory name, not a
/// hidden dir or path traversal, and must only contain characters that are
/// already legal in a podman/docker volume name suffix.
fn validate_mask_dir(dir: &str) -> Result<()> {
    if dir.is_empty() {
        anyhow::bail!("Directory name must not be empty");
    }
    if dir == "." || dir == ".." {
        anyhow::bail!("Directory name must not be '.' or '..'");
    }
    if dir.starts_with('.') {
        anyhow::bail!("Directory name must not start with '.'");
    }
    if dir.contains('/') || dir.contains('\\') {
        anyhow::bail!("Directory name must be a single top-level segment (no slashes)");
    }
    if !dir
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        anyhow::bail!(
            "Directory name may only contain ASCII letters, digits, '_', '-' or '.'"
        );
    }
    Ok(())
}

/// `--playwright` drives a browser on the host, outside the egress filter.
/// Warn and require confirmation before launching with both. Returns false if
/// the user declined.
fn confirm_playwright_with_egress(config: &AppConfig, workspace: &Path, playwright: bool) -> Result<bool> {
    if !playwright {
        return Ok(true);
    }
    let hash = workspace::workspace_hash(workspace);
    let state = server::lifecycle::ProjectState::load(&config.project_state_file(&hash));
    let Some(egress) = state.egress else {
        return Ok(true);
    };
    eprintln!(
        "{} egress filtering is enabled for this workspace ({}), but --playwright\n  \
         lets the agent drive a browser on the host, which is NOT filtered.",
        "Warning:".yellow().bold(),
        egress.describe()
    );
    if !ai_pod::is_stdin_tty() {
        anyhow::bail!(
            "Refusing to start with both --playwright and egress filtering without a terminal to confirm. \
             Drop --playwright or run `ai-pod egress off`."
        );
    }
    Ok(dialoguer::Confirm::new()
        .with_prompt("Start anyway?")
        .default(false)
        .interact()
        .unwrap_or(false))
}

fn run_egress(config: &AppConfig, workspace: &Path, action: &Option<EgressAction>) -> Result<()> {
    let hash = workspace::workspace_hash(workspace);
    let state_path = config.project_state_file(&hash);
    let mut state = server::lifecycle::ProjectState::load(&state_path);
    let new = match action {
        None | Some(EgressAction::Status) => {
            match &state.egress {
                Some(e) => println!("Egress filtered {}", e.describe()),
                None => println!("Egress unfiltered (run `ai-pod egress proxy` or `ai-pod egress image` to enable)"),
            }
            return Ok(());
        }
        Some(EgressAction::Proxy { address }) => {
            egress::validate_address(address)?;
            Some(egress::EgressConfig::Proxy {
                address: address.clone(),
            })
        }
        Some(EgressAction::Image {
            image,
            port,
            volumes,
        }) => Some(egress::EgressConfig::Image {
            image: image.clone(),
            port: *port,
            volumes: volumes
                .iter()
                .map(|v| match v.strip_prefix("~/") {
                    Some(rest) => format!("{}/{}", config.home_dir.display(), rest),
                    None => v.clone(),
                })
                .collect(),
        }),
        Some(EgressAction::Off) => None,
    };
    state.egress = new;
    state.save(&state_path)?;
    match &state.egress {
        Some(e) => println!("{} filtered {}", "Egress:".green().bold(), e.describe()),
        None => println!("{} unfiltered", "Egress:".green().bold()),
    }
    println!("Applies to sessions started from now on.");
    Ok(())
}

fn resolve_workspace(workdir: &Option<std::path::PathBuf>) -> Result<std::path::PathBuf> {
    match workdir {
        Some(p) => std::fs::canonicalize(p).context("Invalid workspace path"),
        None => std::env::current_dir().context("Failed to get current directory"),
    }
}

fn resolve_agent(agent: Option<cli::Agent>) -> Result<cli::Agent> {
    match agent {
        Some(a) => Ok(a),
        None => {
            let items = &["Claude", "OpenCode", "Codex"];
            let sel = dialoguer::Select::new()
                .with_prompt("Select agent")
                .items(items)
                .default(0)
                .interact()
                .context("Selection cancelled")?;
            Ok(match sel {
                0 => cli::Agent::Claude,
                1 => cli::Agent::Opencode,
                _ => cli::Agent::Codex,
            })
        }
    }
}

fn resolve_base_image(image: Option<cli::BaseImage>) -> Result<cli::BaseImage> {
    if let Some(image) = image {
        return Ok(image);
    }

    let items = ["Ubuntu", "Node", "Rust", "Python"];
    let variants = [
        cli::BaseImage::Ubuntu,
        cli::BaseImage::Node,
        cli::BaseImage::Rust,
        cli::BaseImage::Python,
    ];

    let sel = dialoguer::Select::new()
        .with_prompt("Select base image")
        .items(&items)
        .default(0)
        .interact()
        .context("Selection cancelled")?;

    Ok(variants[sel].clone())
}

struct BaseImageConfig {
    from: &'static str,
    install_packages: &'static str,
    create_user: &'static str,
}

fn base_image_config(image: &cli::BaseImage) -> BaseImageConfig {
    match image {
        cli::BaseImage::Ubuntu => BaseImageConfig {
            from: "ubuntu:latest",
            install_packages: "RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*",
            create_user: "RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app",
        },
        cli::BaseImage::Node => BaseImageConfig {
            from: "node:lts",
            install_packages: "RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*",
            create_user: "RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app",
        },
        cli::BaseImage::Rust => BaseImageConfig {
            from: "rust:latest",
            install_packages: "RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*",
            create_user: "RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app",
        },
        cli::BaseImage::Python => BaseImageConfig {
            from: "python:latest",
            install_packages: "RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*",
            create_user: "RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app",
        },
    }
}

fn init_project(
    workspace: &Path,
    agent: Option<cli::Agent>,
    image: Option<cli::BaseImage>,
) -> Result<()> {
    let dockerfile = workspace.join(image::DOCKERFILE_NAME);

    if dockerfile.exists() {
        println!(
            "{} {}",
            "Already exists:".yellow(),
            dockerfile.display()
        );
        return Ok(());
    }

    let agent = resolve_agent(agent)?;
    let image = resolve_base_image(image)?;

    let agent_str = match agent {
        cli::Agent::Claude => "claude",
        cli::Agent::Opencode => "opencode",
        cli::Agent::Codex => "codex",
    };

    let cfg = base_image_config(&image);
    let extra_commands = if agent == cli::Agent::Opencode { "ENV OPENCODE_YOLO=1" } else { "" };
    let content = include_str!("../templates/Dockerfile")
        .replace("{{BASE_IMAGE}}", cfg.from)
        .replace("{{INSTALL_PACKAGES}}", cfg.install_packages)
        .replace("{{EXTRA_COMMANDS}}", extra_commands)
        .replace("{{CREATE_USER}}", cfg.create_user)
        .replace("{{AGENT}}", agent_str);

    std::fs::write(&dockerfile, content).context("Failed to write ai-pod.Dockerfile")?;

    println!("{} {}", "Created:".green().bold(), dockerfile.display());
    println!("Edit this file to customise your container, then run `ai-pod` to launch.");

    maybe_prompt_gitignore(workspace)?;

    Ok(())
}

/// If `workspace` is a git repo and `.gitignore` doesn't yet exclude `.ai-pod`,
/// ask the user whether to add it. Best-effort: failure to read or write the
/// file does not abort init.
fn clean_stale_sessions(rt: &ContainerRuntime, workspace: &Path) {
    let prefix = workspace::container_prefix(workspace);
    let live = match container::containers_for_prefix(rt, &prefix, true) {
        Ok(names) => names
            .into_iter()
            .filter_map(|n| workspace::session_id_from_container_name(&n))
            .collect::<Vec<_>>(),
        Err(_) => return,
    };
    let _ = ai_pod::server::runner::clean_stale_sessions(workspace, &live);
}

fn maybe_prompt_gitignore(workspace: &Path) -> Result<()> {
    if !workspace.join(".git").exists() {
        return Ok(());
    }
    let gitignore = workspace.join(".gitignore");
    let existing = std::fs::read_to_string(&gitignore).unwrap_or_default();
    let already_ignored = existing
        .lines()
        .any(|l| matches!(l.trim(), ".ai-pod" | ".ai-pod/"));
    if already_ignored {
        return Ok(());
    }
    let confirm = dialoguer::Confirm::new()
        .with_prompt("Add .ai-pod/ to .gitignore?")
        .default(true)
        .interact()
        .unwrap_or(false);
    if !confirm {
        return Ok(());
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(".ai-pod/\n");
    std::fs::write(&gitignore, content).context("Failed to write .gitignore")?;
    println!("{} .ai-pod/ to {}", "Added:".green().bold(), gitignore.display());
    Ok(())
}

async fn launch_flow(cli: &Cli, rt: &ContainerRuntime) -> Result<()> {
    let config = AppConfig::new()?;
    config.init()?;

    // 1. Resolve workspace
    let workspace = resolve_workspace(&cli.workdir)?;
    eprintln!("{} {}", "Workspace:".blue(), workspace.display());

    // 2. Locate Dockerfile
    let dockerfile = workspace.join(image::DOCKERFILE_NAME);
    if !dockerfile.exists() {
        anyhow::bail!(
            "No {} found in {}.\nRun `ai-pod init` to create one.",
            image::DOCKERFILE_NAME,
            workspace.display()
        );
    }

    // 3. Credential scan
    if !cli.no_credential_check {
        if !credentials::check_credentials(&workspace, &config)? {
            eprintln!("{}", "Aborted.".red());
            return Ok(());
        }
    }

    if !confirm_playwright_with_egress(&config, &workspace, cli.playwright)? {
        eprintln!("{}", "Aborted.".red());
        return Ok(());
    }

    // 4. Ensure shared server is running (must be up before image build so the
    //    Dockerfile can fetch /install/{agent}.sh from http://{gateway}:7822)
    server::lifecycle::ensure_shared_server(&config).await?;

    // 5. Check server version compatibility BEFORE building. A stale server
    //    (e.g. one started by a prior CLI that predates a newly-added agent or
    //    install route) would serve 404s during the build. Offer to restart it
    //    before producing a broken image.
    server::lifecycle::check_server_version(&config).await?;

    // Prune .ai-pod/commands/ entries for sessions whose container is gone.
    clean_stale_sessions(rt, &workspace);

    // 6. Build image if needed
    let image = image::image_name(&workspace);
    image::ensure_image(rt, &dockerfile, &image, cli.rebuild, cli.no_cache)?;

    // Bridge the gap between build completion and the first authenticated
    // request: re-arm the inactivity timer so the server doesn't shut down
    // while we set up state and launch the container.
    server::lifecycle::bump_keep_alive().await;

    // 7. Get or create project state (stable api_key)
    let project_id = workspace::workspace_hash(&workspace);
    let state = server::lifecycle::get_or_create_project_state(&config, &workspace)?;

    // 8. Reload server config so it picks up the updated project file
    server::lifecycle::reload_config().await?;

    // 9. Start Playwright MCP on the host, if requested. Done last so a
    //    failure here doesn't leave a half-built launch behind.
    let pw = if cli.playwright {
        Some(playwright::ensure_running(&config)?)
    } else {
        None
    };

    // 10. Launch container
    let result = container::launch_container(
        rt,
        &config,
        &workspace,
        cli.rebuild,
        &image,
        &project_id,
        &state.api_key,
        cli.playwright,
        &cli.publish,
    );

    // The host-side browser server is only useful for the session that asked
    // for it; stop it again unless another session already owned it.
    if let Some(pw) = pw {
        pw.shutdown();
    }

    result
}

/// Runtime preference: --runtime flag > AI_POD_RUNTIME env > autodetect.
fn runtime_preference(cli: &Cli) -> Option<crate::runtime::RuntimeKind> {
    cli.runtime.or_else(|| {
        std::env::var("AI_POD_RUNTIME")
            .ok()
            .and_then(|v| crate::runtime::RuntimeKind::from_value(&v))
    })
}

/// Scope for `mount add`/`mount remove`. `--workdir` (the subcommand's or the
/// global one) only selects a workspace, so without `--workspace` it is an
/// error rather than a silent change to the global list.
fn mount_scope(
    workspace: bool,
    workdir: &Option<std::path::PathBuf>,
    global_workdir: &Option<std::path::PathBuf>,
) -> Result<MountScope> {
    if !workspace {
        if global_workdir.is_some() {
            anyhow::bail!(
                "--workdir selects a workspace; add --workspace to change that \
                 workspace's mounts (global mounts apply to every workspace)"
            );
        }
        return Ok(MountScope::Global);
    }
    let ws = workdir.clone().or_else(|| global_workdir.clone());
    Ok(MountScope::Workspace(resolve_workspace(&ws)?))
}

/// Container-name prefix whose running containers keep their old mounts after
/// a change in `scope`: this workspace's, or every ai-pod container.
fn running_container_prefix(scope: &MountScope) -> String {
    match scope {
        MountScope::Global => "ai-pod".to_string(),
        MountScope::Workspace(ws) => workspace::container_prefix(ws),
    }
}

/// After a mount change, tell the user running containers keep their old
/// mounts. Best-effort: silent when no runtime is available.
fn note_if_running(cli: &Cli, scope: &MountScope) {
    let Ok(rt) = ContainerRuntime::detect(runtime_preference(cli), false) else {
        return;
    };
    let prefix = running_container_prefix(scope);
    if container::containers_for_prefix(&rt, &prefix, true).is_ok_and(|c| !c.is_empty()) {
        let which = match scope {
            MountScope::Global => "ai-pod containers are",
            MountScope::Workspace(_) => "a container is",
        };
        let whose = match scope {
            MountScope::Global => "",
            MountScope::Workspace(_) => " for this workspace",
        };
        println!(
            "{} {} running{}; the change applies on next launch.",
            "Note:".yellow().bold(),
            which,
            whose
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Show the cached update notification — a pure local read, no network wait.
    // The cache is refreshed in the background by the shared server. Skipped for
    // internal/daemon commands and when stdin isn't a tty (we're being driven by
    // another program, e.g. an IDE speaking ACP, where it would just be noise).
    if !matches!(&cli.command, Some(Command::Serve) | Some(Command::Update))
        && ai_pod::is_stdin_tty()
        && let Ok(config) = AppConfig::new()
    {
        update::check_for_update(&config.config_dir);
    }

    // Commands that don't need a container runtime
    match &cli.command {
        Some(Command::Init { workdir, agent, image }) => {
            let workspace = resolve_workspace(workdir)?;
            init_project(&workspace, agent.clone(), image.clone())?;
            return Ok(());
        }
        Some(Command::Update) => {
            update::run_update().await?;
            return Ok(());
        }
        Some(Command::EnvFiles { action, workdir }) => {
            let config = AppConfig::new()?;
            config.init()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            match action {
                None => env_files_cli::run_tui(&config, &workspace)?,
                Some(EnvFilesAction::List) => env_files_cli::run_list(&config, &workspace)?,
                Some(EnvFilesAction::Hide { path }) => {
                    env_files_cli::run_hide(&config, &workspace, path)?
                }
                Some(EnvFilesAction::Unhide { path }) => {
                    env_files_cli::run_unhide(&workspace, path)?
                }
                Some(EnvFilesAction::Ignore { path }) => {
                    env_files_cli::run_ignore(&config, &workspace, path)?
                }
                Some(EnvFilesAction::Unignore { path }) => {
                    env_files_cli::run_unignore(&config, &workspace, path)?
                }
            }
            return Ok(());
        }
        Some(Command::Egress { action, workdir }) => {
            let config = AppConfig::new()?;
            config.init()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            run_egress(&config, &workspace, action)?;
            return Ok(());
        }
        Some(Command::Mount { action }) => {
            let config = AppConfig::new()?;
            config.init()?;
            match action {
                MountAction::List { workspace, workdir } => {
                    let ws = workdir.clone().or_else(|| cli.workdir.clone());
                    let ws_scope = MountScope::Workspace(resolve_workspace(&ws)?);
                    let scopes = if *workspace {
                        vec![ws_scope]
                    } else {
                        vec![MountScope::Global, ws_scope]
                    };
                    mount_cli::run_list(&config, &scopes)?
                }
                MountAction::Add {
                    spec,
                    writable,
                    yes,
                    workspace,
                    workdir,
                } => {
                    let scope = mount_scope(*workspace, workdir, &cli.workdir)?;
                    if mount_cli::run_add(&config, &scope, spec, *writable, *yes)? {
                        note_if_running(&cli, &scope);
                    }
                }
                MountAction::Remove {
                    host,
                    workspace,
                    workdir,
                } => {
                    let scope = mount_scope(*workspace, workdir, &cli.workdir)?;
                    if mount_cli::run_remove(&config, &scope, host)? {
                        note_if_running(&cli, &scope);
                    }
                }
            }
            return Ok(());
        }
        Some(Command::Allowed { action }) => {
            let config = AppConfig::new()?;
            let action = match action {
                Some(a) => a,
                None => {
                    let workspace = resolve_workspace(&cli.workdir)?;
                    commands_cli::run_allowed_tui(&config, &workspace)?;
                    return Ok(());
                }
            };
            match action {
                AllowedAction::List { workdir } => {
                    let workspace = resolve_workspace(workdir)?;
                    let hash = workspace::workspace_hash(&workspace);
                    let state = server::lifecycle::ProjectState::load(
                        &config.project_state_file(&hash),
                    );
                    for cmd in &state.allowed_commands {
                        println!("{}", cmd);
                    }
                }
                AllowedAction::Add { command, workdir } => {
                    let workspace = resolve_workspace(workdir)?;
                    let hash = workspace::workspace_hash(&workspace);
                    let state_path = config.project_state_file(&hash);
                    let mut state = server::lifecycle::ProjectState::load(&state_path);
                    state.add_allowed(command);
                    state.save(&state_path)?;
                    println!("Added: {}", command);
                }
                AllowedAction::Remove { command, workdir } => {
                    let workspace = resolve_workspace(workdir)?;
                    let hash = workspace::workspace_hash(&workspace);
                    let state_path = config.project_state_file(&hash);
                    let mut state = server::lifecycle::ProjectState::load(&state_path);
                    state.remove_allowed(command);
                    state.save(&state_path)?;
                    println!("Removed: {}", command);
                }
            }
            return Ok(());
        }
        _ => {}
    }

    // Resolve the runtime preference: --runtime flag > AI_POD_RUNTIME env >
    // autodetect (podman preferred, docker fallback).
    let runtime_pref = runtime_preference(&cli);
    let rt = ContainerRuntime::detect(runtime_pref, cli.dry_run)?;

    match &cli.command {
        Some(Command::Build) => {
            let config = AppConfig::new()?;
            config.init()?;
            let workspace = resolve_workspace(&cli.workdir)?;
            let dockerfile = workspace.join(image::DOCKERFILE_NAME);
            if !dockerfile.exists() {
                anyhow::bail!(
                    "No {} found in {}.\nRun `ai-pod init` to create one.",
                    image::DOCKERFILE_NAME,
                    workspace.display()
                );
            }
            server::lifecycle::ensure_shared_server(&config).await?;
            // Catch a stale server before building (see launch_flow for why).
            server::lifecycle::check_server_version(&config).await?;
            let image = image::image_name(&workspace);
            image::ensure_image(&rt, &dockerfile, &image, cli.rebuild, cli.no_cache)?;
        }
        Some(Command::Serve) => {
            let config = AppConfig::new()?;
            config.init()?;
            server::run_server(server::lifecycle::MCP_PORT, config, rt).await?;
        }
        Some(Command::Attach) => {
            container::attach_container(&rt)?;
        }
        Some(Command::List) => {
            container::list_containers(&rt)?;
        }
        Some(Command::Clean { workdir }) => {
            let config = AppConfig::new()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            container::clean_container(&rt, &config, &workspace)?;
            let _ = server::lifecycle::reload_config().await;
        }
        Some(Command::Mask {
            action: MaskAction::List { workdir },
        }) => {
            let config = AppConfig::new()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            let hash = workspace::workspace_hash(&workspace);
            let state =
                server::lifecycle::ProjectState::load(&config.project_state_file(&hash));
            if state.masked_directories.is_empty() {
                println!("No masked directories.");
            } else {
                let rows: Vec<(String, String)> = state
                    .masked_directories
                    .iter()
                    .map(|dir| {
                        (
                            workspace::container_workdir(&workspace)
                                .join(dir)
                                .display()
                                .to_string(),
                            workspace::mask_volume_name(&workspace, dir),
                        )
                    })
                    .collect();
                let width = rows.iter().map(|(p, _)| p.len()).max().unwrap_or(0);
                println!("{:<width$}  {}", "DIRECTORY", "VOLUME", width = width);
                for (path, vol) in &rows {
                    println!("{:<width$}  {}", path, vol, width = width);
                }
            }
        }
        Some(Command::Mask {
            action: MaskAction::Add { dir, workdir },
        }) => {
            let config = AppConfig::new()?;
            config.init()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            validate_mask_dir(dir)?;

            let hash = workspace::workspace_hash(&workspace);
            let state_path = config.project_state_file(&hash);
            let mut state = server::lifecycle::ProjectState::load(&state_path);
            if state.is_masked(dir) {
                println!("Already masked: {}", dir);
                return Ok(());
            }
            state.add_masked(dir);
            state.save(&state_path)?;
            println!("{} {}", "Masked:".green().bold(), dir);

            let prefix = workspace::container_prefix(&workspace);
            if !container::containers_for_prefix(&rt, &prefix, true)?.is_empty() {
                println!(
                    "{} a container is running for this workspace; the new mount applies on next launch.",
                    "Note:".yellow().bold()
                );
            }
        }
        Some(Command::Mask {
            action: MaskAction::Remove { dir, workdir },
        }) => {
            let config = AppConfig::new()?;
            config.init()?;
            let ws = workdir.clone().or_else(|| cli.workdir.clone());
            let workspace = resolve_workspace(&ws)?;
            validate_mask_dir(dir)?;

            let hash = workspace::workspace_hash(&workspace);
            let state_path = config.project_state_file(&hash);
            let mut state = server::lifecycle::ProjectState::load(&state_path);
            if !state.is_masked(dir) {
                println!("Not masked: {}", dir);
                return Ok(());
            }
            state.remove_masked(dir);
            state.save(&state_path)?;

            let prefix = workspace::container_prefix(&workspace);
            let container_running =
                !container::containers_for_prefix(&rt, &prefix, true)?.is_empty();
            if container_running {
                println!(
                    "{} a container is running for this workspace; the volume will be left in place. Stop the container and re-run `ai-pod mask remove {}` (or `ai-pod clean`) to delete its data.",
                    "Note:".yellow().bold(),
                    dir
                );
            } else {
                container::remove_mask_volume(&rt, &workspace, dir)?;
            }
            println!("{} {}", "Unmasked:".green().bold(), dir);
        }
        Some(Command::Run { command, args }) => {
            let config = AppConfig::new()?;
            config.init()?;
            let workspace = resolve_workspace(&cli.workdir)?;
            let dockerfile = workspace.join(image::DOCKERFILE_NAME);
            if !dockerfile.exists() {
                anyhow::bail!(
                    "No {} found in {}.\nRun `ai-pod init` to create one.",
                    image::DOCKERFILE_NAME,
                    workspace.display()
                );
            }
            let interactive = ai_pod::is_stdin_tty();
            if !cli.no_credential_check {
                // Without a tty we cannot run the dialoguer-based triage. Run
                // the silent scan instead: succeed if nothing is pending, else
                // emit a clear error pointing the user at the interactive flow.
                if !interactive {
                    let hash = workspace::workspace_hash(&workspace);
                    let state = server::lifecycle::ProjectState::load(
                        &config.project_state_file(&hash),
                    );
                    let pending = credentials::pending_credentials(&workspace, &state);
                    if !pending.is_empty() {
                        anyhow::bail!(
                            "Workspace has {} un-triaged sensitive file(s). Run `ai-pod` interactively to review them, or pass `--no-credential-check`.",
                            pending.len()
                        );
                    }
                } else if !credentials::check_credentials(&workspace, &config)? {
                    eprintln!("{}", "Aborted.".red());
                    return Ok(());
                }
            }
            if !confirm_playwright_with_egress(&config, &workspace, cli.playwright)? {
                eprintln!("{}", "Aborted.".red());
                return Ok(());
            }
            server::lifecycle::ensure_shared_server(&config).await?;
            // Catch a stale server before building (see launch_flow for why).
            server::lifecycle::check_server_version(&config).await?;
            let image = image::image_name(&workspace);
            image::ensure_image(&rt, &dockerfile, &image, cli.rebuild, cli.no_cache)?;
            server::lifecycle::bump_keep_alive().await;
            let project_id = workspace::workspace_hash(&workspace);
            let state = server::lifecycle::get_or_create_project_state(&config, &workspace)?;
            server::lifecycle::reload_config().await?;

            let pw = if cli.playwright {
                Some(playwright::ensure_running(&config)?)
            } else {
                None
            };

            let result = container::run_in_container(
                &rt,
                &config,
                &workspace,
                &image,
                &project_id,
                &state.api_key,
                command,
                args,
                interactive,
                cli.playwright,
                &cli.publish,
            );

            if let Some(pw) = pw {
                pw.shutdown();
            }

            result?;
        }
        Some(Command::Commands { action }) => {
            let config = AppConfig::new()?;
            let workspace = resolve_workspace(&cli.workdir)?;
            match action {
                None => commands_cli::run_tui(&config, &workspace).await?,
                Some(CommandsAction::List { all }) => {
                    commands_cli::run_list(&config, &workspace, *all).await?
                }
                Some(CommandsAction::Run { command }) => {
                    if command.is_empty() {
                        anyhow::bail!("ai-pod commands run <shell command>");
                    }
                    let cmd = command.join(" ");
                    commands_cli::run_run(&config, &workspace, &cmd).await?;
                }
                Some(CommandsAction::Kill { command_id, session }) => {
                    commands_cli::run_kill(&config, &workspace, session.as_deref(), command_id)
                        .await?;
                }
                Some(CommandsAction::Logs { command_id, session }) => {
                    commands_cli::run_logs(&config, &workspace, session.as_deref(), command_id)
                        .await?;
                }
            }
        }
        Some(Command::Services { action }) => {
            let workspace = resolve_workspace(&cli.workdir)?;
            match action {
                None => services_cli::run_tui(&rt, &workspace)?,
                Some(ServicesAction::List) => services_cli::run_list(&rt, &workspace)?,
                Some(ServicesAction::Logs { name, session, lines }) => {
                    services_cli::run_logs(&rt, &workspace, name, session.as_deref(), *lines)?;
                }
                Some(ServicesAction::Stop { name, session }) => {
                    services_cli::run_stop(&rt, &workspace, name, session.as_deref())?;
                }
            }
        }
        None => {
            launch_flow(&cli, &rt).await?;
        }
        _ => unreachable!(),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_mask_dir;
    use super::{MountScope, mount_scope, running_container_prefix};
    use std::path::PathBuf;

    #[test]
    fn mount_scope_defaults_to_global() {
        assert_eq!(
            mount_scope(false, &None, &None).unwrap(),
            MountScope::Global
        );
    }

    #[test]
    fn mount_scope_rejects_global_workdir_without_workspace() {
        let err = mount_scope(false, &None, &Some(PathBuf::from("/"))).unwrap_err();
        assert!(err.to_string().contains("--workspace"), "got: {err}");
    }

    #[test]
    fn mount_scope_uses_global_workdir_with_workspace() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let scope = mount_scope(true, &None, &Some(dir.path().to_path_buf())).unwrap();
        assert_eq!(scope, MountScope::Workspace(ws));
    }

    #[test]
    fn mount_scope_prefers_subcommand_workdir() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let scope = mount_scope(
            true,
            &Some(a.path().to_path_buf()),
            &Some(b.path().to_path_buf()),
        )
        .unwrap();
        assert_eq!(
            scope,
            MountScope::Workspace(a.path().canonicalize().unwrap())
        );
    }

    #[test]
    fn running_container_prefix_matches_scope() {
        assert_eq!(running_container_prefix(&MountScope::Global), "ai-pod");
        let ws = PathBuf::from("/home/u/proj");
        assert_eq!(
            running_container_prefix(&MountScope::Workspace(ws.clone())),
            crate::workspace::container_prefix(&ws)
        );
    }

    #[test]
    fn accepts_typical_top_level_names() {
        for ok in ["node_modules", "target", "dist", "build", "out", "vendor"] {
            assert!(validate_mask_dir(ok).is_ok(), "{ok} should be accepted");
        }
    }

    #[test]
    fn rejects_empty_and_dots() {
        assert!(validate_mask_dir("").is_err());
        assert!(validate_mask_dir(".").is_err());
        assert!(validate_mask_dir("..").is_err());
    }

    #[test]
    fn rejects_hidden_dirs() {
        assert!(validate_mask_dir(".git").is_err());
        assert!(validate_mask_dir(".cache").is_err());
    }

    #[test]
    fn rejects_path_traversal_and_slashes() {
        assert!(validate_mask_dir("../etc").is_err());
        assert!(validate_mask_dir("foo/bar").is_err());
        assert!(validate_mask_dir("foo\\bar").is_err());
    }

    #[test]
    fn rejects_disallowed_characters() {
        assert!(validate_mask_dir("foo bar").is_err());
        assert!(validate_mask_dir("foo:bar").is_err());
        assert!(validate_mask_dir("foo*bar").is_err());
    }
}
