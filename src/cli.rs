use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(ValueEnum, Clone, Debug, PartialEq)]
pub enum Agent {
    Claude,
    Opencode,
    Codex,
}

#[derive(ValueEnum, Clone, Debug, PartialEq)]
pub enum BaseImage {
    Ubuntu,
    Node,
    Rust,
    Python,
}

#[derive(Parser)]
#[command(name = "ai-pod", about = "Run AI coding agents inside Podman containers", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Skip credential file scanning
    #[arg(long)]
    pub no_credential_check: bool,

    /// Force image rebuild without Docker/Podman layer cache
    #[arg(long)]
    pub rebuild: bool,

    /// Build image without Docker/Podman layer cache
    #[arg(long)]
    pub no_cache: bool,

    /// Override workspace directory (default: cwd)
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Print podman/docker commands instead of executing them
    #[arg(long)]
    pub dry_run: bool,

    /// Publish a container port to the host (repeatable; passed directly to Podman/Docker)
    #[arg(short = 'p', long, value_name = "PORT")]
    pub publish: Vec<String>,

    /// Container runtime to use (overrides AI_POD_RUNTIME and autodetect)
    #[arg(long, value_enum)]
    pub runtime: Option<crate::runtime::RuntimeKind>,

    /// Start Playwright MCP on the host and expose it to the agent in the
    /// container, so it drives a real browser with your own logins.
    /// Without this flag the managed Playwright MCP entry is removed.
    #[arg(long)]
    pub playwright: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Build the container image only
    Build,

    /// Start the shared MCP server on port 7822
    Serve,

    /// Create ai-pod.Dockerfile in the workspace for editing
    Init {
        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,

        /// Agent to start in the container (interactive if omitted)
        #[arg(long, value_enum)]
        agent: Option<Agent>,

        /// Base image for the container (interactive if omitted)
        #[arg(long, value_enum)]
        image: Option<BaseImage>,
    },

    /// Attach to a running ai-pod container session
    Attach,

    /// List all ai-pod containers
    List,

    /// Remove workspace containers, image, volumes, networks, and runtime state
    Clean {
        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },

    /// Run a command in the container, overriding the default
    Run {
        /// Command to run (e.g. bash, claude)
        command: String,

        /// Arguments to pass to the command
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// View and manage host commands for the current workspace
    Commands {
        #[command(subcommand)]
        action: Option<CommandsAction>,
    },

    /// View and manage service containers (postgres, redis, etc.) started by
    /// agents in the current workspace. Run with no subcommand for a TUI.
    Services {
        #[command(subcommand)]
        action: Option<ServicesAction>,
    },

    /// Manage the whitelist of always-allowed commands for a workspace.
    /// Run with no subcommand to open an interactive TUI.
    Allowed {
        #[command(subcommand)]
        action: Option<AllowedAction>,
    },

    /// Manage sensitive files in the workspace — hide them from the AI,
    /// expose them, or silence startup warnings.
    /// Run with no subcommand to open an interactive TUI.
    EnvFiles {
        #[command(subcommand)]
        action: Option<EnvFilesAction>,

        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },

    /// Shadow-mount top-level workspace directories with isolated per-workspace volumes.
    /// A masked directory inside the container is backed by a named volume instead of
    /// the host's workspace, so container-only artifacts (e.g. node_modules) don't leak out.
    Mask {
        #[command(subcommand)]
        action: MaskAction,
    },

    /// Filter the agent's network traffic through an HTTP proxy for the
    /// current workspace. Run with no subcommand to show the current setting.
    Egress {
        #[command(subcommand)]
        action: Option<EgressAction>,

        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },

    /// Manage host-path bind mounts: global (every ai-pod container) or,
    /// with `--workspace`, only this workspace's containers.
    Mount {
        #[command(subcommand)]
        action: MountAction,
    },

    /// Update ai-pod to the latest release
    Update,
}

