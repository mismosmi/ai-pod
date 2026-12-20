//! Interactive sessions, explicit commands, and their session networks.

use super::agent_config::opencode_config_content;
use super::home::{HomeVolume, MAIN_BOOTSTRAP, execute_main_container, image_command, image_user};
use super::mounts::{GlobalMounts, build_mount_args, mask_mount_args, resolve_container_target};
use super::{checked_status, containers_for_prefix};
use crate::config::AppConfig;
use crate::config::{GlobalConfig, MountSpec};
use crate::runtime::ContainerRuntime;
use crate::server::lifecycle::ProjectState;
use crate::workspace::{
    container_name_for, container_prefix, new_session_id, volume_name as gen_volume_name,
    workspace_hash,
};
use anyhow::Result;
use colored::Colorize;
use std::path::{Path, PathBuf};

/// Preserve terminal capabilities without overriding image defaults when unset.
fn terminal_env_args() -> impl Iterator<Item = &'static str> {
    ["TERM", "COLORTERM", "TERM_PROGRAM"]
        .into_iter()
        .filter(|name| std::env::var_os(name).is_some())
        .flat_map(|name| ["-e", name])
}

fn load_project_state(config: &AppConfig, workspace: &Path) -> ProjectState {
    let hash = workspace_hash(workspace);
    ProjectState::load(&config.project_state_file(&hash))
}

/// Global Mounts plus this workspace's Workspace Mounts.
///
/// Precedence: when a Workspace Mount and a Global Mount resolve to the same
/// container target, the Workspace Mount wins (the more specific scope) and
/// the Global Mount is skipped with a note. Workspace Mounts whose target is
/// on, inside or a parent of a workspace bind are skipped too (hand-edited
/// state; `mount add --workspace` rejects them).
///
/// `GlobalMounts` is a historical name: it carries both scopes.
fn load_mounts(
    config: &AppConfig,
    workspace: &Path,
    workspace_mounts: &[MountSpec],
    container_home: &str,
) -> GlobalMounts {
    let global = GlobalConfig::load(config).mounts;
    let roots = crate::workspace::workspace_mount_targets(workspace);
    let merged = merge_mounts(&config.home_dir, &roots, global, workspace_mounts.to_vec());
    build_mount_args(&config.home_dir, Path::new(container_home), &merged)
}

/// `workspace_roots`: container paths of the workspace binds (see
/// [`crate::workspace::workspace_mount_targets`]).
fn merge_mounts(
    home_dir: &Path,
    workspace_roots: &[PathBuf],
    global: Vec<MountSpec>,
    workspace_mounts: Vec<MountSpec>,
) -> Vec<MountSpec> {
    let mut ws_targets: Vec<PathBuf> = Vec::new();
    let mut merged = Vec::with_capacity(global.len() + workspace_mounts.len());
    for m in workspace_mounts {
        if let Ok(t) = resolve_container_target(&m, home_dir) {
            let t = PathBuf::from(t);
            if let Some(root) = crate::workspace::overlapping_workspace_bind(workspace_roots, &t) {
                eprintln!(
                    "{} workspace mount {} targets {}, which overlaps the workspace mount {}; skipping",
                    "warning:".yellow().bold(),
                    m.host,
                    t.display(),
                    root.display()
                );
                continue;
            }
            ws_targets.push(t);
        }
        merged.push(m);
    }
    for m in global {
        // Compared as paths so `/data` and `/data/` count as the same target.
        if let Ok(t) = resolve_container_target(&m, home_dir)
            && ws_targets.iter().any(|w| w == Path::new(&t))
        {
            eprintln!(
                "{} global mount {} → {} overridden by a workspace mount",
                "note:".yellow().bold(),
                m.host,
                t
            );
            continue;
        }
        merged.push(m);
    }
    merged
}

