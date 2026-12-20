//! End-to-end tests that exercise production code against a real container
//! runtime (Docker or Podman).
//!
//! Automatically **skipped** when no runtime daemon is available.

use ai_pod::config::AppConfig;
use ai_pod::container;
use ai_pod::image;
use ai_pod::runtime::ContainerRuntime;
use ai_pod::server;
use ai_pod::workspace;

use lazy_static::lazy_static;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

lazy_static! {
    /// Shared container runtime, lazily detected on first access. Wrapped in a
    /// Mutex so every test serialises *all* runtime operations — not just
    /// `build`. Parallel podman commands sharing the overlay cache corrupt
    /// each other ("layer not known", missing `merged` dir), which is why
    /// builds previously had to pass --no-cache. Locking the whole runtime
    /// lets us reuse the base image and installed packages across tests.
    ///
    /// `None` means no runtime is available on this machine; tests that
    /// require one skip via `try_runtime()`.
    static ref RT: Option<Mutex<ContainerRuntime>> = {
        let rt = ContainerRuntime::detect(None, false).ok()?;
        // detect() only checks `--version`; probe `info` to confirm the
        // daemon is actually running.
        let ok = rt
            .command()
            .arg("info")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then(|| Mutex::new(rt))
    };
}

/// The Dockerfile used by most e2e tests. Hardcoded here so we can build it
/// once and reuse the resulting image across all tests that don't specifically
/// test build behaviour.
const SHARED_DOCKERFILE: &str = r#"FROM ubuntu:latest
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*
WORKDIR /app
RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app
RUN git config --system user.email "ai-pod@ai-pod" && \
    git config --system user.name "ai-pod"
USER ai-pod
ENV PATH="/home/ai-pod/.local/bin:${PATH}"
ENV EDITOR=vim
"#;

const SHARED_IMAGE_TAG: &str = "ai-pod-e2e-shared:ubuntu";
static SHARED_IMAGE_BUILT: OnceLock<()> = OnceLock::new();

/// Returns the shared test image tag, building it on the first call.
///
/// Tests are serialised by the RT Mutex, so the `OnceLock` initialiser runs
/// exactly once even though `OnceLock` itself is also thread-safe.
fn shared_image_tag(rt: &ContainerRuntime) -> &'static str {
    SHARED_IMAGE_BUILT.get_or_init(|| {
        let ws = tempfile::TempDir::new().unwrap();
        let dst = ws.path().join(image::DOCKERFILE_NAME);
        std::fs::write(&dst, SHARED_DOCKERFILE).expect("write shared dockerfile");
        ensure_image(rt, &dst, SHARED_IMAGE_TAG, false);
    });
    SHARED_IMAGE_TAG
}

fn build_image(rt: &ContainerRuntime, dockerfile: &Path, tag: &str) {
    let status = rt
        .command()
        .args([
            "build",
            "-t",
            tag,
            "-f",
            &dockerfile.to_string_lossy(),
            &dockerfile.parent().unwrap_or(Path::new(".")).to_string_lossy(),
        ])
        .status()
        .expect("failed to spawn container build");
    assert!(status.success(), "{} build failed for tag {tag}", rt.cmd());
}