#[derive(Subcommand)]
pub enum MaskAction {
    /// List all masked directories for the current workspace
    List {
        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Mask a top-level directory with an isolated per-workspace volume
    Add {
        /// Top-level directory name under /app (e.g. node_modules, target)
        dir: String,
        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Stop masking a directory and delete its shadow volume
    Remove {
        /// Top-level directory name to stop masking
        dir: String,
        /// Workspace path (default: cwd)
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum EgressAction {
    /// Show the egress filter configured for this workspace
    Status,
    /// Send all traffic through a proxy you already run (e.g. squid on the
    /// host). `localhost` refers to the host machine.
    Proxy {
        /// `host:port` of the proxy, e.g. `localhost:3128`
        address: String,
    },
    /// Start a proxy container from this image for every session
    /// (e.g. `ubuntu/squid` with your own allow-list mounted in).
    Image {
        /// Proxy image, e.g. `docker.io/ubuntu/squid`
        image: String,
        /// Port the proxy listens on inside its container
        #[arg(long, default_value_t = 3128)]
        port: u16,
        /// Volume for the proxy container (repeatable; passed directly to
        /// Podman/Docker), e.g. `~/squid.conf:/etc/squid/squid.conf:ro`
        #[arg(short = 'v', long = "volume", value_name = "VOLUME")]
        volumes: Vec<String>,
    },
    /// Disable egress filtering (unrestricted network access)
    Off,
}

#[derive(Subcommand)]
pub enum CommandsAction {
    /// Plain list (one row per command)
    List {
        /// Show commands across all sessions for this workspace.
        #[arg(long)]
        all: bool,
    },
    /// Run a host command (same approval flow as MCP `run_command`)
    Run {
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Stop a running command
    Kill {
        command_id: String,
        /// Session id (optional; resolved from list if omitted)
        #[arg(long)]
        session: Option<String>,
    },
    /// Print stdout/stderr/exit for a command
    Logs {
        command_id: String,
        #[arg(long)]
        session: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ServicesAction {
    /// Plain list (one row per service)
    List,
    /// Print recent log output for a service
    Logs {
        name: String,
        /// Session id (optional; resolved from the workspace if exactly one session owns the name)
        #[arg(long)]
        session: Option<String>,
        /// Number of trailing log lines to print
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Stop and remove a service container
    Stop {
        name: String,
        /// Session id (optional; resolved from the workspace if exactly one session owns the name)
        #[arg(long)]
        session: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum EnvFilesAction {
    /// Print a list of all detected sensitive files with their status
    List,
    /// Move a workspace file into ~/.env-files/<slug>/ and replace with a symlink
    Hide {
        /// Path relative to the workspace
        path: String,
    },
    /// Restore a hidden file back into the workspace
    Unhide {
        /// Path relative to the workspace
        path: String,
    },
    /// Suppress future startup warnings for a workspace file (keeps it readable by the AI)
    Ignore {
        /// Path relative to the workspace
        path: String,
    },
    /// Re-enable startup warnings for a previously ignored file
    Unignore {
        /// Path relative to the workspace
        path: String,
    },
}

#[derive(Subcommand)]
pub enum MountAction {
    /// List global mounts and the current workspace's mounts
    List {
        /// Only list this workspace's mounts
        #[arg(long)]
        workspace: bool,
        /// Workspace path (default: cwd). Unlike add/remove, does not
        /// require --workspace.
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Add a host path to the global mount list (or, with `--workspace`,
    /// to this workspace's mount list).
    /// Spec is `host[:container]`; if container is omitted, the host
    /// path must be under $HOME and is mirrored under /home/ai-pod.
    Add {
        /// `host[:container]` — e.g. `~/.claude/skills` or `/etc/foo:/run/foo`
        spec: String,
        /// Mount as read-write (default: read-only)
        #[arg(long)]
        writable: bool,
        /// Skip the interactive confirmation when the path matches a built-in
        /// warn-list (credentials, system paths, ai-pod's own state, etc.).
        #[arg(long, short = 'y')]
        yes: bool,
        /// Apply only to this workspace's containers. Overrides a global
        /// mount with the same container path.
        #[arg(long)]
        workspace: bool,
        /// Workspace path (default: cwd)
        #[arg(long, requires = "workspace")]
        workdir: Option<PathBuf>,
    },
    /// Remove a mount by host path (use the exact host path from `mount list`).
    Remove {
        /// Host path of the mount to remove
        host: String,
        /// Remove from this workspace's mounts instead of the global list
        #[arg(long)]
        workspace: bool,
        /// Workspace path (default: cwd)
        #[arg(long, requires = "workspace")]
        workdir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum AllowedAction {
    /// List whitelisted commands
    List {
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Add a command to the whitelist
    Add {
        command: String,
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
    /// Remove a command from the whitelist
    Remove {
        command: String,
        #[arg(long)]
        workdir: Option<PathBuf>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_supports_only_glibc_base_images() {
        for image in ["ubuntu", "node", "rust", "python"] {
            assert!(Cli::try_parse_from(["ai-pod", "init", "--image", image]).is_ok());
        }
        assert!(Cli::try_parse_from(["ai-pod", "init", "--image", "alpine"]).is_err());
    }

    #[test]
    fn publish_preserves_runtime_syntax_and_command_args() {
        let cli = Cli::try_parse_from([
            "ai-pod",
            "-p",
            "127.0.0.1:8080:80",
            "--publish=8000-8005:8000-8005/tcp",
            "-p",
            "53/udp",
            "run",
            "echo",
            "-p",
            "command-arg",
        ])
        .unwrap();
        assert_eq!(
            cli.publish,
            [
                "127.0.0.1:8080:80",
                "8000-8005:8000-8005/tcp",
                "53/udp",
            ]
        );
        match cli.command.unwrap() {
            Command::Run { command, args } => {
                assert_eq!(command, "echo");
                assert_eq!(args, ["-p", "command-arg"]);
            }
            _ => panic!("expected run command"),
        }
    }

    #[test]
    fn mount_add_parses_workspace_scope() {
        let cli = Cli::try_parse_from([
            "ai-pod",
            "mount",
            "add",
            "~/data:/data",
            "--writable",
            "--workspace",
            "--workdir",
            "/home/u/proj",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Mount {
                action:
                    MountAction::Add {
                        spec,
                        writable,
                        yes,
                        workspace,
                        workdir,
                    },
            } => {
                assert_eq!(spec, "~/data:/data");
                assert!(writable && workspace && !yes);
                assert_eq!(workdir, Some(PathBuf::from("/home/u/proj")));
            }
            _ => panic!("expected mount add"),
        }
    }

    #[test]
    fn mount_add_defaults_to_global_scope() {
        let cli = Cli::try_parse_from(["ai-pod", "mount", "add", "~/x"]).unwrap();
        match cli.command.unwrap() {
            Command::Mount {
                action:
                    MountAction::Add {
                        workspace, workdir, ..
                    },
            } => {
                assert!(!workspace);
                assert_eq!(workdir, None);
            }
            _ => panic!("expected mount add"),
        }
    }

    #[test]
    fn mount_workdir_requires_workspace_flag() {
        assert!(Cli::try_parse_from(["ai-pod", "mount", "add", "~/x", "--workdir", "/p"]).is_err());
        assert!(
            Cli::try_parse_from(["ai-pod", "mount", "remove", "~/x", "--workdir", "/p"]).is_err()
        );
    }

    #[test]
    fn publish_is_optional_but_requires_a_value() {
        assert!(Cli::try_parse_from(["ai-pod"]).unwrap().publish.is_empty());
        assert!(Cli::try_parse_from(["ai-pod", "-p"]).is_err());
        assert!(Cli::try_parse_from(["ai-pod", "--publish"]).is_err());
    }
}