pub fn launch_container(
    rt: &ContainerRuntime,
    config: &AppConfig,
    workspace: &Path,
    rebuild: bool,
    image: &str,
    project_id: &str,
    api_key: &str,
    playwright: bool,
    publish: &[String],
) -> Result<()> {
    let prefix = container_prefix(workspace);
    let volume_name = gen_volume_name(workspace);
    let workspace_mounts = crate::workspace::workspace_mount_args(workspace);
    let container_workdir = crate::workspace::container_workdir(workspace).to_string_lossy();

    rt.warn_if_rootless_userns_mismatch();

    // Rebuild replaces containers; persistent home injections are versioned.
    if rebuild {
        for name in containers_for_prefix(rt, &prefix, false)? {
            checked_status(
                rt.command().args(["rm", "--force", &name]).status()?,
                "remove container for rebuild",
            )?;
        }
    }
    let user = image_user(rt, config, image)?;
    let home = &user.home;

    let session_id = new_session_id();
    let container_name = container_name_for(workspace, &session_id);
    eprintln!("{} {}", "Starting container:".blue().bold(), container_name);

    // Record the runtime for this session before the container starts, so the
    // shared server runs service containers on the same runtime.
    crate::config::SessionState {
        workspace: Some(workspace_hash(workspace)),
        runtime: rt.kind,
        network: None,
    }
    .save(config, &session_id)?;

    let project_state = load_project_state(config, workspace);
    let mounts = load_mounts(config, workspace, &project_state.mounts, home);
    let home_volume = HomeVolume::new(&volume_name, image, &user, &mounts);
    home_volume.ensure_exists(rt)?;

    let host_gw_env = format!("HOST_GATEWAY={}", rt.host_gateway());
    let server_url_env = format!("AI_POD_SERVER_URL={}", rt.server_url());
    let opencode_config_env = format!(
        "OPENCODE_CONFIG_CONTENT={}",
        opencode_config_content(
            &rt.server_url(),
            api_key,
            &session_id,
            playwright.then(|| rt.host_gateway()),
        )
    );

    let mask_args = mask_mount_args(rt, workspace, image, &project_state.masked_directories)?;

    // Create the per-workspace service network up front and attach the main
    // container to it at launch. Lazy attach via `podman network connect` after
    // the fact does not work for rootless podman (slirp4netns containers cannot
    // be added to additional networks), so any later `start_service` call would
    // fail. Doing it here makes service-container requests work on every
    // runtime without restarting the session.
    let net = session_network(
        rt,
        config,
        workspace,
        &session_id,
        project_state.egress.as_ref(),
        playwright,
        publish,
    )?;

    let script_path = format!("{home}/.ai-pod-init-{session_id}.sh");
    let mut run_cmd = rt.command();
    run_cmd.args(["create", "--rm", "-it"]);
    run_cmd.args(terminal_env_args());
    run_cmd.args([
        "--name",
        &container_name,
        "--label",
        "managed-by=ai-pod",
        "--network",
        &net.network,
        "-v",
        &format!("{}:{}:z", volume_name, home),
        "--workdir",
        &container_workdir,
    ]);
    run_cmd.args(&workspace_mounts);
    run_cmd.args(&mounts.args);
    for arg in &mask_args {
        run_cmd.arg(arg);
    }
    for env in &net.env {
        run_cmd.args(["-e", env]);
    }
    run_cmd.args([
        &net.add_host_arg,
        "-e",
        &host_gw_env,
        "-e",
        &format!("AI_POD_PROJECT_ID={}", project_id),
        "-e",
        &format!("AI_POD_API_KEY={}", api_key),
        "-e",
        &format!("AI_POD_SESSION_ID={}", session_id),
        "-e",
        &server_url_env,
        "-e",
        &opencode_config_env,
    ]);
    for port in publish {
        run_cmd.args(["--publish", port]);
    }
    run_cmd.args([
        "--entrypoint",
        "sh",
        image,
        "-c",
        MAIN_BOOTSTRAP,
        "ai-pod-init",
        &script_path,
    ]);
    run_cmd.args(image_command(rt, image)?);
    let run_status = execute_main_container(
        rt,
        run_cmd,
        &container_name,
        config,
        playwright,
        &script_path,
        &home_volume,
    );

    // Main container has exited (cleanly or otherwise); tear down anything the
    // agent started for this session. Best-effort: this is also covered by the
    // server's periodic orphan sweep if the CLI was killed.
    crate::service::cleanup_services_for_session(rt, &session_id);
    crate::egress::cleanup_for_session(rt, &session_id);
    let _ = std::fs::remove_file(config.session_state_file(&session_id));
    checked_status(run_status?, "run container")
}