fn ensure_image(
    rt: &ContainerRuntime,
    dockerfile: &Path,
    tag: &str,
    force: bool,
) {
    if force || image::needs_build(rt, tag, false).unwrap() {
        build_image(rt, dockerfile, tag);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Returns `None` (skip) when no container runtime is available. On success,
/// the returned guard holds the global runtime lock for its lifetime, so each
/// test sees exclusive access to the container runtime.
fn try_runtime() -> Option<MutexGuard<'static, ContainerRuntime>> {
    // Recover from a poisoned lock so one panicking test doesn't cascade into
    // PoisonError failures for every subsequent test.
    Some(RT.as_ref()?.lock().unwrap_or_else(|e| e.into_inner()))
}

macro_rules! require_runtime {
    () => {
        match try_runtime() {
            Some(rt) => rt,
            None => {
                eprintln!("SKIPPED: no container runtime (docker/podman) available");
                return;
            }
        }
    };
}

/// Create a temporary `AppConfig` suitable for image builds. The returned
/// `TempDir` must be kept alive for the duration of the test (drop = cleanup).
fn make_test_config() -> (tempfile::TempDir, AppConfig) {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let config_dir = home.join(".ai-pod");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = AppConfig {
        runtime_settings: config_dir.join("runtime-settings.json"),
        config_dir,
        home_dir: home,
    };
    (dir, config)
}

/// Create a minimal test Dockerfile (no agent install, no host-tools download).
/// Returns (TempDir, dockerfile_path).
fn make_test_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let ws = tempfile::TempDir::new().unwrap();
    let dst = ws.path().join(image::DOCKERFILE_NAME);
    std::fs::write(
        &dst,
        r#"FROM ubuntu:latest
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git vim && rm -rf /var/lib/apt/lists/*
WORKDIR /app
RUN useradd -ms /bin/bash ai-pod && chown -R ai-pod /app
RUN git config --system user.email "ai-pod@ai-pod" && \
    git config --system user.name "ai-pod"
USER ai-pod
ENV PATH="/home/ai-pod/.local/bin:${PATH}"
ENV EDITOR=vim
"#,
    )
    .expect("failed to write test Dockerfile");
    (ws, dst)
}

fn cleanup_image(rt: &ContainerRuntime, tag: &str) {
    let _ = rt.command().args(["rmi", "-f", tag]).output();
}

fn cleanup_container(rt: &ContainerRuntime, name: &str) {
    let _ = rt.command().args(["rm", "-f", name]).output();
}

fn cleanup_volume(rt: &ContainerRuntime, name: &str) {
    let _ = rt.command().args(["volume", "rm", "-f", name]).output();
}

fn container_create_events(rt: &ContainerRuntime, since: &str) -> Vec<serde_json::Value> {
    let until = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 1)
    .to_string();
    let output = rt
        .command()
        .args([
            "events",
            "--since",
            since,
            "--until",
            &until,
            "--filter",
            "type=container",
            "--filter",
            "event=create",
            "--format",
            "{{json .}}",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `ContainerRuntime::detect()` finds a working runtime.
#[test]
fn e2e_runtime_detect() {
    let rt = require_runtime!();
    assert!(
        rt.cmd() == "podman" || rt.cmd() == "docker",
        "unexpected runtime: {}",
        rt.cmd()
    );
}

/// `image::build_image()` builds from the project's Dockerfile.
#[test]
fn e2e_build_image() {
    let rt = require_runtime!();
    let (_ws, dockerfile) = make_test_workspace();
    let (_dir, _config) = make_test_config();
    let tag = "ai-pod-e2e-build:test";

    build_image(&rt, &dockerfile, tag);

    // Verify image exists via the runtime
    let status = rt
        .command()
        .args(["image", "inspect", tag])
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "built image not found");

    cleanup_image(&rt, tag);
}

/// After a successful build, `needs_build()` returns false.
#[test]
fn e2e_needs_build_false_after_build() {
    let rt = require_runtime!();
    let (_ws, dockerfile) = make_test_workspace();
    let (_dir, _config) = make_test_config();
    let tag = "ai-pod-e2e-needs:test";

    // Before build: needs_build should be true
    assert!(image::needs_build(&rt, tag, false).unwrap());

    build_image(&rt, &dockerfile, tag);

    // After build: needs_build should be false
    assert!(!image::needs_build(&rt, tag, false).unwrap());

    // With force=true it should always return true
    assert!(image::needs_build(&rt, tag, true).unwrap());

    cleanup_image(&rt, tag);
}

/// `ensure_image()` is idempotent — second call is a no-op.
#[test]
fn e2e_ensure_image_is_idempotent() {
    let rt = require_runtime!();
    let (_ws, dockerfile) = make_test_workspace();
    let (_dir, _config) = make_test_config();
    let tag = "ai-pod-e2e-ensure:test";

    // First call builds
    ensure_image(&rt, &dockerfile, tag, false);
    assert!(!image::needs_build(&rt, tag, false).unwrap());

    // Second call should succeed without rebuilding
    ensure_image(&rt, &dockerfile, tag, false);

    cleanup_image(&rt, tag);
}

/// `image::image_name()` produces a tag the runtime accepts for a real build.
#[test]
fn e2e_image_name_produces_valid_tag() {
    let rt = require_runtime!();
    let (_ws, dockerfile) = make_test_workspace();
    let (_dir, _config) = make_test_config();

    let ws_path = _ws.path();
    let tag = image::image_name(ws_path);

    build_image(&rt, &dockerfile, &tag);
    assert!(!image::needs_build(&rt, &tag, false).unwrap());

    cleanup_image(&rt, &tag);
}

/// `container::volume_exists()` correctly reports volume state.
#[test]
fn e2e_volume_exists_lifecycle() {
    let rt = require_runtime!();
    let vol = "ai-pod-e2e-volexist";

    cleanup_volume(&rt, vol);

    // Should not exist yet
    assert!(!container::volume_exists(&rt, vol).unwrap());

    // Create via runtime
    let status = rt
        .command()
        .args(["volume", "create", vol])
        .status()
        .unwrap();
    assert!(status.success());

    // Now should exist
    assert!(container::volume_exists(&rt, vol).unwrap());

    // Remove
    cleanup_volume(&rt, vol);

    // Should not exist again
    assert!(!container::volume_exists(&rt, vol).unwrap());
}

/// `workspace::volume_name()` and `container_prefix()` produce names the
/// runtime accepts for volume and container operations.
#[test]
fn e2e_workspace_naming_works_with_runtime() {
    let rt = require_runtime!();
    let ws = tempfile::TempDir::new().unwrap();

    let vol = workspace::volume_name(ws.path());
    let prefix = workspace::container_prefix(ws.path());
    let name = workspace::new_container_name(ws.path());

    // Volume name should be usable
    cleanup_volume(&rt, &vol);
    let status = rt
        .command()
        .args(["volume", "create", &vol])
        .status()
        .unwrap();
    assert!(status.success(), "runtime rejected volume name: {}", vol);
    assert!(container::volume_exists(&rt, &vol).unwrap());

    // Container name should be usable (and starts with prefix)
    assert!(name.starts_with(&prefix));

    cleanup_volume(&rt, &vol);
}

/// `container::containers_for_prefix()` finds labeled containers.
#[test]
fn e2e_containers_for_prefix() {
    let rt = require_runtime!();
    let tag = shared_image_tag(&rt);

    let ws = tempfile::TempDir::new().unwrap();
    let prefix = workspace::container_prefix(ws.path());
    let name = workspace::new_container_name(ws.path());

    // Start a detached container with the ai-pod label
    cleanup_container(&rt, &name);
    let status = rt
        .command()
        .args([
            "run",
            "-d",
            "--name",
            &name,
            "--label",
            "managed-by=ai-pod",
            tag,
            "sleep",
            "300",
        ])
        .status()
        .unwrap();
    assert!(status.success(), "failed to start test container");

    // Production code should find it
    let found = container::containers_for_prefix(&rt, &prefix, true).unwrap();
    assert!(
        found.contains(&name),
        "containers_for_prefix did not find {}: {:?}",
        name,
        found
    );

    // Also find via non-running filter (all)
    let found_all = container::containers_for_prefix(&rt, &prefix, false).unwrap();
    assert!(found_all.contains(&name));

    cleanup_container(&rt, &name);
}

/// `container::clean_container()` removes containers and volumes for a workspace.
#[test]
fn e2e_clean_container_removes_all() {
    let rt = require_runtime!();
    let tag = shared_image_tag(&rt);

    let ws = tempfile::TempDir::new().unwrap();
    let prefix = workspace::container_prefix(ws.path());
    let vol = workspace::volume_name(ws.path());
    let name = workspace::new_container_name(ws.path());

    // Create volume
    let status = rt
        .command()
        .args(["volume", "create", &vol])
        .status()
        .unwrap();
    assert!(status.success());

    // Start a labeled container
    let status = rt
        .command()
        .args([
            "run",
            "-d",
            "--name",
            &name,
            "--label",
            "managed-by=ai-pod",
            "-v",
            "/scratch-data",
            tag,
            "sleep",
            "300",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let details = rt.command().args(["inspect", &name]).output().unwrap();
    let details: serde_json::Value = serde_json::from_slice(&details.stdout).unwrap();
    let anonymous = details[0]["Mounts"].as_array().unwrap().iter()
        .find(|m| m["Destination"] == "/scratch-data").unwrap()["Name"].as_str().unwrap().to_owned();
    // Verify both exist
    assert!(container::volume_exists(&rt, &vol).unwrap());
    assert!(
        !container::containers_for_prefix(&rt, &prefix, false)
            .unwrap()
            .is_empty()
    );

    // Also cover unlabelled helpers, orphaned masks, networks and the image.
    let helper = format!("{prefix}-init-stale");
    assert!(rt.command().args(["create", "--name", &helper, tag, "true"]).status().unwrap().success());
    let mask = workspace::mask_volume_name(ws.path(), "obsolete");
    assert!(rt.command().args(["volume", "create", &mask]).status().unwrap().success());
    let net = ai_pod::service::ensure_service_network(&rt, ws.path()).unwrap();
    let workspace_image = image::image_name(ws.path());
    assert!(rt.command().args(["tag", tag, &workspace_image]).status().unwrap().success());
    let (_cfg_dir, cfg) = make_test_config();
    let state = cfg.project_state_file(&workspace::workspace_hash(ws.path()));
    std::fs::write(&state, "{}").unwrap();
    ai_pod::config::SessionState { workspace: Some(workspace::workspace_hash(ws.path())), runtime: rt.kind, network: None }
        .save(&cfg, "orphaned-session").unwrap();
    container::clean_container(&rt, &cfg, ws.path()).unwrap();
    assert!(!container::volume_exists(&rt, &mask).unwrap());
    assert!(!container::volume_exists(&rt, &anonymous).unwrap());
    assert!(image::needs_build(&rt, &workspace_image, false).unwrap());
    assert!(!rt.command().args(["container", "inspect", &helper]).output().unwrap().status.success());
    assert!(!rt.command().args(["network", "inspect", &net]).output().unwrap().status.success());
    assert!(!state.exists());
    assert!(!cfg.session_state_file("orphaned-session").exists());
    assert!(image::clean_build_marker(ws.path()).exists());
    // Unrelated/shared images must survive.
    assert!(!image::needs_build(&rt, tag, false).unwrap());
    let dockerfile = ws.path().join(image::DOCKERFILE_NAME);
    std::fs::write(&dockerfile, format!("FROM {tag}\nRUN true\n")).unwrap();
    image::ensure_image(&rt, &dockerfile, &workspace_image, false, false).unwrap();
    assert!(!image::clean_build_marker(ws.path()).exists());
    container::clean_container(&rt, &cfg, ws.path()).unwrap();


    assert!(
        !container::volume_exists(&rt, &vol).unwrap(),
        "volume should be removed"
    );
    assert!(
        container::containers_for_prefix(&rt, &prefix, false)
            .unwrap()
            .is_empty(),
        "containers should be removed"
    );

}

/// Image built from the shared Dockerfile has `ai-pod` as the default user.
#[test]
fn e2e_container_default_user() {
    let rt = require_runtime!();
    let tag = shared_image_tag(&rt);

    let output = rt
        .command()
        .args(["run", "--rm", tag, "whoami"])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "ai-pod",
        "default user should be ai-pod"
    );
}

/// Image built from `claude.Dockerfile` has `/app` as WORKDIR.
#[test]
fn e2e_container_workdir_is_app() {
    let rt = require_runtime!();
    let tag = shared_image_tag(&rt);

    let output = rt
        .command()
        .args(["run", "--rm", tag, "pwd"])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "/app",
        "WORKDIR should be /app"
    );
}

/// True when the runtime has an image with this tag. Uses `image inspect`,
/// which both docker and podman implement (unlike `image exists`).
fn image_present(rt: &ContainerRuntime, tag: &str) -> bool {
    rt.command()
        .args(["image", "inspect", tag])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `container::refresh_skill_in_volume` drops the ai-pod skill into every
/// agent's global skills directory inside the home volume.
#[test]
fn e2e_skill_is_written_into_home_volume() {
    let rt = require_runtime!();
    let tag = shared_image_tag(&rt);
    let (_dir, config) = make_test_config();
    let ws = tempfile::TempDir::new().unwrap();
    let vol = workspace::volume_name(ws.path());
    let prefix = workspace::container_prefix(ws.path());

    cleanup_volume(&rt, &vol);
    let created = rt
        .command()
        .args(["volume", "create", &vol])
        .status()
        .unwrap();
    assert!(created.success());

    container::refresh_skill_in_volume(&rt, &config, &vol, &prefix, tag).expect("install skill");

    for path in ai_pod::skill::skill_paths("/home/ai-pod") {
        let output = rt
            .command()
            .args([
                "run",
                "--rm",
                "-v",
                &format!("{}:/home/ai-pod", vol),
                tag,
                "cat",
                &path,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "skill missing at {path}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body = String::from_utf8_lossy(&output.stdout);
        assert!(
            body.starts_with("---\n"),
            "skill at {path} lost its frontmatter"
        );
        assert!(body.contains("name: ai-pod"));
        assert!(body.contains("rebuild_image"));
        assert!(!body.contains("{{"), "unsubstituted placeholder in {path}");
    }

    // Re-running overwrites in place rather than failing on the existing file.
    container::refresh_skill_in_volume(&rt, &config, &vol, &prefix, tag).expect("reinstall skill");

    cleanup_volume(&rt, &vol);
}

/// The shell command behind the `rebuild_image` MCP tool really builds the
/// workspace image and then runs the test command in a throwaway container.
#[test]
fn e2e_rebuild_and_test_command_builds_then_tests() {
    let rt = require_runtime!();
    let (ws, dockerfile) = make_test_workspace();
    let tag = "ai-pod-e2e-rebuild:test";
    cleanup_image(&rt, tag);

    let cmd = image::rebuild_and_test_command(&rt, &dockerfile, tag, false, "git --version");
    let output = std::process::Command::new("sh")
        .args(["-c", &cmd])
        .current_dir(ws.path())
        .output()
        .expect("run rebuild command");

    assert!(
        output.status.success(),
        "rebuild+test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("git version"),
        "test command output missing: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    // The image the agent's next session would use now exists.
    assert!(
        image_present(&rt, tag),
        "rebuild should leave the image behind"
    );

    cleanup_image(&rt, tag);
}

/// A failing test command surfaces as a non-zero exit even though the build
/// itself succeeded — that is how the agent learns its tool is missing.
#[test]
fn e2e_rebuild_and_test_command_fails_when_tool_is_missing() {
    let rt = require_runtime!();
    let (ws, dockerfile) = make_test_workspace();
    let tag = "ai-pod-e2e-rebuild-fail:test";
    cleanup_image(&rt, tag);

    let cmd = image::rebuild_and_test_command(
        &rt,
        &dockerfile,
        tag,
        false,
        "definitely-not-installed --version",
    );
    let output = std::process::Command::new("sh")
        .args(["-c", &cmd])
        .current_dir(ws.path())
        .output()
        .expect("run rebuild command");

    assert!(
        !output.status.success(),
        "missing tool should fail the test"
    );
    // Build succeeded, so the image is there; only the smoke test failed.
    assert!(
        image_present(&rt, tag),
        "the build itself should have succeeded"
    );

    cleanup_image(&rt, tag);
}

// ---------------------------------------------------------------------------
// Async helpers
// ---------------------------------------------------------------------------

/// Bind to port 0, let the OS assign a free port, return it.
/// The listener is dropped immediately so the server can bind to it.
fn find_free_port() -> u16 {
    std::net::TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// ---------------------------------------------------------------------------
// Async tests (server)
// ---------------------------------------------------------------------------

/// The production HTTP server is reachable from inside a container via the
/// host gateway (`host.docker.internal` / `host.containers.internal`).
///
/// Exercises: `server::run_server()`, `rt.add_host_arg()`, `rt.host_gateway()`.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_server_reachable_from_container() {
    let rt = match try_runtime() {
        Some(rt) => rt,
        None => {
            eprintln!("SKIPPED: no container runtime (docker/podman) available");
            return;
        }
    };

    // Use the shared test image (includes curl)
    let tag = shared_image_tag(&rt);

    // Start the production server on a free port
    let port = find_free_port();
    let server_rt = rt.clone();
    let (_server_dir, server_config) = make_test_config();
    let server_handle = tokio::spawn(async move {
        let _ = server::run_server(port, server_config, server_rt).await;
    });

    // Wait for the server to become ready
    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{}/health", port);
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if client.get(&health_url).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(ready.is_ok(), "server did not become ready within 5s");

    // --- /health from inside the container ---
    let add_host = rt.add_host_arg();
    let container_health_url = format!("http://{}:{}/health", rt.host_gateway(), port);

    let output = rt
        .command()
        .args([
            "run",
            "--rm",
            &add_host,
            tag,
            "curl",
            "-sf",
            &container_health_url,
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "curl /health from container failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "ok",
        "/health should return 'ok'"
    );

    // --- /version from inside the container ---
    let container_version_url = format!("http://{}:{}/version", rt.host_gateway(), port);

    let output = rt
        .command()
        .args([
            "run",
            "--rm",
            &add_host,
            tag,
            "curl",
            "-sf",
            &container_version_url,
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "curl /version from container failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = String::from_utf8_lossy(&output.stdout);
    assert!(
        body.contains("version"),
        "/version response should contain 'version': got {}",
        body
    );

    server_handle.abort();
}

// Agent install tests (claude + opencode across all base images) are in
// tests/e2e_agents.sh — a shell script that exercises `ai-pod init` for
// every agent × image combination and verifies the agent binary runs.

// ---------------------------------------------------------------------------
// Service container tests
// ---------------------------------------------------------------------------

use ai_pod::service;

fn cleanup_network(rt: &ContainerRuntime, name: &str) {
    let _ = rt.command().args(["network", "rm", "-f", name]).output();
}

/// Stand up a fake "main" container (sleeping) named like an ai-pod container
/// so the service module's helpers can find it. Mirrors what production's
/// `container::launch_container` does: ensures the per-workspace service
/// network exists and attaches the main to it at launch time.
fn start_fake_main(rt: &ContainerRuntime, workspace: &Path, session_id: &str) -> String {
    let name = workspace::container_name_for(workspace, session_id);
    let net = service::ensure_service_network(rt, workspace).expect("ensure service network");
    let img = SERVICE_TEST_IMAGE;
    let _ = rt.command().args(["pull", img]).output();
    let status = rt
        .command()
        .args([
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--label",
            "managed-by=ai-pod",
            "--network",
            &net,
            img,
            "sleep",
            "600",
        ])
        .output()
        .expect("spawn fake main");
    assert!(
        status.status.success(),
        "fake main container failed to start: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    name
}

/// Container image used by the service e2e tests. Picked because the sandbox
/// only allows the Microsoft Container Registry; Docker Hub's CDN is blocked.
/// The image just needs `sh` and `sleep`/`getent` for the assertions below.
const SERVICE_TEST_IMAGE: &str = "mcr.microsoft.com/cbl-mariner/base/core:2.0";

/// `ensure_service_network` creates the network when missing and is idempotent.
#[test]
fn e2e_service_network_create_idempotent() {
    let rt = require_runtime!();
    let ws_dir = tempfile::TempDir::new().unwrap();
    let workspace = ws_dir.path();
    let net = workspace::service_network_name(workspace);
    cleanup_network(&rt, &net);

    let n1 = service::ensure_service_network(&rt, workspace).unwrap();
    let n2 = service::ensure_service_network(&rt, workspace).unwrap();
    assert_eq!(n1, net);
    assert_eq!(n2, net);

    let status = rt
        .command()
        .args(["network", "inspect", &net])
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "network should exist after ensure");

    cleanup_network(&rt, &net);
}

/// Start a service container, verify the main container can reach it by name,
/// then tear it down via `cleanup_services_for_session`.
#[test]
fn e2e_service_start_reach_cleanup() {
    let rt = require_runtime!();
    let ws_dir = tempfile::TempDir::new().unwrap();
    let workspace = ws_dir.path();
    let session_id = "e2etest0";
    let net = workspace::service_network_name(workspace);
    let main_name = workspace::container_name_for(workspace, session_id);
    let svc_container = workspace::service_container_name(workspace, session_id, "db");

    cleanup_container(&rt, &main_name);
    cleanup_container(&rt, &svc_container);
    cleanup_network(&rt, &net);

    let _ = start_fake_main(&rt, workspace, session_id);

    let started = service::start_service(
        &rt,
        workspace,
        session_id,
        None,
        SERVICE_TEST_IMAGE,
        "db",
        &[("MARKER".to_string(), "hello".to_string())],
        &["sleep".into(), "600".into()],
    )
    .expect("start_service");
    assert_eq!(started.host, "db");
    assert_eq!(started.container_name, svc_container);

    // Verify the service has the right labels.
    let inspect = rt
        .command()
        .args([
            "inspect",
            "--format",
            "{{.Config.Labels}}",
            &svc_container,
        ])
        .output()
        .unwrap();
    let labels = String::from_utf8_lossy(&inspect.stdout);
    assert!(labels.contains("ai-pod-service:true"), "labels: {labels}");
    assert!(
        labels.contains(&format!("ai-pod-parent:{session_id}")),
        "labels: {labels}"
    );

    // The main container should now resolve `db` to the service's IP via
    // docker's embedded DNS on the per-workspace network. Retry briefly to
    // give the DNS record time to propagate after `network connect`.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut resolved = false;
    let mut last_output = String::new();
    while std::time::Instant::now() < deadline {
        let out = rt
            .command()
            .args(["exec", &main_name, "getent", "hosts", "db"])
            .output();
        if let Ok(o) = out {
            if o.status.success() && !o.stdout.is_empty() {
                resolved = true;
                last_output = String::from_utf8_lossy(&o.stdout).into_owned();
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(
        resolved,
        "main container could not resolve `db` within 15s (last output: {last_output:?})"
    );

    // list_services should see exactly our one service for this session.
    let listed = service::list_services(&rt, workspace, session_id).unwrap();
    assert_eq!(listed.len(), 1, "expected 1 service, got {:?}", listed);
    assert_eq!(listed[0].name, "db");
    assert_eq!(listed[0].image, SERVICE_TEST_IMAGE);

    // Cleanup: simulate session end.
    service::cleanup_services_for_session(&rt, session_id);

    let listed_after = service::list_services(&rt, workspace, session_id).unwrap();
    assert!(
        listed_after.is_empty(),
        "service should be gone after cleanup: {:?}",
        listed_after
    );

    cleanup_container(&rt, &main_name);
    cleanup_network(&rt, &net);
}

/// `stop_service` refuses to touch a service tagged with a different parent.
#[test]
fn e2e_service_stop_respects_parent_label() {
    let rt = require_runtime!();
    let ws_dir = tempfile::TempDir::new().unwrap();
    let workspace = ws_dir.path();
    let session_a = "aaaa0001";
    let session_b = "bbbb0002";
    let net = workspace::service_network_name(workspace);
    let main_a = workspace::container_name_for(workspace, session_a);
    let svc_a = workspace::service_container_name(workspace, session_a, "svc");

    cleanup_container(&rt, &main_a);
    cleanup_container(&rt, &svc_a);
    cleanup_network(&rt, &net);

    let _ = start_fake_main(&rt, workspace, session_a);
    service::start_service(
        &rt,
        workspace,
        session_a,
        None,
        SERVICE_TEST_IMAGE,
        "svc",
        &[],
        &["sleep".into(), "600".into()],
    )
    .expect("start_service for session A");

    // Session B tries to stop session A's service — same workspace, different
    // session id. The derived container name won't match (session id is in
    // the name), so stop_service returns false without touching anything.
    let stopped = service::stop_service(&rt, workspace, session_b, "svc").unwrap();
    assert!(!stopped, "session B should not be able to stop A's service");
    // Service still alive.
    let listed = service::list_services(&rt, workspace, session_a).unwrap();
    assert_eq!(listed.len(), 1);

    // Session A can stop its own.
    let stopped_a = service::stop_service(&rt, workspace, session_a, "svc").unwrap();
    assert!(stopped_a);

    cleanup_container(&rt, &main_a);
    cleanup_network(&rt, &net);
}

/// `start_service` rejects a second start with the same name in the same session.
#[test]
fn e2e_service_name_collision_within_session() {
    let rt = require_runtime!();
    let ws_dir = tempfile::TempDir::new().unwrap();
    let workspace = ws_dir.path();
    let session_id = "coll0001";
    let net = workspace::service_network_name(workspace);
    let main_name = workspace::container_name_for(workspace, session_id);
    let svc_container = workspace::service_container_name(workspace, session_id, "dup");

    cleanup_container(&rt, &main_name);
    cleanup_container(&rt, &svc_container);
    cleanup_network(&rt, &net);

    let _ = start_fake_main(&rt, workspace, session_id);
    service::start_service(
        &rt,
        workspace,
        session_id,
        None,
        SERVICE_TEST_IMAGE,
        "dup",
        &[],
        &["sleep".into(), "600".into()],
    )
    .expect("first start");

    let err = service::start_service(
        &rt,
        workspace,
        session_id,
        None,
        SERVICE_TEST_IMAGE,
        "dup",
        &[],
        &["sleep".into(), "600".into()],
    )
    .expect_err("second start should fail");
    assert!(
        err.to_string().contains("already exists"),
        "expected name-collision error, got: {err}"
    );

    service::cleanup_services_for_session(&rt, session_id);
    cleanup_container(&rt, &main_name);
    cleanup_network(&rt, &net);
}

// ---------------------------------------------------------------------------
// Egress filtering
// ---------------------------------------------------------------------------

use ai_pod::egress;

/// A container on the filtered network reaches the upstream proxy through the
/// gateway (port 3128 on the host-gateway name) but has no direct route out,
/// and `cleanup_for_session` removes the gateway again. The production server
/// stands in for the upstream proxy: it's an HTTP server on the host.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_egress_gateway_forwards_proxy_and_blocks_direct_access() {
    let rt = match try_runtime() {
        Some(rt) => rt,
        None => {
            eprintln!("SKIPPED: no container runtime (docker/podman) available");
            return;
        }
    };
    let tag = shared_image_tag(&rt);

    let port = find_free_port();
    let server_rt = rt.clone();
    let (_server_dir, server_config) = make_test_config();
    let server_handle = tokio::spawn(async move {
        let _ = server::run_server(port, server_config, server_rt).await;
    });
    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{}/health", port);
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if client.get(&health_url).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(ready.is_ok(), "server did not become ready within 5s");

    let ws_dir = tempfile::TempDir::new().unwrap();
    let workspace = ws_dir.path();
    let session_id = "e2eegrs0";
    let cfg = egress::EgressConfig::Proxy {
        address: format!("localhost:{}", port),
    };
    let session = egress::start(&rt, workspace, session_id, &cfg, false).expect("egress::start");
    assert_eq!(session.network, egress::filtered_network_name(workspace));

    let curl = |url: &str, extra: &[&str]| {
        let mut args: Vec<String> = vec![
            "run".into(),
            "--rm".into(),
            "--network".into(),
            session.network.clone(),
            session.add_host_arg.clone(),
        ];
        args.push(tag.into());
        args.extend(["curl", "-s", "--max-time", "10"].map(String::from));
        args.extend(extra.iter().map(|s| s.to_string()));
        args.push(url.into());
        rt.command().args(&args).output().unwrap()
    };

    // Through the gateway's proxy port to the "upstream" on the host.
    let proxied = curl(
        &format!("http://{}:{}/health", rt.host_gateway(), egress::PROXY_PORT),
        &["-f"],
    );
    assert!(
        proxied.status.success(),
        "proxy port via gateway failed: {}",
        String::from_utf8_lossy(&proxied.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&proxied.stdout).trim(), "ok");

    // No direct route to the internet.
    let direct = curl("http://1.1.1.1", &["--noproxy", "*"]);
    assert!(
        !direct.status.success(),
        "direct internet access from the filtered network should fail"
    );

    egress::cleanup_for_session(&rt, session_id);
    let left = rt
        .command()
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("name={}", egress::gateway_container_name(workspace, session_id)),
            "--format",
            "{{.Names}}",
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&left.stdout).trim().is_empty());

    egress::remove_filtered_network(&rt, workspace);
    cleanup_network(&rt, &workspace::service_network_name(workspace));
    server_handle.abort();
}

#[test]
fn e2e_home_mount_parents_preserve_existing_ownership() {
    use ai_pod::config::{GlobalConfig, MountSpec};
    use std::os::unix::fs::MetadataExt;

    let rt = require_runtime!();
    let base = shared_image_tag(&rt);
    let ws = tempfile::TempDir::new().unwrap();
    let tag = image::image_name(ws.path());
    assert!(
        rt.command()
            .args(["tag", base, &tag])
            .status()
            .unwrap()
            .success()
    );
    let (_dir, config) = make_test_config();
    let cache = config.home_dir.join(".cache/tools/uv");
    let credentials = config.home_dir.join("credentials.json");
    let outside = config.home_dir.join("outside");
    let new_bind = config.home_dir.join("new-bind");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(&credentials, "test credentials").unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(&new_bind).unwrap();

    let mount = |host: &Path, target: Option<&str>| MountSpec {
        host: host.to_str().unwrap().into(),
        container: target.map(str::to_owned),
        writable: false,
    };
    let mut global = GlobalConfig {
        mounts: vec![
            mount(&cache, None),
            mount(&credentials, Some("/home/ai-pod/.claude/.credentials.json")),
            mount(&outside, Some("/opt/ai-pod-test/outside")),
        ],
    };
    global.save(&config).unwrap();

    let owner = |path: &Path| {
        let metadata = path.metadata().unwrap();
        (metadata.uid(), metadata.gid())
    };
    let sources = [&cache, &credentials, &outside, &new_bind];
    let original_owners = sources.map(|path| owner(path));
    let volume = workspace::volume_name(ws.path());
    let legacy_container = format!("legacy-{volume}");
    let events_since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let check = |extra: &str| {
        let script = format!(
            r#"
cd "$HOME"
for dir in .cache .cache/tools .claude; do
    test "$(stat -c '%u:%g' "$dir")" = "$(id -u):$(id -g)"
done
test -d .cache/tools/uv
touch .cache/tools/workspace-only
test "$(cat .claude/.credentials.json)" = 'test credentials'
test -f .claude/settings.json
test "$(stat -c '%u:%g' /opt/ai-pod-test)" = 0:0
{extra}
"#
        );
        container::run_in_container(
            &rt,
            &config,
            ws.path(),
            &tag,
            "project",
            "key",
            "sh",
            &["-ec".into(), script],
            false,
            false,
            &[],
        )
    };
    let result = check("").and_then(|()| {
        // Simulate an untracked parent left behind by an earlier launch.
        let status = rt
            .command()
            .args([
                "run",
                "--rm",
                "--name",
                &legacy_container,
                "--user",
                "0:0",
                "--network",
                "none",
                "-v",
                &format!("{volume}:/home/ai-pod:z"),
                "--entrypoint",
                "sh",
                &tag,
                "-ec",
                "mkdir -p /home/ai-pod/.cache/legacy; printf preserved > /home/ai-pod/.cache/legacy/keep; chown 0:0 /home/ai-pod/.cache/legacy",
            ])
            .status()?;
        anyhow::ensure!(status.success(), "could not set up legacy mount parent");
        global
            .mounts
            .push(mount(&new_bind, Some("/home/ai-pod/.cache/legacy/nested/data")));
        global.save(&config)?;
        let check_new = r#"
test -d .cache/legacy/nested/data
test "$(stat -c '%u:%g' .cache/legacy)" = 0:0
test "$(cat .cache/legacy/keep)" = preserved
"#;
        check(check_new)?;
        check(check_new)
    });
    container::clean_container(&rt, &config, ws.path()).unwrap();
    result.unwrap();
    assert_eq!(original_owners, sources.map(|path| owner(path)));

    let events = container_create_events(&rt, &events_since);
    let prefix = workspace::container_prefix(ws.path());
    let mut helpers_per_launch = Vec::new();
    for event in &events {
        let image = event["Image"]
            .as_str()
            .or_else(|| event["Actor"]["Attributes"]["image"].as_str())
            .unwrap_or_default()
            .trim_start_matches("localhost/")
            .trim_end_matches(":latest");
        if image != tag {
            continue;
        }
        let name = event["Name"]
            .as_str()
            .or_else(|| event["Actor"]["Attributes"]["name"].as_str())
            .unwrap_or_default()
            .trim_start_matches('/');
        if name.starts_with(&prefix) {
            helpers_per_launch.push(0);
        } else if name != legacy_container
            && let Some(helpers) = helpers_per_launch.last_mut()
        {
            *helpers += 1;
        }
    }
    assert_eq!(helpers_per_launch, [1, 1, 0]);
}

/// Home setup is versioned and every injected file belongs to the image USER,
/// including when a Dockerfile changes both the user and home directory.
#[test]
fn e2e_home_injection_version_and_image_user() {
    let rt = require_runtime!();
    let base = shared_image_tag(&rt);
    let ws = tempfile::TempDir::new().unwrap();
    let dockerfile = ws.path().join(image::DOCKERFILE_NAME);
    std::fs::write(
        ws.path().join("fake-agent"),
        r#"#!/bin/sh
set -eu
test "$#" = 1 && test "$1" = 'one two'
test -z "${AI_POD_CLAUDE_MCP_CONFIG+x}"
test -z "${AI_POD_CODEX_PLAYWRIGHT_CONFIG+x}"

"#,
    )
    .unwrap();
    std::fs::write(&dockerfile, format!("FROM {base}\nUSER root\nCOPY fake-agent /usr/bin/claude\nCOPY fake-agent /usr/bin/codex\nRUN chmod 755 /usr/bin/claude /usr/bin/codex && useradd -m -u 2345 -d /home/developer developer\nUSER developer\nENV HOME=/home/developer\nCMD [\"true\"]\n")).unwrap();
    let tag = image::image_name(ws.path());
    build_image(&rt, &dockerfile, &tag);
    let (_dir, config) = make_test_config();
    std::fs::create_dir_all(config.codex_dir()).unwrap();
    std::fs::create_dir_all(config.home_dir.join(".claude")).unwrap();
    std::fs::write(
        config.codex_dir().join("AGENTS.md"),
        "Keep my Codex preferences.\n",
    )
    .unwrap();
    // Exceed Linux's per-argument limit to catch inline-script regressions.
    let large_instructions = format!(
        "Keep my Claude preferences.\n{}",
        "Extra instruction line.\n".repeat(20_000)
    );
    std::fs::write(config.claude_md_path(), &large_instructions).unwrap();

    let events_since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let calls = std::cell::Cell::new(0usize);
    let run = |script: &str, playwright: bool| {
        calls.set(calls.get() + 1);
        container::run_in_container(
            &rt,
            &config,
            ws.path(),
            &tag,
            "project",
            "key",
            "sh",
            &["-c".into(), script.into()],
            false,
            playwright,
            &[],
        )
        .unwrap();
    };
    run(
        "test \"$HOME\" = /home/developer && test \"$(id -u)\" = 2345 && test \"$(stat -c %u $HOME/.claude.json)\" = 2345 && test \"$(stat -c %u $HOME/.codex/config.toml)\" = 2345 && test \"$(stat -c %u $HOME/.claude/skills/ai-pod/SKILL.md)\" = 2345 && printf preserved > $HOME/.claude/skills/ai-pod/SKILL.md && printf auth > $HOME/.codex/auth.json",
        false,
    );
    run(
        r#"test -z "$(find "$HOME" -maxdepth 1 -name '.ai-pod-init-*.sh' -print)" && test "$(wc -c < "$HOME/.claude/CLAUDE.md")" -gt 400000"#,
        false,
    );
    let volume = workspace::volume_name(ws.path());
    let output = rt
        .command()
        .args(["volume", "inspect", &volume])
        .output()
        .unwrap();
    let inspect: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        inspect[0]["Labels"][container::HOME_VERSION_LABEL],
        env!("CARGO_PKG_VERSION")
    );
    let absent = r#"! grep -q '8931/mcp' "$HOME/.claude.json" && ! grep -q '8931/mcp' "$HOME/.codex/config.toml" && ! printf %s "$OPENCODE_CONFIG_CONTENT" | grep -q '8931/mcp'"#;
    let present = r#"grep -q '8931/mcp' "$HOME/.claude.json" && grep -q '8931/mcp' "$HOME/.codex/config.toml" && printf %s "$OPENCODE_CONFIG_CONTENT" | grep -q '8931/mcp'"#;
    run(absent, false);
    run(
        r#"grep -q 'Keep my Codex preferences.' "$HOME/.codex/AGENTS.md" && grep -q 'ai-pod --playwright' "$HOME/.claude/CLAUDE.md" && cd "$HOME" && sha256sum .claude.json .codex/config.toml > .config-checksums"#,
        false,
    );
    run(
        r#"cd "$HOME" && sha256sum -c .config-checksums && test "$(cat .claude/skills/ai-pod/SKILL.md)" = preserved && test "$(cat .codex/auth.json)" = auth"#,
        false,
    );
    run(present, true);
    run(
        r#"cd "$HOME" && sha256sum .claude.json .codex/config.toml > .config-checksums"#,
        true,
    );
    run(
        r#"cd "$HOME" && sha256sum -c .config-checksums && test "$(cat .claude/skills/ai-pod/SKILL.md)" = preserved"#,
        true,
    );
    // Editing the file directly must be detected without relying on a state tag.
    run(
        r#"sed -i '/^\[mcp_servers\.playwright\]/,$d' "$HOME/.codex/config.toml""#,
        true,
    );
    run(present, true);
    for playwright in [false, true] {
        for agent in ["claude", "codex"] {
            calls.set(calls.get() + 1);
            container::run_in_container(
                &rt,
                &config,
                ws.path(),
                &tag,
                "project",
                "key",
                agent,
                &["one two".into()],
                false,
                playwright,
                &[],
            )
            .unwrap();
        }
    }
    run(absent, false);
    run(
        r#"cd "$HOME" && sha256sum .claude.json .codex/config.toml > .config-checksums"#,
        false,
    );
    run(
        r#"cd "$HOME" && sha256sum -c .config-checksums && printf '{"enabledPlugins":{"pod-only@m":true}}' > .claude/settings.json && printf old-version > .ai-pod-version"#,
        false,
    );
    run(
        r#"grep -q '^name: ai-pod$' "$HOME/.claude/skills/ai-pod/SKILL.md" && test "$(cat "$HOME/.codex/auth.json")" = auth && grep -q '"pod-only@m": true' "$HOME/.claude/settings.json" && grep -q notify_user "$HOME/.claude/settings.json""#,
        false,
    );
    let prefix = workspace::container_prefix(ws.path());
    let names: std::collections::HashSet<String> = container_create_events(&rt, &events_since)
        .iter()
        .filter_map(|event| {
            event["Name"]
                .as_str()
                .or_else(|| event["Actor"]["Attributes"]["name"].as_str())
                .map(|n| n.trim_start_matches('/').to_owned())
        })
        .filter(|name| name.starts_with(&format!("{prefix}-")))
        .collect();
    assert_eq!(
        names.len(),
        calls.get(),
        "Each launch must create only its main container: {names:?}"
    );
    container::clean_container(&rt, &config, ws.path()).unwrap();
}