pub fn run_in_container(
    rt: &ContainerRuntime,
    config: &AppConfig,
    workspace: &Path,
    image: &str,
    project_id: &str,
    api_key: &str,
    command: &str,
    args: &[String],
    interactive: bool,
    playwright: bool,
    publish: &[String],
) -> Result<()> {
    let session_id = new_session_id();
    let container_name = container_name_for(workspace, &session_id);
    let volume_name = gen_volume_name(workspace);
    let workspace_mounts = crate::workspace::workspace_mount_args(workspace);
    let container_workdir = crate::workspace::container_workdir(workspace).to_string_lossy();

    rt.warn_if_rootless_userns_mismatch();

    // Record the runtime for this session before the container starts, so the
    // shared server runs service containers on the same runtime.
    crate::config::SessionState {
        workspace: Some(workspace_hash(workspace)),
        runtime: rt.kind,
        network: None,
    }
    .save(config, &session_id)?;

    let user = image_user(rt, config, image)?;
    let home = &user.home;
    let project_state = load_project_state(config, workspace);
    let mounts = load_mounts(config, workspace, &project_state.mounts, home);
    let home_volume = HomeVolume::new(&volume_name, image, &user, &mounts);
    home_volume.ensure_exists(rt)?;

    eprintln!(
        "{} {} {}",
        "Running in container:".blue().bold(),
        container_name,
        command
    );

    let mask_args = mask_mount_args(rt, workspace, image, &project_state.masked_directories)?;

    // See the matching comment in launch_container — main goes on the
    // per-workspace service network at launch so service containers can be
    // attached later on rootless podman.
    let net = session_network(
        rt,
        config,
        workspace,
        &session_id,
        project_state.egress.as_ref(),
        playwright,
        publish,
    )?;

    // Without a tty on stdin (e.g. an IDE driving ai-pod over stdio for
    // ACP), `-t` would allocate a pseudo-TTY that mangles the JSON-RPC
    // byte stream the agent emits. Keep `-i` so stdin stays attached.
    let stdio_flag = if interactive { "-it" } else { "-i" };
    let script_path = format!("{home}/.ai-pod-init-{session_id}.sh");
    let mut run_args: Vec<String> = vec!["create".into(), "--rm".into(), stdio_flag.into()];
    if interactive {
        run_args.extend(terminal_env_args().map(String::from));
    }
    run_args.extend_from_slice(&[
        "--name".into(),
        container_name.clone(),
        "--label".into(),
        "managed-by=ai-pod".into(),
        "--network".into(),
        net.network,
        "-v".into(),
        format!("{}:{}:z", volume_name, home),
        "--workdir".into(),
        container_workdir.into_owned(),
    ]);
    for port in publish {
        run_args.extend(["--publish".to_string(), port.clone()]);
    }
    run_args.extend(workspace_mounts);
    run_args.extend(mounts.args.iter().cloned());
    run_args.extend(mask_args);
    for env in net.env {
        run_args.extend(["-e".into(), env]);
    }
    run_args.extend_from_slice(&[
        net.add_host_arg,
        "-e".into(),
        format!("HOST_GATEWAY={}", rt.host_gateway()),
        "-e".into(),
        format!("AI_POD_PROJECT_ID={}", project_id),
        "-e".into(),
        format!("AI_POD_API_KEY={}", api_key),
        "-e".into(),
        format!("AI_POD_SESSION_ID={}", session_id),
        "-e".into(),
        format!("AI_POD_SERVER_URL={}", rt.server_url()),
        "-e".into(),
        format!(
            "OPENCODE_CONFIG_CONTENT={}",
            opencode_config_content(
                &rt.server_url(),
                api_key,
                &session_id,
                playwright.then(|| rt.host_gateway()),
            )
        ),
    ]);
    run_args.extend([
        "--entrypoint".into(),
        "sh".into(),
        image.into(),
        "-c".into(),
        MAIN_BOOTSTRAP.into(),
        "ai-pod-init".into(),
        script_path.clone(),
        command.into(),
    ]);
    run_args.extend_from_slice(args);

    let mut run_cmd = rt.command();
    run_cmd.args(&run_args);
    let status = execute_main_container(
        rt,
        run_cmd,
        &container_name,
        config,
        playwright,
        &script_path,
        &home_volume,
    );

    crate::service::cleanup_services_for_session(rt, &session_id);
    crate::egress::cleanup_for_session(rt, &session_id);
    let _ = std::fs::remove_file(config.session_state_file(&session_id));

    if !status?.success() {
        anyhow::bail!("Command exited with non-zero status");
    }

    Ok(())
}

/// The per-workspace service network by default; with egress filtering
/// configured, the internal filtered network behind a per-session gateway.
fn session_network(
    rt: &ContainerRuntime,
    config: &AppConfig,
    workspace: &Path,
    session_id: &str,
    egress: Option<&crate::egress::EgressConfig>,
    playwright: bool,
    publish: &[String],
) -> Result<crate::egress::EgressSession> {
    let Some(egress) = egress else {
        return Ok(crate::egress::EgressSession {
            network: crate::service::ensure_service_network(rt, workspace)?,
            add_host_arg: rt.add_host_arg(),
            env: Vec::new(),
        });
    };

    eprintln!(
        "{} network access filtered {}",
        "Egress:".blue().bold(),
        egress.describe()
    );
    if !publish.is_empty() {
        eprintln!(
            "{} published ports may not be reachable: the container is on an internal network.",
            "Warning:".yellow().bold()
        );
    }
    let session = crate::egress::start(rt, workspace, session_id, egress, playwright)?;
    // Let the server put this session's service containers on the same
    // internal network.
    crate::config::SessionState {
        workspace: Some(workspace_hash(workspace)),
        runtime: rt.kind,
        network: Some(session.network.clone()),
    }
    .save(config, session_id)?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(host: &str, container: &str) -> MountSpec {
        MountSpec {
            host: host.into(),
            container: Some(container.into()),
            writable: false,
        }
    }

    fn roots(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    const HOME: &str = "/home/user";

    #[test]
    fn merge_mounts_workspace_overrides_global_on_same_target() {
        let merged = merge_mounts(
            Path::new(HOME),
            &roots(&["/home/user/project"]),
            vec![spec("/g/data", "/data"), spec("/g/other", "/other")],
            vec![spec("/w/data", "/data")],
        );
        assert_eq!(
            merged,
            vec![spec("/w/data", "/data"), spec("/g/other", "/other")]
        );
    }

    #[test]
    fn merge_mounts_override_ignores_trailing_slash() {
        let merged = merge_mounts(
            Path::new(HOME),
            &roots(&["/home/user/project"]),
            vec![spec("/g/data", "/data")],
            vec![spec("/w/data", "/data/")],
        );
        assert_eq!(merged, vec![spec("/w/data", "/data/")]);
    }

    #[test]
    fn merge_mounts_skips_workspace_mount_inside_workspace() {
        let merged = merge_mounts(
            Path::new(HOME),
            &roots(&["/home/user/project"]),
            vec![],
            vec![spec("/w/x", "/home/user/project/x"), spec("/w/y", "/y")],
        );
        assert_eq!(merged, vec![spec("/w/y", "/y")]);
    }

    #[test]
    fn merge_mounts_skips_workspace_mount_on_parent_of_workspace() {
        let merged = merge_mounts(
            Path::new(HOME),
            &roots(&["/home/user/project"]),
            vec![],
            vec![spec("/w/x", "/home/user"), spec("/w/y", "/y")],
        );
        assert_eq!(merged, vec![spec("/w/y", "/y")]);
    }

    #[test]
    fn merge_mounts_skips_workspace_mount_inside_worktree_main_checkout() {
        // Linked worktree: both the worktree and the main checkout are bound.
        let merged = merge_mounts(
            Path::new(HOME),
            &roots(&["/home/user/wt", "/home/user/main"]),
            vec![],
            vec![spec("/w/x", "/home/user/main/x"), spec("/w/y", "/y")],
        );
        assert_eq!(merged, vec![spec("/w/y", "/y")]);
    }

    #[test]
    fn merge_mounts_keeps_global_only_when_no_workspace_mounts() {
        let global = vec![spec("/g/a", "/a")];
        assert_eq!(
            merge_mounts(
                Path::new(HOME),
                &roots(&["/home/user/project"]),
                global.clone(),
                vec![]
            ),
            global
        );
    }
}
