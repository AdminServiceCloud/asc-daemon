//! `asc` — CLI and daemon entry point (`asc serve` runs the daemon itself,
//! everything else is management commands).

use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

mod complete;
mod db;
mod fail2ban;
mod firewall;
mod select;
mod wireguard;

use asc_daemon::daemon::apps::compose_services::ServiceAction as ComposeServiceAction;
use asc_daemon::daemon::apps::meta::Runtime;
use asc_daemon::daemon::apps::{
    AppManager, AppStats, AppStatus, ImageSource, Outcome, RuntimeState, SetupIncomplete,
    UserContext,
};
use asc_daemon::daemon::client::{self, RemoteApp};
use asc_daemon::daemon::config::{Config, TlsMode};
use asc_daemon::daemon::docker;
use asc_daemon::daemon::i18n::{self, Lang, Msg, t, tf, tf2, tf3};
use asc_daemon::daemon::mcp;
use asc_daemon::daemon::monitor;
use asc_daemon::daemon::pkg::{self, RegistryClient, SourceList};
use asc_daemon::daemon::platform;
use asc_daemon::daemon::progress;
use asc_daemon::daemon::service::{self, ServiceState};
use asc_daemon::daemon::{logging, server};

#[derive(Parser)]
#[command(
    name = "asc",
    version,
    about = "AdminService.Cloud daemon & CLI — manage apps, backups, monitoring and more"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Args)]
struct UpgradeArgs {
    /// Installed app name or id, optionally pinned to a tag with @version
    spec: String,
    /// Switch to this Git branch and track it on future upgrades (excludes @version)
    #[arg(long)]
    branch: Option<String>,
    /// Pull once and rebuild only this Compose service (repeat for more services)
    #[arg(long, value_name = "SERVICE")]
    service: Vec<String>,
    /// Update Git sources without rebuilding or restarting containers
    #[arg(long, conflicts_with = "service")]
    pull_only: bool,
}

impl UpgradeArgs {
    fn plan(self) -> anyhow::Result<(String, pkg::UpgradeRef, pkg::UpgradeMode)> {
        if self.branch.is_some() && self.spec.contains('@') {
            anyhow::bail!(t(Msg::UpgradeBranchWithVersion));
        }
        let target = self.branch.map(pkg::UpgradeRef::Branch).unwrap_or_default();
        let mode = if self.pull_only {
            pkg::UpgradeMode::PullOnly
        } else if self.service.is_empty() {
            pkg::UpgradeMode::Full
        } else {
            pkg::UpgradeMode::Services(self.service)
        };
        Ok((self.spec, target, mode))
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground (used by the systemd service)
    Serve,
    /// Expose the local daemon as a stdio Model Context Protocol server
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Manage the daemon system service (systemd)
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Inspect the daemon API and manage its bearer tokens
    Api {
        #[command(subcommand)]
        action: ApiAction,
    },
    /// Show daemon version, service state and apps summary
    Status,
    /// Show the machine's hardware: bare metal or virtual, CPU, board,
    /// memory modules, disks, GPUs (with the PCI address an app's `gpus`
    /// setting takes) and the current temperature of every sensor
    Hardware {
        /// Print machine-readable JSON instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Connect this node to an AdminService.Cloud platform using a one-time
    /// registration token issued in the panel
    Connect {
        /// One-time registration token from the platform
        token: String,
        /// Platform base URL (default https://adminservice.cloud)
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },
    /// Show CPU, memory and disk usage per app, like `docker stats
    /// --no-stream` (your own apps; run under sudo to see everyone's,
    /// grouped by owner)
    Stats {
        /// Sort rows by consumption
        #[arg(long, value_enum, default_value_t = StatsSort::Cpu)]
        sort: StatsSort,
        /// Keep refreshing in place until interrupted (Ctrl+C), like plain
        /// `docker stats`
        #[arg(long)]
        live: bool,
    },
    /// Manage apps (your own; run under sudo to manage everyone's)
    App {
        #[command(subcommand)]
        action: AppAction,
    },
    /// List apps, shorthand for `asc app list` (root sees all users' apps).
    /// `asc ls ports|disk|stats` switch to the ports, disk-usage or live
    /// stats views of the same apps
    #[command(visible_alias = "ps")]
    Ls {
        #[command(subcommand)]
        action: Option<LsAction>,
    },
    /// Show published ports per app, shorthand for `asc app ports` (root sees
    /// all users' apps): each app and the host ports it publishes, with the
    /// container port after `->` when the two differ
    Ports {
        /// Real listening ports on the host, not just what apps
        /// declare: merges /proc with Docker and app attribution
        #[arg(short, long)]
        listening: bool,
    },
    /// Show disk usage, shorthand for `asc app disk` (root sees all users'
    /// apps): total space occupied by apps as a bar against the store's
    /// filesystem capacity, then each app's own usage, largest first
    Disk,
    /// List installed stacks (`asc.stack.yaml` packages) and their member
    /// apps, hierarchically (root sees all users' apps); apps installed on
    /// their own, outside any stack, are not shown here — see `asc ls`
    Stacks,
    /// Install from a registry (<name>, <stack> or <stack>/<app>, with
    /// optional @<version>) or directly from a git repository URL
    /// (https://, ssh:// or git@host:path)
    Install {
        spec: String,
        /// Registry source to install from (when several provide the
        /// package; not used for a direct repository install)
        #[arg(long)]
        source: Option<String>,
        /// Custom app name (skips the interactive prompt); commands accept
        /// it interchangeably with the app id
        #[arg(long)]
        name: Option<String>,
        /// Branch to check out (direct repository installs only)
        #[arg(long, conflicts_with = "tag")]
        branch: Option<String>,
        /// Tag to check out (direct repository installs only)
        #[arg(long, conflicts_with = "branch")]
        tag: Option<String>,
        /// In-repository subdirectory of the manifest, for a monorepo
        /// package (direct repository installs only)
        #[arg(long)]
        path: Option<String>,
        /// One app of a stack instead of every non-optional one (direct
        /// repository installs only; a registry spec uses <stack>/<app>)
        #[arg(long = "app")]
        stack_app: Option<String>,
        /// Pull the prebuilt image when the manifest offers both `image` and
        /// `image-build`; skips the interactive choice
        #[arg(long, conflicts_with = "build")]
        image: bool,
        /// Build the image locally when the manifest offers both `image` and
        /// `image-build`; skips the interactive choice
        #[arg(long, conflicts_with = "image")]
        build: bool,
        /// Install even though the host cannot currently cover the
        /// package's declared requirements or runtime quota; skips the
        /// interactive prompt
        #[arg(long)]
        force: bool,
        /// Install as one of the methods `asc inspect` reports instead of
        /// the package's own asc.yaml (direct repository installs only)
        #[arg(long, value_enum)]
        method: Option<InstallMethodArg>,
    },
    /// Attach to an app's console: live output + stdin (Docker apps)
    Attach { id: String },
    /// Upgrade an app to a new version: <name> (latest) or <name>@<version>
    Upgrade(UpgradeArgs),
    /// Rebuild an app without changing its version: pull or build its images
    /// afresh and recreate its containers (same as `asc app rebuild`)
    Rebuild {
        /// App id or name
        app: String,
        /// Rebuild one service of a docker compose app only (implies
        /// --no-pull)
        #[arg(long)]
        service: Option<String>,
        /// Do not fetch the branch or tag the app follows first
        #[arg(long)]
        no_pull: bool,
    },
    /// Search packages in the configured registries
    Search { query: String },
    /// Refresh registry indexes (bypass the cache)
    Update,
    /// Inspect the node's Docker Engine: every container on the host, not
    /// just ASC apps (root only)
    Docker {
        #[command(subcommand)]
        action: DockerAction,
    },
    /// Manage registry sources: your own list; under sudo — the system list
    /// shared by all users
    Source {
        #[command(subcommand)]
        action: SourceAction,
    },
    /// Manage git authorization for private package repositories
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Create, restore and manage app backups
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
    /// Scheduled jobs: reboots, app start/stop/restart/update, backups,
    /// shell commands and HTTP checks, run by the daemon
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// The node's web server: nginx, sites proxied to apps, Let's Encrypt
    /// and Cloudflare real IP
    Web {
        #[command(subcommand)]
        action: WebAction,
    },
    /// The node's firewall: nftables rules with an automatic rollback,
    /// allow/block lists of addresses and an expert RAW mode
    Firewall {
        #[command(subcommand)]
        action: firewall::FirewallAction,
    },
    /// The node's fail2ban: install it, switch jails on and off, list and
    /// release bans
    Fail2ban {
        #[command(subcommand)]
        action: fail2ban::Fail2banAction,
    },
    /// The node's WireGuard: tunnels, peers with generated keys and client
    /// configs, import of a ready .conf
    Wireguard {
        #[command(subcommand)]
        action: wireguard::WireguardAction,
    },
    /// Manage daemon configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// The daemon's local database: the index of installed apps, mirroring
    /// every app's `.asc/` (status, verify against the files, rebuild)
    Db {
        #[command(subcommand)]
        action: db::DbAction,
    },
    /// Manage auto-updates (proxies to `asc-updater auto ...`)
    Autoupdate {
        /// enable | disable | status
        action: String,
    },
    /// Print the shell completion script for bash, zsh or fish;
    /// `asc completion bash > /usr/share/bash-completion/completions/asc`
    /// installs it system-wide, which the installer already does
    Completion {
        /// Shell to generate for
        shell: complete::Shell,
    },
    /// Internal: candidates for the word being completed. Called by the
    /// completion scripts on every Tab press, never by a user — it takes the
    /// tokenized command line and prints one candidate per line.
    #[command(name = "__complete", hide = true, disable_help_flag = true)]
    Complete {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum StatsSort {
    Cpu,
    Mem,
}

/// `asc install <url> --method <kind>`: install as something other
/// than the package's own asc.yaml — the kinds the daemon has an install
/// path for. Kept as its own clap enum rather than
/// `pkg::detect::InstallMethod` itself, so the flag's accepted values don't
/// grow the moment detection learns a new kind (Swarm/Kubernetes/Helm are
/// detected, not installable, and have no business showing up as a value
/// here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum InstallMethodArg {
    /// A bare Dockerfile, built into a `type: docker` app
    Dockerfile,
    /// A bare compose file, run as a `docker compose` project (needs the
    /// `docker compose` plugin on the host)
    DockerCompose,
}

impl From<InstallMethodArg> for pkg::InstallMethod {
    fn from(arg: InstallMethodArg) -> Self {
        match arg {
            InstallMethodArg::Dockerfile => pkg::InstallMethod::Dockerfile,
            InstallMethodArg::DockerCompose => pkg::InstallMethod::DockerCompose,
        }
    }
}

#[derive(Subcommand)]
enum McpAction {
    /// Serve MCP over stdin/stdout; access follows the process UID
    Serve,
}

/// Views of the app list reachable as `asc ls <view>` — the same apps seen
/// through ports, disk usage or live stats. Each mirrors a top-level command
/// (`asc ports` / `asc disk` / `asc stats`) so both spellings stay in step.
#[derive(Subcommand)]
enum LsAction {
    /// Published ports per app (same as `asc ports`)
    Ports,
    /// Disk usage per app (same as `asc disk`)
    Disk,
    /// CPU, memory and disk stats per app (same as `asc stats`)
    Stats,
}

/// `asc docker <action>`: the node's Docker Engine as a
/// whole, not just ASC's own apps. Root only — a container ASC did not
/// create has no owner to authorize a non-root caller against.
#[derive(Subcommand)]
enum DockerAction {
    /// List containers on this host, ASC-managed or not
    Ps {
        /// Include stopped containers
        #[arg(short, long)]
        all: bool,
        /// Ask the Engine for container sizes (walks every writable layer)
        #[arg(short, long)]
        size: bool,
    },
    /// Live CPU and memory of containers (samples twice ~500 ms apart)
    Stats {
        /// Container ids or names; all running containers when omitted
        ids: Vec<String>,
    },
    /// List images on this host, ASC-managed or not
    Images,
    /// List named volumes on this host
    Volumes,
    /// List networks on this host, inventory-only
    Networks,
    /// Disk usage summary, like `docker system df`
    Df,
    /// Remove unused images/volumes/build cache, one at a time —
    /// never removes anything an installed app still needs
    Prune {
        target: PruneTargetArg,
        /// Compute the plan without removing anything
        #[arg(long)]
        dry_run: bool,
        /// Images only: limit to dangling (untagged) images
        #[arg(long)]
        dangling: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PruneTargetArg {
    Images,
    Volumes,
    BuildCache,
}

impl PruneTargetArg {
    fn as_wire(self) -> &'static str {
        match self {
            PruneTargetArg::Images => "images",
            PruneTargetArg::Volumes => "volumes",
            PruneTargetArg::BuildCache => "build_cache",
        }
    }
}

#[derive(Subcommand)]
enum SourceAction {
    /// Add a registry source (https:// or file://)
    Add {
        url: String,
        /// Source name (derived from the URL when omitted)
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a source by name
    Remove { name: String },
    /// List configured sources
    List,
}

#[derive(Subcommand)]
enum AuthAction {
    /// Save credentials for a git host or an image registry
    /// (e.g. github.com/myorg, ghcr.io/myorg)
    Add {
        /// Host, host/prefix, repository URL or image reference
        target: String,
        /// What the credential authorizes against
        #[arg(long = "type", value_name = "repo|registry", default_value = "repo")]
        kind: String,
        /// Access token (https repositories and registries)
        #[arg(long)]
        token: Option<String>,
        /// SSH key for git@/ssh repositories; omit the path to pick
        /// interactively from ~/.ssh
        #[arg(long, num_args = 0..=1)]
        ssh_key: Option<Option<std::path::PathBuf>>,
        /// User name — required by image registries alongside the token
        #[arg(long)]
        username: Option<String>,
        /// Use this credential only for one app (its uuid or id from `asc ls`)
        #[arg(long)]
        app: Option<String>,
    },
    /// List configured credentials (types and methods only, never secrets)
    List,
    /// Remove credentials for a host or prefix
    Remove {
        target: String,
        /// Remove only this type; by default every type with that pattern goes
        #[arg(long = "type", value_name = "repo|registry")]
        kind: Option<String>,
    },
}

#[derive(Subcommand)]
enum BackupAction {
    /// Back up an app: repository, config and data, minus asc.backup.yaml
    /// exclusions
    Create {
        app: String,
        /// Storage to back up to (repeatable); defaults to the app's
        /// backup policy (`asc app settings`), else just 'local'
        #[arg(long = "storage")]
        storages: Vec<String>,
    },
    /// Restore an app from a backup — the app must be stopped first
    /// (destructive: replaces the app's repository, config and data)
    Restore {
        app: String,
        /// Backup name, as shown by `asc backup list`
        backup: String,
        /// Storage the backup lives on (default: local)
        #[arg(long)]
        storage: Option<String>,
    },
    /// List an app's backups on one storage, oldest first
    List {
        app: String,
        /// Storage to list (default: local)
        #[arg(long)]
        storage: Option<String>,
    },
    /// Delete an app's oldest backups on one storage beyond --keep
    Prune {
        app: String,
        /// Storage to prune (default: local)
        #[arg(long)]
        storage: Option<String>,
        #[arg(long)]
        keep: u32,
    },
    /// Manage backup storages: 'local' always exists; add S3/FTP/SFTP or
    /// another local directory
    Storage {
        #[command(subcommand)]
        action: StorageAction,
    },
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// List scheduled jobs with their next and last run
    List,
    /// Add a job: `asc schedule add daily@03:00 backup --app web --keep 7`
    Add(Box<ScheduleAddArgs>),
    /// Remove a job and its run history
    Remove { schedule: String },
    /// Enable a disabled job
    Enable { schedule: String },
    /// Disable a job without removing it
    Disable { schedule: String },
    /// Run a job now, in the foreground, and print what it produced
    Run { schedule: String },
    /// Show a job's recent runs, newest first
    Runs {
        schedule: String,
        /// How many runs to show (at most 50 are kept)
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum JobKind {
    NodeReboot,
    AppStart,
    AppStop,
    AppRestart,
    AppUpdate,
    Backup,
    Shell,
    Http,
}

/// Fields of `asc schedule add`, boxed like [`StorageAddArgs`] — one
/// variant carrying every action's options.
#[derive(clap::Args)]
struct ScheduleAddArgs {
    /// hourly, daily@HH:MM, HH:MM or a cron expression 'min hour day month weekday'
    trigger: String,
    /// What the job does
    #[arg(value_enum)]
    action: JobKind,
    /// App the action targets (app-* and backup; optional for shell)
    #[arg(long)]
    app: Option<String>,
    /// Shell command line (shell)
    #[arg(long)]
    command: Option<String>,
    /// Request URL (http)
    #[arg(long)]
    url: Option<String>,
    /// HTTP method (http, default GET)
    #[arg(long, default_value = "GET")]
    method: String,
    /// Request header 'Name: value' (http, repeatable)
    #[arg(long = "header")]
    headers: Vec<String>,
    /// Request body (http)
    #[arg(long)]
    body: Option<String>,
    /// Storage to back up to (backup, repeatable; default: the app's policy)
    #[arg(long = "storage")]
    storages: Vec<String>,
    /// Copies to keep per storage (backup)
    #[arg(long)]
    keep: Option<u32>,
    /// Timeout in seconds (shell/http, default 600, at most 3600)
    #[arg(long)]
    timeout: Option<u32>,
    /// Evaluate the trigger in UTC instead of the node's local time
    #[arg(long)]
    utc: bool,
    /// Free-form note shown in `asc schedule list`
    #[arg(long)]
    comment: Option<String>,
    /// Job id (default: generated)
    #[arg(long)]
    id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum StorageType {
    Local,
    S3,
    Ftp,
    Sftp,
}

/// Fields of `asc backup storage add`, boxed in [`StorageAction::Add`] —
/// this one variant carries every provider's fields at once (clippy's
/// `large_enum_variant`), so it is the odd one out size-wise next to
/// `List`/`Remove`.
#[derive(clap::Args)]
struct StorageAddArgs {
    name: String,
    #[arg(long, value_enum)]
    r#type: StorageType,
    #[arg(long)]
    dir: Option<String>,
    #[arg(long)]
    bucket: Option<String>,
    #[arg(long)]
    region: Option<String>,
    #[arg(long)]
    endpoint: Option<String>,
    #[arg(long)]
    access_key: Option<String>,
    #[arg(long)]
    secret_key: Option<String>,
    #[arg(long)]
    prefix: Option<String>,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    user: Option<String>,
    #[arg(long)]
    password: Option<String>,
    /// SFTP private key path (SFTP only, instead of --password)
    #[arg(long)]
    key: Option<std::path::PathBuf>,
}

#[derive(Subcommand)]
enum StorageAction {
    /// Add a storage; the required flags depend on --type (local: --dir;
    /// s3: --bucket --region [--endpoint] --access-key --secret-key
    /// [--prefix]; ftp/sftp: --host [--port] --user [--password] [--dir]
    /// [--key] (sftp only, instead of --password))
    Add(Box<StorageAddArgs>),
    /// List configured storages ('local' is always there, unlisted)
    List,
    /// Remove a configured storage ('local' cannot be removed)
    Remove { name: String },
}

#[derive(Subcommand)]
enum AppAction {
    /// List apps (root sees all users' apps, grouped by owner)
    List,
    /// Show one app's details
    Info { id: String },
    /// Show disk usage: quota bar (if a quota is set) and a breakdown by
    /// image, repository, data and custom volumes. Without an id: total
    /// space occupied by all apps, then each app's usage, largest first.
    Disk { id: Option<String> },
    /// Show published ports with their transport (`8080->3000/tcp` when the
    /// host and container sides differ). Without an id: every app and its
    /// ports as a table.
    Ports { id: Option<String> },
    /// Clone an app instance (data, env, settings) into a new one
    Clone {
        id: String,
        /// Custom name for the clone (skips the interactive prompt)
        #[arg(long)]
        name: Option<String>,
    },
    /// Install an app from a registry or a git repository URL (same as
    /// top-level `asc install`)
    Install {
        spec: String,
        /// Registry source to install from (when several provide the
        /// package; not used for a direct repository install)
        #[arg(long)]
        source: Option<String>,
        /// Custom app name (skips the interactive prompt); commands accept
        /// it interchangeably with the app id
        #[arg(long)]
        name: Option<String>,
        /// Branch to check out (direct repository installs only)
        #[arg(long, conflicts_with = "tag")]
        branch: Option<String>,
        /// Tag to check out (direct repository installs only)
        #[arg(long, conflicts_with = "branch")]
        tag: Option<String>,
        /// In-repository subdirectory of the manifest, for a monorepo
        /// package (direct repository installs only)
        #[arg(long)]
        path: Option<String>,
        /// One app of a stack instead of every non-optional one (direct
        /// repository installs only; a registry spec uses <stack>/<app>)
        #[arg(long = "app")]
        stack_app: Option<String>,
        /// Pull the prebuilt image when the manifest offers both
        #[arg(long, conflicts_with = "build")]
        image: bool,
        /// Build the image locally when the manifest offers both
        #[arg(long, conflicts_with = "image")]
        build: bool,
        /// Install even though the host cannot currently cover the
        /// package's declared requirements or runtime quota; skips the
        /// interactive prompt
        #[arg(long)]
        force: bool,
        /// Install as one of the methods `asc inspect` reports instead of
        /// the package's own asc.yaml (direct repository installs only)
        #[arg(long, value_enum)]
        method: Option<InstallMethodArg>,
    },
    /// Attach to the app's console (same as top-level `asc attach`)
    Attach { id: String },
    /// Upgrade the app to a new version (same as top-level `asc upgrade`)
    Upgrade(UpgradeArgs),
    /// Rebuild the app without changing its version: pull or build its
    /// images afresh and recreate its containers (same as top-level
    /// `asc rebuild`)
    Rebuild {
        /// App id or name
        app: String,
        /// Rebuild one service of a docker compose app only (implies
        /// --no-pull)
        #[arg(long)]
        service: Option<String>,
        /// Do not fetch the branch or tag the app follows first
        #[arg(long)]
        no_pull: bool,
    },
    /// List the services of a docker compose app: state, health, image and
    /// ports of each service's first container
    Services { id: String },
    /// Start the app and attach to its console (Docker apps, interactive
    /// terminal); use -d to start in the background
    Start {
        id: String,
        /// Detached mode: start the app without attaching to its console
        #[arg(short = 'd', long)]
        detach: bool,
        /// Start one service of a docker compose app only
        #[arg(long)]
        service: Option<String>,
        /// Start even though required first-time setup questions are
        /// unanswered (remembered until they all get an answer)
        #[arg(long)]
        force: bool,
    },
    Stop {
        id: String,
        /// Stop one service of a docker compose app only (until the app's
        /// next start, rebuild or upgrade)
        #[arg(long)]
        service: Option<String>,
    },
    /// Force-stop: SIGKILL, no graceful shutdown (for an app stuck stopping)
    Kill {
        id: String,
        /// Kill one service of a docker compose app only
        #[arg(long)]
        service: Option<String>,
    },
    Restart {
        id: String,
        /// Restart one service of a docker compose app only
        #[arg(long)]
        service: Option<String>,
        /// Restart even though required first-time setup questions are
        /// unanswered (remembered until they all get an answer)
        #[arg(long)]
        force: bool,
    },
    /// Show app logs
    Logs {
        id: String,
        /// Number of trailing lines
        #[arg(short = 'n', long, default_value_t = 100)]
        tail: usize,
        /// Prefix each line with its timestamp
        #[arg(short = 't', long)]
        timestamps: bool,
        /// Logs of one service of a docker compose app, without the
        /// service-name prefix
        #[arg(long)]
        service: Option<String>,
    },
    /// Interactively edit app settings defined in asc.settings.yaml
    Settings { id: String },
    /// Remove an app and all its data
    Remove {
        id: String,
        /// Confirm removal without prompting
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Install the service unit and enable autostart
    Install,
    /// Stop, disable and remove the service unit
    Uninstall,
    Start,
    Stop,
    Restart,
    /// Show service state
    Status,
}

/// `asc api …` — the daemon's own API surface.
#[derive(Subcommand)]
enum ApiAction {
    /// Show the listener, TLS state and API token state
    Status,
    /// Manage the API bearer tokens
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Choose how the API listener terminates TLS
    Tls {
        #[arg(value_enum)]
        mode: TlsModeArg,
        /// The DNS name the platform and operators reach this node by
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,
        /// Certificate for `files` mode
        #[arg(long, value_name = "PATH")]
        cert: Option<PathBuf>,
        /// Private key for `files` mode
        #[arg(long, value_name = "PATH")]
        key: Option<PathBuf>,
    },
    /// Set the address the API listens on (e.g. 0.0.0.0:8420)
    Listen { address: String },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum TlsModeArg {
    /// Plain HTTP — only safe while the listener stays on loopback
    Off,
    /// A certificate the daemon issues itself, pinned by the platform
    SelfSigned,
    /// A certificate the daemon obtains itself (not available yet)
    Acme,
    /// A certificate and key you install on the node
    Files,
}

impl From<TlsModeArg> for TlsMode {
    fn from(value: TlsModeArg) -> Self {
        match value {
            TlsModeArg::Off => TlsMode::Off,
            TlsModeArg::SelfSigned => TlsMode::SelfSigned,
            TlsModeArg::Acme => TlsMode::Acme,
            TlsModeArg::Files => TlsMode::Files,
        }
    }
}

#[derive(Subcommand)]
enum TokenAction {
    /// Print the primary token — the value the platform stores (root only)
    Show,
    /// Mint a short-lived access token that cannot manage tokens itself
    Issue {
        /// Lifetime in seconds; the daemon clamps it (default 600, max 3600)
        #[arg(long, value_name = "SECONDS")]
        ttl: Option<u64>,
        /// Note about who asked for it, kept in the daemon's memory
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,
    },
    /// Kill every live access token at once
    Revoke,
    /// Replace the primary token; every access token is revoked with it
    Rotate {
        /// How long the previous token keeps working, 0 to switch at once
        #[arg(long, value_name = "SECONDS")]
        grace: Option<u64>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Show or set the CLI output language (en|ru)
    Lang {
        #[arg(value_enum)]
        lang: Option<Lang>,
    },
    /// Show or set debug logging (on|off); persists to config.toml [log] level
    Debug { state: Option<OnOff> },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

impl std::fmt::Display for OnOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OnOff::On => "on",
            OnOff::Off => "off",
        })
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("asc: {err:#}");
        std::process::exit(1);
    }
}

/// Base URL of the public docs site; update here if it ever moves (e.g. a
/// custom domain) — every `--help` footer link is derived from it.
const DOCS_BASE_URL: &str = "https://docs.adminservice.cloud";

/// Docs-site URL for a command tree node, given its path from the root
/// (`path[0]` is always `"asc"`). Top-level commands get their own page
/// (`commands/app`); anything deeper is an anchor on its top-level command's
/// page (`commands/backup#storage-add`) — see `docs/commands/` in
/// asc-documentation for the page/heading convention this must match.
fn docs_url(path: &[String]) -> String {
    let tail = match path.len() {
        0 | 1 => "commands/asc".to_string(),
        2 => format!("commands/{}", path[1]),
        _ => format!("commands/{}#{}", path[1], path[2..].join("-")),
    };
    match i18n::lang() {
        Lang::Ru => format!("{DOCS_BASE_URL}/ru/{tail}"),
        Lang::En => format!("{DOCS_BASE_URL}/{tail}"),
    }
}

/// Recursively stamps every node of the command tree with an `after_help`
/// footer pointing at its docs page (see `docs_url`). Must run after
/// `i18n::set_lang` (the footer text/URL is language-dependent) and before
/// `.get_matches()` (clap prints help — and exits — from inside that call).
fn inject_help_links(cmd: &mut clap::Command, path: &[String]) {
    let footer = format!("{}: {}", t(Msg::MoreInfo), docs_url(path));
    let taken = std::mem::replace(cmd, clap::Command::new(""));
    *cmd = taken.after_help(footer);

    let child_names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_string())
        .collect();
    for (sub, name) in cmd.get_subcommands_mut().zip(child_names) {
        let mut child_path = path.to_vec();
        child_path.push(name);
        inject_help_links(sub, &child_path);
    }
}

/// Bare `asc` (no subcommand): the ASCII banner, copyright and a pointer to
/// `--help` — a welcome screen instead of a bare usage error.
fn banner_cmd() -> anyhow::Result<()> {
    println!("{}", asc_daemon::BANNER);
    println!();
    println!(
        "asc {} — AdminService.Cloud daemon & CLI",
        asc_daemon::VERSION
    );
    println!("Copyright (c) 2020 - 2026 Omar El Sayed");
    println!("https://github.com/AdminServiceCloud/asc-daemon");
    println!();
    println!("{}", t(Msg::BannerHelpHint));
    Ok(())
}

fn run() -> anyhow::Result<()> {
    // Loaded once, early, best-effort: a malformed config.toml must never
    // block `--help`/`-h` (clap prints them — and exits — from inside
    // get_matches() below, before we'd get a chance to surface a config
    // error). The same Result is consumed for real once a command is chosen.
    let config_result = Config::load();
    i18n::set_lang(
        config_result
            .as_ref()
            .map(|c| c.language)
            .unwrap_or_default(),
    );

    let mut cmd = Cli::command();
    inject_help_links(&mut cmd, &["asc".to_string()]);
    let matches = cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    // Bare `asc` (no subcommand): banner + copyright + repository link,
    // like `git` or `npm` printing a welcome screen instead of an error.
    let Some(command) = cli.command else {
        return banner_cmd();
    };
    // CLI commands die quietly on a closed pipe (`asc status | head`), like
    // any Unix tool. The daemon keeps Rust's default (SIGPIPE ignored):
    // getting killed by a log-pipe hiccup is not acceptable for a service.
    if !matches!(command, Command::Serve) {
        // SAFETY: resetting a signal disposition has no preconditions.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }

    // Completion answers before the config is required and without a tracing
    // subscriber: it runs on every Tab press inside the user's
    // shell, so an unreadable config.toml must cost a few candidates, not a
    // broken Tab key or a log line pasted into the prompt.
    match &command {
        Command::Completion { shell } => {
            print!("{}", complete::script(*shell));
            return Ok(());
        }
        Command::Complete { words } => {
            complete::run(words, &config_result.unwrap_or_default());
            return Ok(());
        }
        _ => {}
    }

    let config = config_result?;
    // Every command gets tracing, not just `serve`: `asc install` and
    // friends run package/docker logic in-process, so `asc config debug on`
    // is only useful if the CLI itself emits the debug! calls it enables.
    logging::init(&config.log.level);

    match command {
        Command::Serve => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(server::run(config)),
        Command::Mcp {
            action: McpAction::Serve,
        } => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(mcp::serve(config)),
        Command::Service { action } => service_cmd(action),
        Command::Api { action } => api_cmd(action, config.clone()),
        Command::Status => status_cmd(&config),
        Command::Hardware { json } => hardware_cmd(json),
        Command::Connect { token, url } => connect_cmd(config.clone(), &token, url.as_deref()),
        Command::Stats { sort, live } => stats_cmd(sort, live, &config),
        Command::App { action } => app_cmd(action, &config),
        Command::Ls { action } => match action {
            None => app_cmd(AppAction::List, &config),
            Some(LsAction::Ports) => app_cmd(AppAction::Ports { id: None }, &config),
            Some(LsAction::Disk) => app_cmd(AppAction::Disk { id: None }, &config),
            Some(LsAction::Stats) => stats_cmd(StatsSort::Cpu, false, &config),
        },
        Command::Ports { listening } if listening => listening_ports_cmd(&config),
        Command::Ports { .. } => app_cmd(AppAction::Ports { id: None }, &config),
        Command::Disk => app_cmd(AppAction::Disk { id: None }, &config),
        Command::Stacks => stacks_cmd(&config),
        Command::Install {
            spec,
            source,
            name,
            branch,
            tag,
            path,
            stack_app,
            image,
            build,
            force,
            method,
        } => install_cmd(
            &spec,
            source.as_deref(),
            name,
            branch.as_deref(),
            tag.as_deref(),
            path.as_deref(),
            stack_app.as_deref(),
            image_choice_flag(image, build),
            force,
            method.map(pkg::InstallMethod::from),
            &config,
        ),
        Command::Attach { id } => attach_anywhere(&id, &config),
        Command::Upgrade(args) => upgrade_cmd(args, &config),
        Command::Rebuild {
            app,
            service,
            no_pull,
        } => rebuild_cmd(&app, service.as_deref(), no_pull, &config),
        Command::Search { query } => search_cmd(&query, &config),
        Command::Update => {
            let updated = RegistryClient::new(&config)?.update()?;
            let total: usize = updated.iter().map(|s| s.packages).sum();
            for s in &updated {
                println!("{}", tf2(Msg::UpdateSourceDone, &s.source_name, s.packages));
            }
            println!("{}", tf2(Msg::UpdateDone, updated.len(), total));
            Ok(())
        }
        Command::Docker { action } => docker_cmd(action, &config),
        Command::Source { action } => source_cmd(action),
        Command::Auth { action } => auth_cmd(action),
        Command::Backup { action } => backup_cmd(action, &config),
        Command::Schedule { action } => schedule_cmd(action, &config),
        Command::Web { action } => web_cmd(action, &config),
        Command::Firewall { action } => firewall::run(action, &config),
        Command::Fail2ban { action } => fail2ban::run(action, &config),
        Command::Wireguard { action } => wireguard::run(action, &config),
        Command::Config { action } => config_cmd(action, config),
        Command::Db { action } => db::run(action, &config),
        Command::Autoupdate { action } => autoupdate_cmd(&action),
        // Both were handled above, before the config was loaded.
        Command::Completion { .. } | Command::Complete { .. } => Ok(()),
    }
}

/// `asc autoupdate ...` → `asc-updater auto ...` (the updater owns updates;
/// it must work even when the daemon is broken, hence a separate binary).
fn autoupdate_cmd(action: &str) -> anyhow::Result<()> {
    let status = std::process::Command::new("asc-updater")
        .args(["auto", action])
        .status()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!(t(Msg::UpdNotInstalled)),
            _ => anyhow::Error::new(e).context("cannot run asc-updater"),
        })?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// The daemon connection for app commands, when the local API socket is
/// present: the daemon then owns identity (SO_PEERCRED) and
/// authorization, and the CLI needs neither docker.sock access nor sudo.
/// `None` — no daemon on this host, the command runs in-process.
/// A present-but-unresponsive daemon is an error for a regular user (they
/// have no other way to the system apps) and a warned fallback for root
/// (recovery must not depend on the daemon being healthy).
fn daemon_backend(config: &Config) -> anyhow::Result<Option<client::Daemon>> {
    match client::Daemon::connect(config) {
        Ok(daemon) => Ok(daemon),
        Err(err) => {
            if UserContext::current().is_root {
                eprintln!("{}", t(Msg::DaemonDirectFallback));
                Ok(None)
            } else {
                Err(err)
            }
        }
    }
}

/// Run `op` under a "processing..." spinner (tty-gated): start/stop wait on
/// Docker or the daemon with no output of their own, and a silent terminal
/// reads as a hung command.
fn with_spinner<T>(op: impl FnOnce() -> T) -> T {
    let spinner = progress::interactive().then(|| progress::Spinner::new(t(Msg::Processing)));
    let result = op();
    if let Some(spinner) = spinner {
        spinner.finish();
    }
    result
}

/// Run a start/restart (`op(force)`); when it is refused over unanswered
/// first-time setup questions and a human is at the terminal, show why and
/// offer to go ahead anyway — the CLI's counterpart of the platform's
/// "start anyway" dialog (DMN-164). Scripts get the error as is and
/// pass `--force` themselves.
fn with_setup_override<T>(
    force: bool,
    op: impl Fn(bool) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let err = match op(force) {
        Err(err) if !force && err.downcast_ref::<SetupIncomplete>().is_some() => err,
        other => return other,
    };
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Err(err);
    }
    eprintln!("{err:#}");
    let answer = read_line(t(Msg::AppSetupForcePrompt))?;
    if !matches!(answer.to_lowercase().as_str(), "y" | "yes" | "д" | "да") {
        return Err(err);
    }
    op(true)
}

#[allow(clippy::too_many_arguments)]
fn install_cmd(
    spec: &str,
    source: Option<&str>,
    name: Option<String>,
    branch: Option<&str>,
    tag: Option<&str>,
    path: Option<&str>,
    stack_app: Option<&str>,
    image_choice: Option<ImageSource>,
    force: bool,
    install_method: Option<pkg::InstallMethod>,
    config: &Config,
) -> anyhow::Result<()> {
    let daemon = daemon_backend(config)?;
    if pkg::is_git_url(spec) {
        return install_from_git_cmd(
            spec,
            source,
            name,
            branch,
            tag,
            path,
            stack_app,
            image_choice,
            force,
            install_method,
            config,
            daemon,
        );
    }
    if branch.is_some() || tag.is_some() || path.is_some() {
        anyhow::bail!(
            "--branch, --tag and --path are only used for a direct repository install (a git URL as the spec); pin a registry version with @<version> instead"
        );
    }
    if stack_app.is_some() {
        anyhow::bail!(
            "--app is only used for a direct repository install (a git URL as the spec); a registry stack app is installed as <stack>/<app>"
        );
    }
    if install_method.is_some() {
        anyhow::bail!(
            "--method is only used for a direct repository install (a git URL as the spec); a registry package is always its own asc.yaml/asc.stack.yaml"
        );
    }
    let name = match name {
        Some(name) => Some(name),
        None => prompt_app_name(spec, config, daemon.as_ref())?,
    };
    let name = name.as_deref();
    let outcome = match &daemon {
        Some(daemon) => install_daemon_loop(
            daemon,
            spec,
            source,
            name,
            None,
            None,
            None,
            None,
            image_choice,
            force,
            None,
        )?,
        None => {
            let ctx = UserContext::current();
            let mut spec = spec.to_string();
            let mut source = source.map(str::to_string);
            let mut license_ack = false;
            let mut image_choice = image_choice;
            let mut force = force;
            // Interactive recoveries loop until the install passes or the user
            // declines: auth setup for private repositories, a source pick when
            // several provide the package, a version pick for `pkg@`,
            // an image-source pick when both are offered, license
            // consent, a resource shortfall.
            loop {
                match pkg::install(
                    config,
                    &ctx,
                    &spec,
                    source.as_deref(),
                    name,
                    license_ack,
                    image_choice,
                    force,
                    None,
                ) {
                    Ok(outcome) => break outcome,
                    Err(err) if offer_auth_setup(&err) => continue,
                    Err(err) => {
                        if let Some(chosen) = pick_version(&err)? {
                            spec = chosen.spec;
                            source = chosen.source;
                            continue;
                        }
                        if let Some(chosen) = pick_source(&err)? {
                            source = Some(chosen);
                            continue;
                        }
                        if let Some(chosen) = pick_image(&err)? {
                            image_choice = Some(chosen);
                            continue;
                        }
                        if accept_license(&err)? {
                            license_ack = true;
                            continue;
                        }
                        if accept_resources(&err)? {
                            force = true;
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
        }
    };
    print_install_outcome(&outcome);
    Ok(())
}

/// Map the mutually exclusive `--image` / `--build` flags (clap rejects both
/// at once) to an image source; neither set leaves the choice open — the
/// installer prompts, or errors non-interactively.
fn image_choice_flag(image: bool, build: bool) -> Option<ImageSource> {
    match (image, build) {
        (true, _) => Some(ImageSource::Prebuilt),
        (_, true) => Some(ImageSource::Build),
        _ => None,
    }
}

/// Install through the daemon, with the same interactive recoveries as the
/// in-process path — the client reconstructs the typed errors from the
/// structured REST payloads, so `offer_auth_setup`/`pick_source`/
/// `accept_license` work unchanged. Auth setup included: the
/// daemon looks credentials up in the *calling* user's store, so what the
/// prompt saves here is exactly what its retry then finds.
#[allow(clippy::too_many_arguments)]
fn install_daemon_loop(
    daemon: &client::Daemon,
    spec: &str,
    source: Option<&str>,
    name: Option<&str>,
    branch: Option<&str>,
    tag: Option<&str>,
    path: Option<&str>,
    stack_app: Option<&str>,
    image_choice: Option<ImageSource>,
    force: bool,
    install_method: Option<pkg::InstallMethod>,
) -> anyhow::Result<pkg::InstallOutcome> {
    let mut spec = spec.to_string();
    let mut source = source.map(str::to_string);
    let mut license_ack = false;
    let mut image_choice = image_choice;
    let mut force = force;
    loop {
        // The daemon answers this call once the whole install is over —
        // clone, image pull or local image build, container create — with
        // nothing on the wire in between (image-build progress is rendered inside
        // the daemon, where stderr is the journal). A spinner is what keeps
        // the terminal from reading as hung; `journalctl -u asc -f` is where
        // the steps themselves show up.
        match with_spinner(|| {
            daemon.install(
                &spec,
                source.as_deref(),
                name,
                branch,
                tag,
                path,
                stack_app,
                license_ack,
                image_choice,
                force,
                install_method,
            )
        }) {
            Ok(outcome) => return Ok(outcome),
            Err(err) if offer_auth_setup(&err) => continue,
            Err(err) => {
                if let Some(chosen) = pick_version(&err)? {
                    spec = chosen.spec;
                    source = chosen.source;
                    continue;
                }
                if let Some(chosen) = pick_source(&err)? {
                    source = Some(chosen);
                    continue;
                }
                if let Some(chosen) = pick_image(&err)? {
                    image_choice = Some(chosen);
                    continue;
                }
                if accept_license(&err)? {
                    license_ack = true;
                    continue;
                }
                if accept_resources(&err)? {
                    force = true;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn print_install_outcome(outcome: &pkg::InstallOutcome) {
    match outcome {
        pkg::InstallOutcome::App(report) => {
            println!("{}", tf2(Msg::PkgInstalled, &report.id, &report.version));
            println!("{}", tf(Msg::PkgStartHint, &report.id));
        }
        pkg::InstallOutcome::Stack {
            stack,
            installed,
            skipped,
        } => {
            for id in skipped {
                println!("{}", tf(Msg::PkgStackAppSkipped, id));
            }
            for report in installed {
                println!("{}", tf2(Msg::PkgInstalled, &report.id, &report.version));
            }
            println!("{}", tf2(Msg::PkgStackInstalled, stack, installed.len()));
            // Dependency order doubles as the recommended start order.
            for report in installed {
                println!("{}", tf(Msg::PkgStartHint, &report.id));
            }
        }
    }
}

/// `asc install <git-url>`: bypasses the registry entirely and clones the
/// repository straight in — for one-off installs and private forks that
/// were never published to a registry. `--branch`/`--tag` pick the ref to
/// check out (default branch HEAD otherwise); private repositories reuse the
/// same `asc auth` credentials as registry installs (host/prefix matching).
#[allow(clippy::too_many_arguments)]
fn install_from_git_cmd(
    url: &str,
    source: Option<&str>,
    name: Option<String>,
    branch: Option<&str>,
    tag: Option<&str>,
    path: Option<&str>,
    stack_app: Option<&str>,
    image_choice: Option<ImageSource>,
    force: bool,
    install_method: Option<pkg::InstallMethod>,
    config: &Config,
    daemon: Option<client::Daemon>,
) -> anyhow::Result<()> {
    if source.is_some() {
        anyhow::bail!("--source has no effect on a direct repository install");
    }
    // `--app` always names a stack member, which is always its own manifest.
    let install_method = match install_method {
        Some(method) => Some(method),
        None if stack_app.is_none() => {
            match pick_install_method(url, branch, tag, path, config, daemon.as_ref())? {
                MethodPick::Use(method) => method,
                MethodPick::Cancelled => {
                    anyhow::bail!(tf(Msg::PkgInstallDeclined, pkg::repo_name(url)?))
                }
            }
        }
        None => None,
    };
    let name = match name {
        Some(name) => Some(name),
        None => prompt_git_app_name(url, config, daemon.as_ref())?,
    };
    let name = name.as_deref();
    if let Some(daemon) = &daemon {
        let outcome = install_daemon_loop(
            daemon,
            url,
            None,
            name,
            branch,
            tag,
            path,
            stack_app,
            image_choice,
            force,
            install_method,
        )?;
        print_install_outcome(&outcome);
        return Ok(());
    }
    let ctx = UserContext::current();
    let git_ref = match (branch, tag) {
        (Some(b), None) => Some(pkg::GitRef::Branch(b)),
        (None, Some(t)) => Some(pkg::GitRef::Tag(t)),
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!("clap rejects --branch together with --tag"),
    };
    let mut license_ack = false;
    let mut image_choice = image_choice;
    let mut force = force;
    // Same interactive recoveries as a registry install, minus the source
    // pick (there is only ever one source: the URL itself).
    let outcome = loop {
        match pkg::install_from_git(
            config,
            &ctx,
            url,
            git_ref,
            path,
            stack_app,
            name,
            license_ack,
            image_choice,
            force,
            install_method,
            None,
        ) {
            Ok(outcome) => break outcome,
            Err(err) if offer_auth_setup(&err) => continue,
            Err(err) => {
                if let Some(chosen) = pick_image(&err)? {
                    image_choice = Some(chosen);
                    continue;
                }
                if accept_license(&err)? {
                    license_ack = true;
                    continue;
                }
                if accept_resources(&err)? {
                    force = true;
                    continue;
                }
                return Err(err);
            }
        }
    };
    print_install_outcome(&outcome);
    Ok(())
}

/// Interactive custom-name prompt of `asc install`: Enter keeps
/// the default (the name from the package manifest), anything else becomes
/// the app's name — commands then accept it interchangeably with the id.
/// When instances of the package are already installed, the default shows
/// the suffixed instance id the install would allocate. For a
/// whole-stack spec the name is a prefix and the prompt says so.
/// Skipped for non-interactive stdin, where `--name` is the way.
fn prompt_app_name(
    spec: &str,
    config: &Config,
    daemon: Option<&client::Daemon>,
) -> anyhow::Result<Option<String>> {
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(None);
    }
    let base = spec.split_once('@').map(|(n, _)| n).unwrap_or(spec);
    // A whole-stack install names its apps by prefix; the check is
    // best-effort (local index only) — any doubt falls back to the app
    // prompt, the install itself resolves the package authoritatively.
    let is_stack = !base.contains('/')
        && RegistryClient::new(config)
            .and_then(|client| client.resolve_all(base))
            .map(|candidates| {
                !candidates.is_empty() && candidates.iter().all(|c| c.entry.package_type == "stack")
            })
            .unwrap_or(false);
    let default = instance_default(base, config, daemon);
    let msg = if is_stack {
        Msg::PkgPromptStackName
    } else {
        Msg::PkgPromptName
    };
    let answer = read_line(&tf(msg, &default))?;
    Ok(Some(answer).filter(|a| !a.is_empty()))
}

/// Same custom-name prompt as [`prompt_app_name`], for a direct repository
/// install: the default is derived from the repository name instead of a
/// registry manifest (there is none to read yet).
fn prompt_git_app_name(
    url: &str,
    config: &Config,
    daemon: Option<&client::Daemon>,
) -> anyhow::Result<Option<String>> {
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(None);
    }
    let base = pkg::repo_name(url)?;
    let default = instance_default(&base, config, daemon);
    let answer = read_line(&tf(Msg::PkgPromptName, &default))?;
    Ok(Some(answer).filter(|a| !a.is_empty()))
}

/// The outcome of [`pick_install_method`].
enum MethodPick {
    /// Install with this method — `None` is the package's own manifest.
    Use(Option<pkg::InstallMethod>),
    /// The user cancelled the picker.
    Cancelled,
}

/// What to do about the install method of a direct repository install, from
/// the methods this host can install it with.
#[derive(Debug)]
enum MethodPlan {
    /// Install as before: the package's own asc.yaml/stack, or nothing found
    /// (the install then reports the missing manifest itself).
    Keep,
    /// The one installable method, and it is not the package's own manifest.
    Auto(pkg::DetectedMethod),
    /// Several — let the user choose; the package's own manifest comes first.
    Ask(Vec<pkg::DetectedMethod>),
}

/// Decide from `installable` (detection order, host support already
/// applied). ASC's own formats collapse into the one the install would
/// actually read — `asc.yaml` wins over `asc.stack.yaml` when a package
/// directory carries both — so the picker never lists two rows that do the
/// same thing.
fn plan_install_method(installable: Vec<pkg::DetectedMethod>) -> MethodPlan {
    use pkg::InstallMethod::{AscManifest, AscStack};
    let (own, mut others): (Vec<_>, Vec<_>) = installable
        .into_iter()
        .partition(|m| matches!(m.kind, AscManifest | AscStack));
    let own = own
        .iter()
        .find(|m| m.kind == AscManifest)
        .or_else(|| own.first())
        .cloned();
    match (own, others.len()) {
        (_, 0) => MethodPlan::Keep,
        (None, 1) => MethodPlan::Auto(others.remove(0)),
        (Some(own), _) => {
            others.insert(0, own);
            MethodPlan::Ask(others)
        }
        (None, _) => MethodPlan::Ask(others),
    }
}

/// One picker row: the method and where it was found (compose: its
/// services too).
fn method_label(method: &pkg::DetectedMethod) -> String {
    use pkg::InstallMethod;
    let name = match method.kind {
        InstallMethod::AscManifest => return t(Msg::PkgMethodManifest).to_string(),
        InstallMethod::AscStack => {
            return format!("{} — {}", t(Msg::PkgMethodStack), method.files.join(", "));
        }
        InstallMethod::DockerCompose => "docker compose",
        InstallMethod::Dockerfile => "Dockerfile",
        InstallMethod::Swarm => "Swarm",
        InstallMethod::Kubernetes => "Kubernetes",
        InstallMethod::Helm => "Helm",
    };
    let mut label = format!("{name} — {}", method.files.join(", "));
    if method.kind == InstallMethod::DockerCompose && !method.items.is_empty() {
        label.push_str(&format!(" ({})", method.items.join(", ")));
    }
    label
}

/// The `--method` an install picked: `None` for the package's own manifest.
fn method_choice(method: &pkg::DetectedMethod) -> Option<pkg::InstallMethod> {
    match method.kind {
        pkg::InstallMethod::AscManifest | pkg::InstallMethod::AscStack => None,
        other => Some(other),
    }
}

/// `asc install <url>` without `--method`, in a terminal: inspect the
/// repository (sparse — manifests and the files the detector reads) and,
/// when it can be installed more than one way, let the user choose with the
/// arrow keys. A single method other than the package's own manifest is
/// taken with a notice. Scripts (stdin or stdout not a terminal) and a
/// failed inspect keep the old behavior: the install reads asc.yaml and
/// runs its own interactive recoveries (auth, license, resources).
fn pick_install_method(
    url: &str,
    branch: Option<&str>,
    tag: Option<&str>,
    path: Option<&str>,
    config: &Config,
    daemon: Option<&client::Daemon>,
) -> anyhow::Result<MethodPick> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(MethodPick::Use(None));
    }
    let installable = with_spinner(|| match daemon {
        Some(daemon) => daemon.installable_methods(url, branch, tag, path),
        None => {
            let git_ref = match (branch, tag) {
                (Some(b), None) => Some(pkg::GitRef::Branch(b)),
                (None, Some(t)) => Some(pkg::GitRef::Tag(t)),
                _ => None,
            };
            let compose = asc_daemon::daemon::compose::available(&config.docker);
            pkg::inspect_git(
                url,
                git_ref,
                path,
                &UserContext::current(),
                &config.daemon.apps_dir,
            )
            .map(|info| {
                info.methods
                    .into_iter()
                    .filter(|m| m.kind.installable(compose))
                    .collect()
            })
        }
    });
    let installable = match installable {
        Ok(installable) => installable,
        // The install itself reports (and recovers from) the same failure.
        Err(_) => return Ok(MethodPick::Use(None)),
    };
    match plan_install_method(installable) {
        MethodPlan::Keep => Ok(MethodPick::Use(None)),
        MethodPlan::Auto(method) => {
            println!("{}", tf(Msg::PkgMethodAuto, method_label(&method)));
            Ok(MethodPick::Use(method_choice(&method)))
        }
        MethodPlan::Ask(methods) => {
            let labels: Vec<String> = methods.iter().map(method_label).collect();
            let prompt = tf(Msg::PkgPickMethod, pkg::repo_name(url)?);
            Ok(match select::select(&prompt, &labels, 0)? {
                Some(index) => MethodPick::Use(method_choice(&methods[index])),
                None => MethodPick::Cancelled,
            })
        }
    }
}

/// The default instance id shown in the name prompt: the next
/// free `<base>`, `<base>-2`, ... Against the daemon's app list when the
/// install goes through the daemon (that is where the id will be
/// allocated), against the local store otherwise. Best-effort either way —
/// the install itself allocates the id authoritatively.
fn instance_default(base: &str, config: &Config, daemon: Option<&client::Daemon>) -> String {
    // App ids are canonically lowercase, so the prompt must offer the id the
    // install will really allocate — `HOMEBAR` becomes `homebar`. A stack
    // spec ('stack/app') is not an id at all and is shown as typed.
    let folded = (!base.contains('/'))
        .then(|| asc_daemon::daemon::apps::meta::canonical_id(base).ok())
        .flatten();
    let base = folded.as_deref().unwrap_or(base);
    let Some(daemon) = daemon else {
        // Stack specs ('stack/app') are not valid ids; fall back to the spec.
        let store = asc_daemon::daemon::apps::AppStore::new(config.daemon.apps_dir.clone());
        return pkg::instance_id(&store, base).unwrap_or_else(|_| base.to_string());
    };
    let Ok(apps) = daemon.list() else {
        return base.to_string();
    };
    let taken: std::collections::HashSet<&str> = apps
        .iter()
        .flat_map(|a| [a.id.as_str(), a.name.as_str()])
        .collect();
    if !taken.contains(base) {
        return base.to_string();
    }
    for n in 2u32.. {
        let candidate = format!("{base}-{n}");
        if candidate.len() > 64 {
            break;
        }
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    base.to_string()
}

fn auth_cmd(action: AuthAction) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::auth::{GitAuth, Kind, Method, normalize};
    let mut auth = GitAuth::load()?;
    match action {
        AuthAction::Add {
            target,
            kind,
            token,
            ssh_key,
            username,
            app,
        } => {
            let kind = Kind::parse(&kind)?;
            let method = match (token, ssh_key) {
                (Some(token), None) => Method::Token { token },
                (None, Some(Some(key))) => Method::SshKey { key },
                (None, Some(None)) => Method::SshKey {
                    key: pick_ssh_key(&target)?,
                },
                _ => anyhow::bail!(t(Msg::AuthNeedMethod)),
            };
            // A registry accepts only a token, and the Engine wants a user
            // name with it — fail here rather than at the first pull.
            if kind == Kind::Registry {
                if matches!(method, Method::SshKey { .. }) {
                    anyhow::bail!(t(Msg::AuthRegistryNeedsToken));
                }
                if username.is_none() {
                    anyhow::bail!(t(Msg::AuthRegistryNeedsUsername));
                }
            }
            let saved = auth.add(kind, &target, method, username, app, None)?;
            let (pattern, label) = (saved.pattern.clone(), saved.method.label());
            auth.save()?;
            println!("{}", tf2(Msg::AuthSaved, pattern, label));
        }
        AuthAction::List => {
            let all = auth.list();
            if all.is_empty() {
                println!("{}", t(Msg::AuthEmpty));
            } else {
                let name_w = all.iter().map(|(c, _)| c.pattern.len()).max().unwrap_or(4);
                let kind_w = 8;
                for (cred, scope) in all {
                    // The app binding is part of what the entry addresses, so
                    // it belongs next to the pattern; secrets never print.
                    let bound = match &cred.app {
                        Some(app) => format!("  app={app}"),
                        None => String::new(),
                    };
                    let managed = match &cred.managed_by {
                        Some(owner) => format!("  managed_by={owner}"),
                        None => String::new(),
                    };
                    println!(
                        "{:<kind_w$}  {:<name_w$}  {:<6}  {}{}{}",
                        cred.kind.label(),
                        cred.pattern,
                        scope.label(),
                        cred.method.label(),
                        bound,
                        managed,
                    );
                }
            }
        }
        AuthAction::Remove { target, kind } => {
            let kind = kind.as_deref().map(Kind::parse).transpose()?;
            auth.remove(kind, &target, None)?;
            auth.save()?;
            println!("{}", tf(Msg::AuthRemoved, normalize(&target)));
        }
    }
    Ok(())
}

/// `asc backup ...`: create/restore/list/prune archives and manage
/// the storages they go to. Every subcommand resolves the app through
/// `get_authorized`, so a user only ever touches their own apps' backups
/// (root, everyone's) — same rule as every other `asc app` command.
/// `YYYY-MM-DD HH:MM` in the node's local time, `-` for 0/none.
fn local_minute(epoch: i64) -> String {
    if epoch <= 0 {
        return "-".to_string();
    }
    let t: libc::time_t = epoch as libc::time_t;
    // SAFETY: localtime_r writes only into the caller's buffer.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

fn schedule_cmd(action: ScheduleAction, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::scheduler::jobs::{self, Job, JobAction, JobStore, RunStatus};

    let store = JobStore::for_config(config);
    let warn_managed = |job: &Job| {
        if let Some(owner) = &job.managed_by {
            eprintln!("{}", tf(Msg::ScheduleManagedWarning, owner));
        }
    };
    let status_label = |status: RunStatus| match status {
        RunStatus::Running => "running",
        RunStatus::Succeeded => "ok",
        RunStatus::Failed => "failed",
    };
    match action {
        ScheduleAction::List => {
            let list = store.list()?;
            if list.is_empty() {
                println!("{}", t(Msg::ScheduleListEmpty));
                return Ok(());
            }
            let last = store.last_runs()?;
            let now = jobs::unix_now();
            let id_w = list.iter().map(|j| j.id.len()).max().unwrap_or(2).max(2);
            let trig_w = list
                .iter()
                .map(|j| j.trigger.len() + if j.utc { 4 } else { 0 })
                .max()
                .unwrap_or(7)
                .max(7);
            println!(
                "{:<id_w$}  {:<trig_w$}  {:<11}  {:<16}  {:<16}  {:<7}  {:<3}  TARGET / NOTE",
                "ID", "TRIGGER", "ACTION", "NEXT RUN", "LAST RUN", "RESULT", "ON"
            );
            for job in &list {
                let trigger = if job.utc {
                    format!("{} UTC", job.trigger)
                } else {
                    job.trigger.clone()
                };
                let next = jobs::next_run(job, now).unwrap_or(0);
                let (last_at, last_status) = match last.get(&job.id) {
                    Some(run) => (local_minute(run.started_at), status_label(run.status)),
                    None => ("-".to_string(), "-"),
                };
                let target = match &job.action {
                    JobAction::Http { method, url, .. } => format!("{method} {url}"),
                    JobAction::Shell { command, app, .. } => match app {
                        Some(app) => format!("[{app}] {command}"),
                        None => command.clone(),
                    },
                    other => other.app().unwrap_or("-").to_string(),
                };
                let mut note = target;
                if !job.comment.is_empty() {
                    note.push_str(&format!(" — {}", job.comment));
                }
                if let Some(owner) = &job.managed_by {
                    note.push_str(&format!(" ({owner})"));
                }
                println!(
                    "{:<id_w$}  {:<trig_w$}  {:<11}  {:<16}  {:<16}  {:<7}  {:<3}  {}",
                    job.id,
                    trigger,
                    job.action.label(),
                    local_minute(next),
                    last_at,
                    last_status,
                    if job.enabled { "yes" } else { "no" },
                    note
                );
            }
        }
        ScheduleAction::Add(args) => {
            let args = *args;
            let need_app = |kind: &str| {
                args.app
                    .clone()
                    .filter(|a| !a.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(tf(Msg::ScheduleMissingOption, format!("--app ({kind})")))
                    })
            };
            let action = match args.action {
                JobKind::NodeReboot => JobAction::NodeReboot,
                JobKind::AppStart => JobAction::AppStart {
                    app: need_app("app-start")?,
                },
                JobKind::AppStop => JobAction::AppStop {
                    app: need_app("app-stop")?,
                },
                JobKind::AppRestart => JobAction::AppRestart {
                    app: need_app("app-restart")?,
                },
                JobKind::AppUpdate => JobAction::AppUpdate {
                    app: need_app("app-update")?,
                },
                JobKind::Backup => JobAction::Backup {
                    app: need_app("backup")?,
                    storages: args.storages.clone(),
                    keep: args.keep,
                    include: Vec::new(),
                    exclude: Vec::new(),
                },
                JobKind::Shell => JobAction::Shell {
                    command: args.command.clone().ok_or_else(|| {
                        anyhow::anyhow!(tf(Msg::ScheduleMissingOption, "--command (shell)"))
                    })?,
                    app: args.app.clone(),
                    timeout_secs: args.timeout,
                },
                JobKind::Http => {
                    let mut headers = std::collections::BTreeMap::new();
                    for raw in &args.headers {
                        let (key, value) = raw
                            .split_once(':')
                            .ok_or_else(|| anyhow::anyhow!(tf(Msg::ScheduleBadHeader, raw)))?;
                        headers.insert(key.trim().to_string(), value.trim().to_string());
                    }
                    JobAction::Http {
                        method: args.method.to_ascii_uppercase(),
                        url: args.url.clone().ok_or_else(|| {
                            anyhow::anyhow!(tf(Msg::ScheduleMissingOption, "--url (http)"))
                        })?,
                        headers,
                        body: args.body.clone().unwrap_or_default(),
                        timeout_secs: args.timeout,
                    }
                }
            };
            let id = match args.id {
                Some(id) => id,
                None => loop {
                    let candidate = jobs::new_id()[..8].to_string();
                    if store.get(&candidate)?.is_none() {
                        break candidate;
                    }
                },
            };
            if store.get(&id)?.is_some() {
                anyhow::bail!(tf(Msg::ScheduleExists, &id));
            }
            let job = store.upsert(Job {
                id,
                trigger: args.trigger,
                utc: args.utc,
                enabled: true,
                comment: args.comment.unwrap_or_default(),
                managed_by: None,
                action,
                created_at: 0,
                updated_at: 0,
            })?;
            let next = jobs::next_run(&job, jobs::unix_now()).unwrap_or(0);
            println!("{}", tf2(Msg::ScheduleAdded, &job.id, local_minute(next)));
        }
        ScheduleAction::Remove { schedule } => {
            if let Some(job) = store.get(&schedule)? {
                warn_managed(&job);
            }
            if !store.remove(&schedule)? {
                anyhow::bail!(tf(Msg::ScheduleNotFound, &schedule));
            }
            println!("{}", tf(Msg::ScheduleRemoved, &schedule));
        }
        ScheduleAction::Enable { schedule } => {
            let job = store
                .get(&schedule)?
                .ok_or_else(|| anyhow::anyhow!(tf(Msg::ScheduleNotFound, &schedule)))?;
            warn_managed(&job);
            store.set_enabled(&schedule, true)?;
            println!("{}", tf(Msg::ScheduleEnabled, &schedule));
        }
        ScheduleAction::Disable { schedule } => {
            let job = store
                .get(&schedule)?
                .ok_or_else(|| anyhow::anyhow!(tf(Msg::ScheduleNotFound, &schedule)))?;
            warn_managed(&job);
            store.set_enabled(&schedule, false)?;
            println!("{}", tf(Msg::ScheduleDisabled, &schedule));
        }
        ScheduleAction::Run { schedule } => {
            let job = store
                .get(&schedule)?
                .ok_or_else(|| anyhow::anyhow!(tf(Msg::ScheduleNotFound, &schedule)))?;
            let run = store.begin_run(&job.id, jobs::RunTrigger::Manual)?;
            let outcome = jobs::execute(config, &job);
            store.finish_run(&job.id, &run.id, &outcome)?;
            if !outcome.output.is_empty() {
                println!("{}", outcome.output.trim_end());
            }
            if let Some(status) = outcome.http_status {
                println!("HTTP {status}");
            }
            if outcome.ok {
                println!("{}", tf(Msg::ScheduleRunOk, &job.id));
            } else {
                anyhow::bail!(tf2(Msg::ScheduleRunFailed, &job.id, &outcome.error));
            }
        }
        ScheduleAction::Runs { schedule, limit } => {
            if store.get(&schedule)?.is_none() {
                anyhow::bail!(tf(Msg::ScheduleNotFound, &schedule));
            }
            let runs = store.runs(&schedule, limit)?;
            if runs.is_empty() {
                println!("{}", t(Msg::ScheduleRunsEmpty));
                return Ok(());
            }
            println!(
                "{:<16}  {:<8}  {:<8}  {:>6}  DETAILS",
                "STARTED", "TRIGGER", "RESULT", "SECS"
            );
            for run in runs {
                let secs = run
                    .finished_at
                    .map(|f| (f - run.started_at).max(0).to_string())
                    .unwrap_or_else(|| "-".to_string());
                let trigger = match run.trigger {
                    jobs::RunTrigger::Schedule => "schedule",
                    jobs::RunTrigger::Manual => "manual",
                };
                let mut details = run.error.lines().next().unwrap_or("").to_string();
                if let Some(code) = run.http_status {
                    details = format!("HTTP {code} {details}");
                }
                if details.trim().is_empty() {
                    details = run.output.lines().last().unwrap_or("").to_string();
                }
                println!(
                    "{:<16}  {:<8}  {:<8}  {:>6}  {}",
                    local_minute(run.started_at),
                    trigger,
                    status_label(run.status),
                    secs,
                    details.trim()
                );
            }
        }
    }
    Ok(())
}

fn backup_cmd(action: BackupAction, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::backup::{self, storage};
    use asc_daemon::daemon::pkg::settings::SettingValues;

    match action {
        BackupAction::Create { app, storages } => {
            let manager = AppManager::new(config);
            let ctx = UserContext::current();
            let meta = manager.get_authorized(&ctx, &app)?;
            let config_dir =
                asc_daemon::daemon::apps::layout::settings_dir(&manager.store().app_dir(&meta.id)?);
            let policy = SettingValues::load(&config_dir)?
                .backup_policy()?
                .unwrap_or_default();
            // Explicit --storage wins; otherwise the app's own policy;
            // otherwise just the always-available local storage.
            let targets = if !storages.is_empty() {
                storages
            } else if !policy.storages.is_empty() {
                policy.storages.clone()
            } else {
                vec![storage::LOCAL_NAME.to_string()]
            };
            let storage_list = storage::StorageList::load()?;
            for name in &targets {
                let info = backup::create_backup(
                    config,
                    manager.store(),
                    &meta,
                    &storage_list,
                    name,
                    policy.keep,
                )?;
                println!(
                    "{}",
                    tf3(
                        Msg::BackupCreated,
                        &info.name,
                        &info.storage,
                        monitor::human_bytes(info.bytes)
                    )
                );
            }
        }
        BackupAction::Restore {
            app,
            backup: backup_name,
            storage,
        } => {
            let manager = AppManager::new(config);
            let ctx = UserContext::current();
            let status = manager.status(&ctx, &app)?;
            if status.state == RuntimeState::Running {
                anyhow::bail!(tf2(
                    Msg::BackupRestoreStopFirst,
                    &status.meta.id,
                    &status.meta.id
                ));
            }
            let storage_name = storage.unwrap_or_else(|| storage::LOCAL_NAME.to_string());
            let storage_list = storage::StorageList::load()?;
            backup::restore_backup(
                config,
                manager.store(),
                &status.meta,
                &storage_list,
                &storage_name,
                &backup_name,
            )?;
            println!(
                "{}",
                tf2(Msg::BackupRestored, &status.meta.id, &backup_name)
            );
        }
        BackupAction::List { app, storage } => {
            let manager = AppManager::new(config);
            let ctx = UserContext::current();
            let meta = manager.get_authorized(&ctx, &app)?;
            let storage_name = storage.unwrap_or_else(|| storage::LOCAL_NAME.to_string());
            let storage_list = storage::StorageList::load()?;
            let objects = backup::list_backups(config, &storage_list, &storage_name, &meta.id)?;
            if objects.is_empty() {
                println!("{}", t(Msg::BackupListEmpty));
            } else {
                for object in objects {
                    println!("{}\t{}", object.name, monitor::human_bytes(object.size));
                }
            }
        }
        BackupAction::Prune { app, storage, keep } => {
            let manager = AppManager::new(config);
            let ctx = UserContext::current();
            let meta = manager.get_authorized(&ctx, &app)?;
            let storage_name = storage.unwrap_or_else(|| storage::LOCAL_NAME.to_string());
            let storage_list = storage::StorageList::load()?;
            let impl_ = backup::resolve_storage(config, &storage_list, &storage_name)?;
            let removed = backup::prune(impl_.as_ref(), &meta.id, keep)?;
            println!("{}", tf2(Msg::BackupPruned, removed.len(), &storage_name));
        }
        BackupAction::Storage { action } => storage_action_cmd(action)?,
    }
    Ok(())
}

/// `asc backup storage ...`: 'local' is always available and never listed
/// as an entry (its directory is fixed); everything else is configured here.
fn storage_action_cmd(action: StorageAction) -> anyhow::Result<()> {
    use asc_daemon::daemon::backup::storage::{StorageKind, StorageList};

    match action {
        StorageAction::Add(args) => {
            let StorageAddArgs {
                name,
                r#type,
                dir,
                bucket,
                region,
                endpoint,
                access_key,
                secret_key,
                prefix,
                host,
                port,
                user,
                password,
                key,
            } = *args;
            let require = |field: Option<String>, flag: &str, kind: &str| {
                field
                    .ok_or_else(|| anyhow::anyhow!(tf2(Msg::BackupStorageMissingField, flag, kind)))
            };
            let kind = match r#type {
                StorageType::Local => StorageKind::Local {
                    dir: require(dir, "--dir", "local")?.into(),
                },
                StorageType::S3 => StorageKind::S3 {
                    bucket: require(bucket, "--bucket", "s3")?,
                    region: require(region, "--region", "s3")?,
                    endpoint,
                    access_key: require(access_key, "--access-key", "s3")?,
                    secret_key: require(secret_key, "--secret-key", "s3")?,
                    prefix,
                },
                StorageType::Ftp => StorageKind::Ftp {
                    host: require(host, "--host", "ftp")?,
                    port: port.unwrap_or(21),
                    user: require(user, "--user", "ftp")?,
                    password: require(password, "--password", "ftp")?,
                    dir,
                },
                StorageType::Sftp => {
                    if password.is_none() && key.is_none() {
                        anyhow::bail!(tf2(
                            Msg::BackupStorageMissingField,
                            "--password or --key",
                            "sftp"
                        ));
                    }
                    StorageKind::Sftp {
                        host: require(host, "--host", "sftp")?,
                        port: port.unwrap_or(22),
                        user: require(user, "--user", "sftp")?,
                        password,
                        key,
                        dir,
                    }
                }
            };
            let mut storages = StorageList::load()?;
            storages.add(&name, kind)?;
            storages.save()?;
            println!("{}", tf(Msg::BackupStorageAdded, &name));
        }
        StorageAction::List => {
            let storages = StorageList::load()?;
            let names = storages.names();
            let name_w = names.iter().map(|n| n.len()).max().unwrap_or(4).max(4);
            for name in &names {
                let label = storages
                    .get(name)
                    .map(|e| e.kind.label())
                    .unwrap_or("local");
                println!("{name:<name_w$}  {label}");
            }
        }
        StorageAction::Remove { name } => {
            let mut storages = StorageList::load()?;
            storages.remove(&name)?;
            storages.save()?;
            println!("{}", tf(Msg::BackupStorageRemoved, &name));
        }
    }
    Ok(())
}

/// Interactive SSH key selection from `~/.ssh` — the choice is saved by the
/// caller, so next time no prompt is needed.
fn pick_ssh_key(target: &str) -> anyhow::Result<std::path::PathBuf> {
    let keys = ssh_keys();
    if keys.is_empty() {
        anyhow::bail!(t(Msg::AuthNoKeys));
    }
    println!("{}", tf(Msg::AuthPromptKey, target));
    for (i, key) in keys.iter().enumerate() {
        println!("  {}) {}", i + 1, key.display());
    }
    let choice = read_line("> ")?;
    let index: usize = choice
        .parse()
        .ok()
        .filter(|n| (1..=keys.len()).contains(n))
        .ok_or_else(|| anyhow::anyhow!(t(Msg::AuthInvalidChoice)))?;
    Ok(keys[index - 1].clone())
}

/// Private SSH keys of the calling user, `~/.ssh` scanned by
/// [`auth::list_ssh_keys`]; empty when there is no home directory to look in.
///
/// Under `sudo` the keys worth offering are the *invoking* user's, not
/// root's: distributions differ on whether sudo rewrites `$HOME`, so the
/// home comes from the user database for the attributed uid and `$HOME` is
/// only the fallback.
fn ssh_keys() -> Vec<std::path::PathBuf> {
    use asc_daemon::daemon::apps::{UserContext, home_for_uid};
    use asc_daemon::daemon::pkg::auth;
    let ctx = UserContext::current();
    let home = home_for_uid(ctx.uid).or_else(|| std::env::var_os("HOME").map(Into::into));
    let Some(home) = home else {
        return Vec::new();
    };
    auth::list_ssh_keys(&home.join(".ssh"))
}

fn read_line(prompt: &str) -> anyhow::Result<String> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// When `err` says the repository is private and stdin is a terminal, ask
/// for permission to configure authorization on the spot (token for https,
/// SSH key selection for git@/ssh) and save it. `true` = saved, retry.
/// When `err` says several sources provide the package and stdin is a
/// terminal, print the numbered candidate list (source + repository) and let
/// the user pick one. `Ok(None)` = not that error or non-interactive.
fn pick_source(err: &anyhow::Error) -> anyhow::Result<Option<String>> {
    let Some(ambiguous) = err.downcast_ref::<pkg::AmbiguousPackage>() else {
        return Ok(None);
    };
    // Non-interactive callers get the structured error with the hint.
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(None);
    }
    println!("{}", tf(Msg::PkgPickSource, &ambiguous.name));
    for (i, (source, git)) in ambiguous.candidates.iter().enumerate() {
        println!("  {}) {source}  {git}", i + 1);
    }
    let choice = read_line("> ")?;
    let index: usize = choice
        .parse()
        .ok()
        .filter(|n| (1..=ambiguous.candidates.len()).contains(n))
        .ok_or_else(|| anyhow::anyhow!(t(Msg::AuthInvalidChoice)))?;
    Ok(Some(ambiguous.candidates[index - 1].0.clone()))
}

/// When `err` says the manifest offers both a prebuilt image and a local
/// build and stdin is a terminal, print the two options and let the
/// user pick one. `Ok(None)` = not that error or non-interactive (the caller
/// then surfaces the `--image`/`--build` hint from the error message).
fn pick_image(err: &anyhow::Error) -> anyhow::Result<Option<ImageSource>> {
    let Some(choice) = err.downcast_ref::<pkg::ImageChoiceRequired>() else {
        return Ok(None);
    };
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(None);
    }
    println!("{}", tf(Msg::PkgPickImage, &choice.package));
    println!("  1) {}", tf(Msg::PkgImageOptionPrebuilt, &choice.image));
    println!("  2) {}", tf(Msg::PkgImageOptionBuild, &choice.build));
    let input = read_line("> ")?;
    match input.trim() {
        "1" => Ok(Some(ImageSource::Prebuilt)),
        "2" => Ok(Some(ImageSource::Build)),
        _ => Err(anyhow::anyhow!(t(Msg::AuthInvalidChoice))),
    }
}

/// The user's chosen install spec after a version pick.
struct VersionChoice {
    /// Re-invocation spec: `<package>@<ref>`.
    spec: String,
    /// The source that was already selected, to keep across the retry.
    source: Option<String>,
}

/// When `err` says `asc install pkg@` needs a version and stdin is a terminal,
/// print the repository's tags and branches as a numbered list and let the
/// user pick one, returning the `pkg@<ref>` spec to retry with. `Ok(None)` =
/// not that error or non-interactive (the caller then surfaces the list in the
/// error message).
fn pick_version(err: &anyhow::Error) -> anyhow::Result<Option<VersionChoice>> {
    let Some(choice) = err.downcast_ref::<pkg::VersionChoiceRequired>() else {
        return Ok(None);
    };
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(None);
    }
    println!("{}", tf(Msg::PkgPickVersion, &choice.package));
    // Tags first (the common pick), then branches; both share one numbering.
    let mut refs: Vec<&str> = Vec::new();
    if !choice.tags.is_empty() {
        println!("  {}:", t(Msg::PkgTagsHeader));
        for tag in &choice.tags {
            println!("  {}) {tag}", refs.len() + 1);
            refs.push(tag);
        }
    }
    if !choice.branches.is_empty() {
        println!("  {}:", t(Msg::PkgBranchesHeader));
        for branch in &choice.branches {
            println!("  {}) {branch}", refs.len() + 1);
            refs.push(branch);
        }
    }
    let input = read_line("> ")?;
    let index: usize = input
        .parse()
        .ok()
        .filter(|n| (1..=refs.len()).contains(n))
        .ok_or_else(|| anyhow::anyhow!(t(Msg::AuthInvalidChoice)))?;
    Ok(Some(VersionChoice {
        spec: format!("{}@{}", choice.package, refs[index - 1]),
        source: choice.source.clone(),
    }))
}

/// When `err` says the package repository ships a license, print
/// where the package comes from (source + repository), the license text, and
/// ask for consent. Non-interactive stdin accepts automatically with a
/// notice, so scripted installs keep working. `Ok(false)` = not that error,
/// or the user declined.
fn accept_license(err: &anyhow::Error) -> anyhow::Result<bool> {
    let Some(required) = err.downcast_ref::<pkg::LicenseRequired>() else {
        return Ok(false);
    };
    println!(
        "{}",
        tf3(
            Msg::PkgLicenseNotice,
            &required.package,
            &required.source,
            &required.git
        )
    );
    println!();
    println!("{}", required.license.trim_end());
    println!();
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        println!("{}", t(Msg::PkgLicenseAutoAccepted));
        return Ok(true);
    }
    let answer = read_line(t(Msg::PkgLicensePrompt))?;
    Ok(matches!(
        answer.to_lowercase().as_str(),
        "y" | "yes" | "д" | "да"
    ))
}

/// When `err` says the host cannot currently cover the package's declared
/// requirements or runtime quota, print what's missing and, on a
/// terminal, ask to install anyway. Unlike a license, resource risk is never
/// accepted on the caller's behalf: a non-interactive caller gets `Ok(false)`
/// and the loop re-raises the original structured error for a script to act
/// on (e.g. retry with `--force`) — only an explicit terminal answer
/// authorizes a force retry here.
fn accept_resources(err: &anyhow::Error) -> anyhow::Result<bool> {
    let Some(not_met) = err.downcast_ref::<pkg::RequirementsNotMet>() else {
        return Ok(false);
    };
    eprintln!("{not_met}");
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(false);
    }
    let answer = read_line(t(Msg::PkgInstallRiskPrompt))?;
    if matches!(answer.to_lowercase().as_str(), "y" | "yes" | "д" | "да") {
        return Ok(true);
    }
    anyhow::bail!(tf(Msg::PkgInstallDeclined, &not_met.app));
}

fn offer_auth_setup(err: &anyhow::Error) -> bool {
    use asc_daemon::daemon::pkg::auth::{self, AuthRequired, GitAuth, Method};
    use asc_daemon::daemon::pkg::sources::Scope;

    let Some(required) = err.downcast_ref::<AuthRequired>() else {
        return false;
    };
    // Non-interactive callers get the structured error with the hint.
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return false;
    }
    let flow = || -> anyhow::Result<bool> {
        let url = &required.url;
        let host = auth::normalize(url)
            .split('/')
            .next()
            .unwrap_or_default()
            .to_string();
        if host.is_empty() {
            return Ok(false);
        }
        let answer = read_line(&tf2(Msg::AuthPromptConfigure, url, &host))?;
        if !matches!(answer.to_lowercase().as_str(), "y" | "yes" | "д" | "да") {
            return Ok(false);
        }
        // An https URL takes a token by default, but an SSH key works just
        // as well — the clone then goes over the ssh transport — so the
        // choice is offered whenever the user has a key to offer.
        let by_key = auth::is_ssh_url(url)
            || (!ssh_keys().is_empty()
                && matches!(
                    read_line(&tf(Msg::AuthPromptMethod, &host))?
                        .to_lowercase()
                        .as_str(),
                    "k" | "key" | "ssh" | "к" | "ключ"
                ));
        let method = if by_key {
            Method::SshKey {
                key: pick_ssh_key(&host)?,
            }
        } else {
            let store_path = match Scope::current() {
                Scope::System => GitAuth::system_path(),
                Scope::User => GitAuth::user_path()?,
            };
            let token = read_line(&tf2(Msg::AuthPromptToken, &host, store_path.display()))?;
            if token.is_empty() {
                return Ok(false);
            }
            Method::Token { token }
        };
        let mut store = GitAuth::load()?;
        // This recovery only ever runs for a git clone, so the credential is
        // a repo one, applying to every app under that host.
        let saved = store.add(auth::Kind::Repo, &host, method, None, None, None)?;
        let confirmation = tf2(Msg::AuthSaved, saved.pattern.clone(), saved.method.label());
        store.save()?;
        println!("{confirmation}");
        println!("{}", t(Msg::AuthRetrying));
        Ok(true)
    };
    match flow() {
        Ok(configured) => configured,
        Err(flow_err) => {
            eprintln!("asc: {flow_err:#}");
            false
        }
    }
}

/// `asc upgrade <spec>` / `asc app upgrade <spec>`: through the
/// daemon when its socket is there — it owns the app tree, so an
/// app installed into the system tree is upgradable without sudo. Auth setup for a private repository is offered on that path
/// too: the daemon resolves credentials against the calling user's
/// store, so the prompt's answer applies to its retry.
fn upgrade_cmd(args: UpgradeArgs, config: &Config) -> anyhow::Result<()> {
    let (spec, target, mode) = args.plan()?;
    let outcome = if let Some(daemon) = daemon_backend(config)? {
        let (reference, version) = match spec.split_once('@') {
            Some((reference, version)) => (reference, Some(version)),
            None => (spec.as_str(), None),
        };
        loop {
            let run = || match (&target, &mode) {
                (pkg::UpgradeRef::Spec, pkg::UpgradeMode::Full) => {
                    daemon.upgrade(reference, version)
                }
                _ => daemon.upgrade_scoped(reference, version, &target, &mode),
            };
            match with_spinner(run) {
                Ok(outcome) => break outcome,
                Err(err) if offer_auth_setup(&err) => continue,
                Err(err) => return Err(err),
            }
        }
    } else {
        let ctx = UserContext::current();
        let run = || pkg::upgrade_scoped(config, &ctx, &spec, &target, &mode, None);
        match run() {
            Ok(outcome) => outcome,
            // A private repository may need credentials before the same request can succeed.
            Err(err) if offer_auth_setup(&err) => run()?,
            Err(err) => return Err(err),
        }
    };
    print_upgrade_outcome(&outcome, &mode);
    Ok(())
}

fn print_upgrade_outcome(outcome: &pkg::UpgradeOutcome, mode: &pkg::UpgradeMode) {
    match outcome {
        pkg::UpgradeOutcome::Upgraded {
            id,
            from,
            to,
            from_commit,
            to_commit,
        } => {
            let msg = match mode {
                pkg::UpgradeMode::PullOnly => Msg::UpgradePulled,
                pkg::UpgradeMode::Services(names) => {
                    println!("{}", tf2(Msg::UpgradeServices, id, names.join(", ")));
                    Msg::PkgUpgraded
                }
                pkg::UpgradeMode::Full => Msg::PkgUpgraded,
            };
            println!("{}", tf3(msg, id, from.as_deref().unwrap_or("-"), to));
            // The repository commits behind those versions, shortened
            // the way git does. Printed whenever at least one of them could be
            // read — a version says which tag, the commit says which code.
            if from_commit.is_some() || to_commit.is_some() {
                let short = |sha: &Option<String>| {
                    sha.as_deref()
                        .map(pkg::short_commit)
                        .unwrap_or_else(|| "-".into())
                };
                println!(
                    "{}",
                    tf2(Msg::PkgUpgradedCommit, short(from_commit), short(to_commit))
                );
            }
        }
        pkg::UpgradeOutcome::UpToDate { id, version } => {
            println!("{}", tf2(Msg::PkgUpToDate, id, version));
        }
    }
}

/// `asc rebuild <app>` / `asc app rebuild <app>`: through the daemon when its
/// socket is there, like `asc upgrade` — it owns the app tree. The source is
/// fetched unless `--no-pull` (or `--service`, which never pulls) says
/// otherwise.
fn rebuild_cmd(
    app: &str,
    service: Option<&str>,
    no_pull: bool,
    config: &Config,
) -> anyhow::Result<()> {
    let pull_source = !no_pull && service.is_none();
    let outcome = if let Some(daemon) = daemon_backend(config)? {
        loop {
            match with_spinner(|| daemon.rebuild(app, service, pull_source)) {
                Ok(outcome) => break outcome,
                Err(err) if offer_auth_setup(&err) => continue,
                Err(err) => return Err(err),
            }
        }
    } else {
        let ctx = UserContext::current();
        let run = || pkg::rebuild(config, &ctx, app, service, pull_source, None);
        match with_spinner(run) {
            Ok(outcome) => outcome,
            // Private repository: offer to set up auth right here, then retry.
            Err(err) if offer_auth_setup(&err) => with_spinner(run)?,
            Err(err) => return Err(err),
        }
    };
    println!(
        "{}",
        tf2(Msg::AppRebuilt, &outcome.id, outcome.services.join(", "))
    );
    if outcome.source_updated {
        let short = |sha: &Option<String>| {
            sha.as_deref()
                .map(pkg::short_commit)
                .unwrap_or_else(|| "-".into())
        };
        println!(
            "{}",
            tf2(
                Msg::PkgUpgradedCommit,
                short(&outcome.from_commit),
                short(&outcome.to_commit)
            )
        );
    }
    if !outcome.running {
        println!("{}", t(Msg::AppRebuiltStopped));
    }
    Ok(())
}

fn search_cmd(query: &str, config: &Config) -> anyhow::Result<()> {
    let results = RegistryClient::new(config)?.search(query)?;
    if results.is_empty() {
        println!("{}", tf(Msg::SearchNoResults, query));
        return Ok(());
    }
    let name_w = results
        .iter()
        .map(|p| p.entry.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    // No version column: the version is a git tag of the package repository,
    // resolved at install time — printing it here would mean an
    // `ls-remote` per row. `asc install <pkg>@` lists a package's versions.
    for pkg in results {
        println!(
            "{:<name_w$}  {}",
            pkg.entry.name,
            pkg.entry.description.as_deref().unwrap_or(""),
        );
    }
    Ok(())
}

fn source_cmd(action: SourceAction) -> anyhow::Result<()> {
    let mut sources = SourceList::load()?;
    match action {
        SourceAction::Add { url, name } => {
            let added_name = sources.add(&url, name.as_deref())?.name.clone();
            sources.save()?;
            println!("{}", tf(Msg::SourceAdded, added_name));
        }
        SourceAction::Remove { name } => {
            sources.remove(&name)?;
            sources.save()?;
            println!("{}", tf(Msg::SourceRemoved, name));
        }
        SourceAction::List => {
            let all = sources.list();
            if all.is_empty() {
                println!("{}", t(Msg::SourcesEmpty));
            } else {
                let name_w = all.iter().map(|(s, _)| s.name.len()).max().unwrap_or(4);
                for (source, scope) in all {
                    println!(
                        "{:<name_w$}  {:<6}  {}",
                        source.name,
                        scope.label(),
                        source.url
                    );
                }
            }
        }
    }
    Ok(())
}

fn app_cmd(action: AppAction, config: &Config) -> anyhow::Result<()> {
    // Lifecycle commands go through the daemon when it is present;
    // the rest operate on local files/consoles and stay
    // in-process until their daemon RPCs exist.
    let routable = matches!(
        action,
        AppAction::List
            | AppAction::Info { .. }
            | AppAction::Start { .. }
            | AppAction::Stop { .. }
            | AppAction::Kill { .. }
            | AppAction::Restart { .. }
            | AppAction::Logs { .. }
            | AppAction::Remove { .. }
            | AppAction::Attach { .. }
            | AppAction::Settings { .. }
            | AppAction::Services { .. }
    );
    if routable && let Some(daemon) = daemon_backend(config)? {
        return app_cmd_daemon(&daemon, action, config);
    }
    app_cmd_local(action, config)
}

/// `start|stop|restart|kill --service S`: the one-service form of a
/// lifecycle action, as `(app, service, action)`.
fn service_target(action: &AppAction) -> Option<(&str, &str, ComposeServiceAction)> {
    let (id, service, op) = match action {
        AppAction::Start { id, service, .. } => (id, service, ComposeServiceAction::Start),
        AppAction::Stop { id, service } => (id, service, ComposeServiceAction::Stop),
        AppAction::Restart { id, service, .. } => (id, service, ComposeServiceAction::Restart),
        AppAction::Kill { id, service } => (id, service, ComposeServiceAction::Kill),
        _ => return None,
    };
    Some((id.as_str(), service.as_deref()?, op))
}

fn print_service_control(app: &str, service: &str, op: ComposeServiceAction) {
    let msg = match op {
        ComposeServiceAction::Start => Msg::AppServiceStarted,
        ComposeServiceAction::Stop => Msg::AppServiceStopped,
        ComposeServiceAction::Restart => Msg::AppServiceRestarted,
        ComposeServiceAction::Kill => Msg::AppServiceKilled,
    };
    println!("{}", tf2(msg, service, app));
}

/// One row of `asc app services`.
struct ServiceRow {
    name: String,
    state: String,
    health: String,
    image: String,
    replicas: u32,
    /// `8080->80/tcp`, comma-separated; published ports only.
    ports: String,
}

fn service_ports_label(ports: impl Iterator<Item = (u16, Option<u16>, String)>) -> String {
    ports
        .filter_map(|(private, public, protocol)| {
            let public = public?;
            let protocol = if protocol.is_empty() {
                "tcp".to_string()
            } else {
                protocol
            };
            Some(if public == private {
                format!("{public}/{protocol}")
            } else {
                format!("{public}->{private}/{protocol}")
            })
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_services(app: &str, rows: &[ServiceRow]) {
    if rows.is_empty() {
        println!("{}", tf(Msg::AppServicesEmpty, app));
        return;
    }
    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(7).max(7);
    let image_w = rows.iter().map(|r| r.image.len()).max().unwrap_or(5).max(5);
    println!(
        "{:<name_w$}  {:<10}  {:<9}  {:<image_w$}  {:<8}  PORTS",
        "SERVICE", "STATE", "HEALTH", "IMAGE", "REPLICAS"
    );
    for row in rows {
        println!(
            "{:<name_w$}  {}  {:<9}  {:<image_w$}  {:<8}  {}",
            row.name,
            colored_state(&row.state, row.state == "running", 10),
            if row.health.is_empty() {
                "-"
            } else {
                &row.health
            },
            if row.image.is_empty() {
                "-"
            } else {
                &row.image
            },
            row.replicas,
            if row.ports.is_empty() {
                "-"
            } else {
                &row.ports
            },
        );
    }
}

/// App commands over the daemon's unix socket: the daemon reads the
/// caller's uid from SO_PEERCRED and shows/manages only their apps (root —
/// everyone's), so no docker group and no sudo are needed here.
fn app_cmd_daemon(
    daemon: &client::Daemon,
    action: AppAction,
    config: &Config,
) -> anyhow::Result<()> {
    if let Some((id, service, op)) = service_target(&action) {
        with_spinner(|| daemon.control_service(id, service, op.as_wire()))?;
        print_service_control(id, service, op);
        return Ok(());
    }
    match action {
        AppAction::List => {
            let rows: Vec<AppRow> = daemon.list()?.iter().map(remote_row).collect();
            print_app_list(&rows, UserContext::current().is_root, "");
        }
        AppAction::Services { id } => {
            let rows: Vec<ServiceRow> = daemon
                .services(&id)?
                .into_iter()
                .map(|svc| ServiceRow {
                    ports: service_ports_label(
                        svc.ports
                            .into_iter()
                            .map(|p| (p.private_port, p.public_port, p.protocol)),
                    ),
                    name: svc.name,
                    state: svc.state,
                    health: svc.health,
                    image: svc.image,
                    replicas: svc.replicas,
                })
                .collect();
            print_services(&id, &rows);
        }
        AppAction::Info { id } => {
            let app = daemon.info(&id)?;
            println!("{}  {}", app.id, app.name);
            if let Some(title) = &app.title {
                println!("  title:   {title}");
            }
            println!("  kind:    {}", app.kind);
            println!("  state:   {}", remote_state_label(&app.state));
            println!("  version: {}", app.version.as_deref().unwrap_or("-"));
            println!("  source:  {}", app.source.as_deref().unwrap_or("-"));
            if let Some(quota) = &app.quota {
                println!("  quota:   {}", quota_label(quota));
            }
            println!("  {}", tf(Msg::OwnerLabel, &app.owner));
        }
        AppAction::Start {
            id, detach, force, ..
        } => {
            match with_setup_override(force, |force| with_spinner(|| daemon.start(&id, force)))? {
                false => println!("{}", tf(Msg::AppStarted, &id)),
                true => println!("{}", tf(Msg::AppAlreadyRunning, &id)),
            }
            // Auto-attach like the in-process path. The console now runs
            // through the daemon, so this no longer needs the
            // caller to reach docker.sock themselves.
            // SAFETY: isatty() has no preconditions.
            let interactive = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
            if !detach && interactive && daemon.info(&id)?.kind == "docker" {
                eprintln!("{}", tf(Msg::AttachHint, &id));
                daemon.attach(&id)?;
            }
        }
        AppAction::Attach { id } => {
            eprintln!("{}", tf(Msg::AttachHint, &id));
            daemon.attach(&id)?;
        }
        AppAction::Settings { id } => app_settings_cmd_daemon(daemon, &id)?,
        AppAction::Stop { id, .. } => match with_spinner(|| daemon.stop(&id))? {
            false => println!("{}", tf(Msg::AppStopped, &id)),
            true => println!("{}", tf(Msg::AppNotRunning, &id)),
        },
        AppAction::Kill { id, .. } => match with_spinner(|| daemon.kill(&id))? {
            false => println!("{}", tf(Msg::AppKilled, &id)),
            true => println!("{}", tf(Msg::AppNotRunning, &id)),
        },
        AppAction::Restart { id, force, .. } => {
            with_setup_override(force, |force| with_spinner(|| daemon.restart(&id, force)))?;
            println!("{}", tf(Msg::AppRestarted, &id));
        }
        AppAction::Logs {
            id,
            tail,
            timestamps,
            service,
        } => {
            let logs = daemon.logs(&id, tail, timestamps, service.as_deref())?;
            if logs.trim().is_empty() {
                println!("{}", t(Msg::NoLogs));
            } else {
                println!("{logs}");
            }
        }
        AppAction::Remove { id, yes } => {
            if !yes {
                anyhow::bail!(tf(Msg::AppRemoveNeedsYes, &id));
            }
            daemon.remove(&id)?;
            println!("{}", tf(Msg::AppRemoved, &id));
        }
        // Only lifecycle actions are routed here (see app_cmd).
        other => app_cmd_local(other, config)?,
    }
    Ok(())
}

fn app_cmd_local(action: AppAction, config: &Config) -> anyhow::Result<()> {
    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    if let Some((id, service, op)) = service_target(&action) {
        with_spinner(|| manager.control_service(&ctx, id, service, op))?;
        print_service_control(id, service, op);
        return Ok(());
    }
    match action {
        AppAction::List => {
            let rows: Vec<AppRow> = manager.list(&ctx)?.iter().map(local_row).collect();
            print_app_list(&rows, ctx.is_root, "");
        }
        AppAction::Services { id } => {
            let (_, services) = manager.services(&ctx, &id, None)?;
            let rows: Vec<ServiceRow> = services
                .into_iter()
                .map(|svc| ServiceRow {
                    ports: service_ports_label(
                        svc.ports
                            .into_iter()
                            .map(|p| (p.private, p.public, p.protocol)),
                    ),
                    name: svc.name,
                    state: svc.state,
                    health: svc.health,
                    image: svc.image,
                    replicas: svc.replicas,
                })
                .collect();
            print_services(&id, &rows);
        }
        AppAction::Info { id } => {
            let status = manager.status(&ctx, &id)?;
            let m = &status.meta;
            println!("{}  {}", m.id, m.display_name());
            if m.custom_name.is_some() {
                println!("  title:   {}", m.name);
            }
            println!("  kind:    {}", m.runtime.kind());
            println!("  state:   {}", state_label(status.state));
            println!("  version: {}", m.version.as_deref().unwrap_or("-"));
            println!("  source:  {}", m.source.as_deref().unwrap_or("-"));
            if let Some(quota) = &m.quota {
                println!("  quota:   {}", quota_label(quota));
            }
            println!("  {}", tf(Msg::OwnerLabel, &m.owner.name));
        }
        AppAction::Disk { id } => disk_cmd(id.as_deref(), config)?,
        AppAction::Ports { id } => ports_cmd(id.as_deref(), config)?,
        AppAction::Clone { id, name } => clone_cmd(&id, name, config)?,
        AppAction::Install {
            spec,
            source,
            name,
            branch,
            tag,
            path,
            stack_app,
            image,
            build,
            force,
            method,
        } => install_cmd(
            &spec,
            source.as_deref(),
            name,
            branch.as_deref(),
            tag.as_deref(),
            path.as_deref(),
            stack_app.as_deref(),
            image_choice_flag(image, build),
            force,
            method.map(pkg::InstallMethod::from),
            config,
        )?,
        AppAction::Attach { id } => attach_cmd(&id, config)?,
        AppAction::Upgrade(args) => upgrade_cmd(args, config)?,
        AppAction::Rebuild {
            app,
            service,
            no_pull,
        } => rebuild_cmd(&app, service.as_deref(), no_pull, config)?,
        AppAction::Start {
            id, detach, force, ..
        } => {
            confirm_start_resources(&manager, &ctx, &id, config)?;
            match with_setup_override(force, |force| {
                with_spinner(|| manager.start(&ctx, &id, force))
            })? {
                Outcome::Done => println!("{}", tf(Msg::AppStarted, &id)),
                Outcome::AlreadyInState => println!("{}", tf(Msg::AppAlreadyRunning, &id)),
            }
            // Like `docker run` without -d: the console is attached by
            // default. Skipped with -d, for non-Docker apps (nothing to
            // attach to) and for non-interactive stdin (scripts must not
            // block on an interactive console).
            // SAFETY: isatty() has no preconditions.
            let interactive = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
            if !detach
                && interactive
                && matches!(
                    manager.status(&ctx, &id)?.meta.runtime,
                    Runtime::Docker { .. }
                )
            {
                attach_cmd(&id, config)?;
            }
        }
        AppAction::Stop { id, .. } => match with_spinner(|| manager.stop(&ctx, &id))? {
            Outcome::Done => println!("{}", tf(Msg::AppStopped, &id)),
            Outcome::AlreadyInState => println!("{}", tf(Msg::AppNotRunning, &id)),
        },
        AppAction::Kill { id, .. } => match with_spinner(|| manager.kill(&ctx, &id))? {
            Outcome::Done => println!("{}", tf(Msg::AppKilled, &id)),
            Outcome::AlreadyInState => println!("{}", tf(Msg::AppNotRunning, &id)),
        },
        AppAction::Restart { id, force, .. } => {
            with_setup_override(force, |force| {
                with_spinner(|| manager.restart(&ctx, &id, force))
            })?;
            println!("{}", tf(Msg::AppRestarted, &id));
        }
        AppAction::Logs {
            id,
            tail,
            timestamps,
            service,
        } => {
            let logs = match &service {
                Some(service) => manager.service_logs(&ctx, &id, service, tail, timestamps)?,
                None => manager.logs(&ctx, &id, tail, timestamps)?,
            };
            if logs.trim().is_empty() {
                println!("{}", t(Msg::NoLogs));
            } else {
                println!("{logs}");
            }
        }
        AppAction::Settings { id } => app_settings_cmd(&id, config)?,
        AppAction::Remove { id, yes } => {
            if !yes {
                anyhow::bail!(tf(Msg::AppRemoveNeedsYes, &id));
            }
            manager.remove(&ctx, &id)?;
            println!("{}", tf(Msg::AppRemoved, &id));
        }
    }
    Ok(())
}

/// Requirements check before start: compare the manifest
/// `requirements` with what the host has free right now; when short, warn
/// and — interactively — ask to continue at the user's own risk. Read
/// failures (manifest, metrics) never block the start: the check is advice,
/// not enforcement.
fn confirm_start_resources(
    manager: &AppManager,
    ctx: &UserContext,
    reference: &str,
    config: &Config,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::dockerfile;
    use asc_daemon::daemon::pkg::settings::locate_installed;

    // Missing/foreign apps: let `start` report the proper error.
    let Ok(meta) = manager.get_authorized(ctx, reference) else {
        return Ok(());
    };
    let Ok(app_dir) = manager.store().app_dir(&meta.id) else {
        return Ok(());
    };
    let Ok((manifest_dir, _)) = locate_installed(config, &meta, &app_dir) else {
        return Ok(());
    };
    let Ok((manifest, _)) = dockerfile::resolve_installed(&meta, &manifest_dir) else {
        return Ok(());
    };
    let Some(req) = &manifest.requirements else {
        return Ok(());
    };
    let Ok(metrics) = monitor::system::snapshot_blocking() else {
        return Ok(());
    };
    let shortages = resource_shortages(req, &metrics, &app_dir);
    if shortages.is_empty() {
        return Ok(());
    }
    eprintln!(
        "{}",
        tf2(Msg::AppLowResources, &meta.id, shortages.join(", "))
    );
    // Scripts get the warning on stderr and proceed; a human decides.
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(());
    }
    let answer = read_line(t(Msg::AppStartRiskPrompt))?;
    if !matches!(answer.to_lowercase().as_str(), "y" | "yes" | "д" | "да") {
        anyhow::bail!(tf(Msg::AppStartDeclined, &meta.id));
    }
    Ok(())
}

/// Requirements the host cannot cover right now, as language-neutral
/// `need > have` figures ("RAM 4.0 GiB > 1.2 GiB"). Unparsable requirement
/// strings are skipped — a broken manifest must not block the start.
fn resource_shortages(
    req: &asc_daemon::daemon::pkg::manifest::Requirements,
    metrics: &monitor::system::SystemMetrics,
    app_dir: &std::path::Path,
) -> Vec<String> {
    use asc_daemon::daemon::pkg::settings::parse_size;
    let mut short = Vec::new();
    if let Some(need) = req.ram.as_deref().and_then(|s| parse_size(s).ok())
        && need > metrics.memory.available
    {
        short.push(format!(
            "RAM {} > {}",
            monitor::human_bytes(need),
            monitor::human_bytes(metrics.memory.available)
        ));
    }
    if let Some(need) = req.cpu
        && need > metrics.cpu.cores as f64
    {
        short.push(format!("CPU {need} > {}", metrics.cpu.cores));
    }
    if let Some(need) = req.disk.as_deref().and_then(|s| parse_size(s).ok()) {
        // The filesystem the app directory lives on: longest matching mount.
        let disk = metrics
            .disks
            .iter()
            .filter(|d| app_dir.starts_with(&d.mount))
            .max_by_key(|d| d.mount.len());
        if let Some(disk) = disk
            && need > disk.available
        {
            short.push(format!(
                "disk {} > {} ({})",
                monitor::human_bytes(need),
                monitor::human_bytes(disk.available),
                disk.mount
            ));
        }
    }
    short
}

/// "cpu ≤ 2, ram ≤ 512.0 MiB, disk ≤ 10.0 GiB" — set quota limits only.
fn quota_label(quota: &asc_daemon::daemon::apps::meta::Quota) -> String {
    let mut parts = Vec::new();
    if let Some(cores) = quota.cpu_cores {
        parts.push(format!("cpu ≤ {cores}"));
    }
    if let Some(ram) = quota.ram_bytes {
        parts.push(format!("ram ≤ {}", monitor::human_bytes(ram)));
    }
    if let Some(disk) = quota.disk_bytes {
        parts.push(format!("disk ≤ {}", monitor::human_bytes(disk)));
    }
    parts.join(", ")
}

/// `asc disk [<app>]` / `asc app disk [<app>]`: through the daemon
/// when its socket is there — the app tree belongs to the daemon,
/// so a user who cannot read it still gets the report — in-process otherwise.
fn disk_cmd(reference: Option<&str>, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::apps::disk;

    if let Some(daemon) = daemon_backend(config)? {
        return match reference {
            Some(reference) => {
                let (app, usage) = daemon.app_disk(reference)?;
                print_app_disk(&app.id, &app.name, &usage);
                Ok(())
            }
            None => {
                let summary = daemon.disk_summary()?;
                let rows: Vec<DiskRow> = summary.apps.iter().map(remote_disk_row).collect();
                print_disk_summary(&rows, summary.fs_total, UserContext::current().is_root);
                Ok(())
            }
        };
    }

    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    let Some(reference) = reference else {
        return disk_summary_cmd(&manager, &ctx);
    };
    let meta = manager.get_authorized(&ctx, reference)?;
    let usage = disk::usage(config, manager.store(), &meta)?;
    print_app_disk(&meta.id, meta.display_name(), &usage);
    Ok(())
}

/// One app's disk breakdown, identical for both backends: a quota bar when a
/// disk quota is set, then an itemized breakdown. Column labels are technical
/// identifiers and stay English, like the rest of `asc app info`.
fn print_app_disk(id: &str, name: &str, usage: &asc_daemon::daemon::apps::disk::DiskUsage) {
    println!("{id}  {name}");
    match usage.quota_bytes {
        Some(quota) => {
            println!("  {}", usage_string(usage.app_dir_bytes, quota));
            println!("  {}", static_bar(usage.app_dir_bytes, quota, 30));
        }
        None => println!("  {}", monitor::human_bytes(usage.app_dir_bytes)),
    }
    println!();
    println!(
        "  Images:      {}",
        usage
            .image_bytes
            .map(monitor::human_bytes)
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "  Repository:  {}",
        monitor::human_bytes(usage.repository_bytes)
    );
    println!("  Data:        {}", monitor::human_bytes(usage.data_bytes));
    if !usage.volumes.is_empty() {
        println!("  Volumes:");
        for volume in &usage.volumes {
            let size = volume
                .bytes
                .map(monitor::human_bytes)
                .unwrap_or_else(|| "-".to_string());
            let note = if volume.shared {
                " (shared, not counted)"
            } else if !volume.counted {
                " (not counted)"
            } else {
                ""
            };
            println!("    {} -> {}{note}  {size}", volume.entry, volume.path);
        }
    }
}

/// `asc disk` with no id, in-process: the same report the daemon's
/// `disk_summary` produces — every visible app's footprint (root sees all
/// users' apps, like [`print_app_list`]), largest first. Sizes are the cheap
/// directory-walk figure ([`disk::dir_size`], the same one `asc stats` uses)
/// — no image/volume breakdown, no Docker queries.
fn disk_summary_cmd(manager: &AppManager, ctx: &UserContext) -> anyhow::Result<()> {
    use asc_daemon::daemon::apps::disk;
    use asc_daemon::daemon::monitor::system;

    let mut rows: Vec<DiskRow> = manager
        .list(ctx)?
        .into_iter()
        .map(|app| DiskRow {
            bytes: manager
                .store()
                .app_dir(&app.meta.id)
                .map(|dir| disk::dir_size(&dir))
                .unwrap_or(0),
            name: app.meta.display_name().to_string(),
            id: app.meta.id,
            owner: app.meta.owner.name,
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.bytes));
    print_disk_summary(
        &rows,
        system::filesystem_total(manager.store().root()),
        ctx.is_root,
    );
    Ok(())
}

/// One app's line in the disk report, from either backend.
struct DiskRow {
    id: String,
    name: String,
    owner: String,
    bytes: u64,
}

fn remote_disk_row(row: &client::RemoteDiskRow) -> DiskRow {
    DiskRow {
        id: row.id.clone(),
        name: row.name.clone(),
        owner: row.owner.clone(),
        bytes: row.bytes,
    }
}

/// Total space occupied by the apps as a bar against the app store's
/// filesystem capacity, then each app's own usage, largest first.
fn print_disk_summary(rows: &[DiskRow], fs_total: Option<u64>, show_user: bool) {
    let apps_bytes: u64 = rows.iter().map(|row| row.bytes).sum();
    match fs_total {
        Some(fs_total) => {
            println!("Apps: {}", usage_string(apps_bytes, fs_total));
            println!("{}", static_bar(apps_bytes, fs_total, 30));
        }
        None => println!("Apps: {}", monitor::human_bytes(apps_bytes)),
    }
    println!();

    if rows.is_empty() {
        println!("{}", t(Msg::AppListEmpty));
        return;
    }
    let id_w = rows
        .iter()
        .map(|row| row.id.len())
        .max()
        .unwrap_or(2)
        .max(2);
    let name_w = rows
        .iter()
        .map(|row| row.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let user_w = rows
        .iter()
        .map(|row| row.owner.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    if show_user {
        println!(
            "{:<id_w$}  {:<name_w$}  {:<user_w$}  SIZE",
            "ID", "NAME", "USER"
        );
    } else {
        println!("{:<id_w$}  {:<name_w$}  SIZE", "ID", "NAME");
    }
    for row in rows {
        if show_user {
            println!(
                "{:<id_w$}  {:<name_w$}  {:<user_w$}  {}",
                row.id,
                row.name,
                row.owner,
                monitor::human_bytes(row.bytes),
            );
        } else {
            println!(
                "{:<id_w$}  {:<name_w$}  {}",
                row.id,
                row.name,
                monitor::human_bytes(row.bytes),
            );
        }
    }
}

/// `asc docker <action>`. Through the daemon when its
/// socket is there, in-process otherwise — the same two-backend shape
/// [`ports_cmd`] uses.
fn docker_cmd(action: DockerAction, config: &Config) -> anyhow::Result<()> {
    match action {
        DockerAction::Ps { all, size } => docker_ps_cmd(all, size, config),
        DockerAction::Stats { ids } => docker_stats_cmd(&ids, config),
        DockerAction::Images => docker_images_cmd(config),
        DockerAction::Volumes => docker_volumes_cmd(config),
        DockerAction::Networks => docker_networks_cmd(config),
        DockerAction::Df => docker_df_cmd(config),
        DockerAction::Prune {
            target,
            dry_run,
            dangling,
        } => docker_prune_cmd(target, dry_run, dangling, config),
    }
}

/// Refuse a non-root caller on the in-process path. The daemon enforces the
/// same rule in its service layer; this is the local mirror of it, so `asc
/// docker ps` behaves identically with and without a running daemon.
fn require_root_for_docker() -> anyhow::Result<()> {
    if UserContext::current().is_root {
        Ok(())
    } else {
        anyhow::bail!("{}", t(Msg::DockerRootRequired))
    }
}

fn docker_ps_cmd(all: bool, size: bool, config: &Config) -> anyhow::Result<()> {
    let rows: Vec<ContainerRow> = if let Some(daemon) = daemon_backend(config)? {
        daemon
            .list_containers(all, size)?
            .into_iter()
            .map(|c| ContainerRow {
                name: c.names.first().cloned().unwrap_or(c.id.clone()),
                id: c.id,
                image: c.image,
                state: c.state,
                status: c.status,
                owner: c.app_id,
                ports: port_labels(
                    c.ports
                        .iter()
                        .map(|p| container_port_label(p.private, p.public, &p.protocol)),
                ),
                size_rw: c.size_rw,
            })
            .collect()
    } else {
        require_root_for_docker()?;
        let manager = AppManager::new(config);
        let ctx = UserContext::current();
        let owners: std::collections::HashMap<String, String> = manager
            .list(&ctx)?
            .into_iter()
            .filter_map(|app| match &app.meta.runtime {
                asc_daemon::daemon::apps::meta::Runtime::Docker { container, .. } => {
                    Some((container.clone(), app.meta.id.clone()))
                }
                _ => None,
            })
            .collect();
        docker::list_containers(&config.docker, all, size)?
            .into_iter()
            .map(|c| ContainerRow {
                owner: c.names.iter().find_map(|n| owners.get(n).cloned()),
                name: c.names.first().cloned().unwrap_or(c.id.clone()),
                id: c.id,
                image: c.image,
                state: c.state,
                status: c.status,
                ports: port_labels(
                    c.ports
                        .iter()
                        .map(|p| container_port_label(p.private, p.public, &p.protocol)),
                ),
                size_rw: c.size_rw,
            })
            .collect()
    };
    print_container_list(&rows, size);
    Ok(())
}

fn docker_stats_cmd(ids: &[String], config: &Config) -> anyhow::Result<()> {
    if let Some(daemon) = daemon_backend(config)? {
        let rows = daemon.container_stats(ids)?;
        print_container_stats(
            &rows
                .iter()
                .map(|r| {
                    (
                        r.id.clone(),
                        r.cpu_percent,
                        r.memory_bytes,
                        r.memory_limit_bytes,
                    )
                })
                .collect::<Vec<_>>(),
        );
        return Ok(());
    }
    require_root_for_docker()?;
    // In-process: the same two readings around one shared sleep the daemon
    // takes, so `asc docker stats` reads the same with and without a daemon.
    let cfg = &config.docker;
    let targets: Vec<String> = if ids.is_empty() {
        docker::list_containers(cfg, false, false)?
            .into_iter()
            .map(|c| c.id)
            .collect()
    } else {
        ids.to_vec()
    };
    let first: Vec<Option<docker::ContainerUsage>> = targets
        .iter()
        .map(|id| docker::stats_usage(cfg, id).unwrap_or(None))
        .collect();
    let started = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let elapsed_micros = started.elapsed().as_micros() as u64;
    let mut rows = Vec::with_capacity(targets.len());
    for (id, first) in targets.into_iter().zip(first) {
        let (Some(first), Some(second)) = (first, docker::stats_usage(cfg, &id).unwrap_or(None))
        else {
            continue;
        };
        let cpu = if elapsed_micros == 0 {
            0.0
        } else {
            second.cpu_time_micros.saturating_sub(first.cpu_time_micros) as f64
                / elapsed_micros as f64
                * 100.0
        };
        rows.push((id, cpu, second.memory_bytes, second.memory_limit_bytes));
    }
    print_container_stats(&rows);
    Ok(())
}

/// One container line of `asc docker ps`, from either backend.
struct ContainerRow {
    id: String,
    name: String,
    image: String,
    state: String,
    status: String,
    /// Id of the ASC app this container belongs to, when it belongs to one.
    owner: Option<String>,
    ports: Vec<String>,
    size_rw: Option<u64>,
}

/// Port labels for one container, deduplicated.
///
/// The Engine reports a published port once per host bind address, so a
/// plain `-p 8080:80` comes back twice — once for `0.0.0.0`, once for `::`.
/// The API keeps both rows (the bind address is real information); this line
/// does not show the address, so printing `8080->80/tcp` twice would read as
/// a bug.
fn port_labels(labels: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for label in labels {
        if !out.contains(&label) {
            out.push(label);
        }
    }
    out
}

/// `3000/tcp` for an exposed-only port, `8080->3000/tcp` for a published one.
fn container_port_label(private: u16, public: Option<u16>, protocol: &str) -> String {
    let protocol = if protocol.is_empty() { "tcp" } else { protocol };
    match public {
        Some(public) => format!("{public}->{private}/{protocol}"),
        None => format!("{private}/{protocol}"),
    }
}

fn print_container_list(rows: &[ContainerRow], with_size: bool) {
    if rows.is_empty() {
        println!("{}", t(Msg::DockerNoContainers));
        return;
    }
    for row in rows {
        let short = row.id.chars().take(12).collect::<String>();
        let owner = row
            .owner
            .as_deref()
            .map(|id| format!("  [{id}]"))
            .unwrap_or_default();
        println!("{short}  {}  {}{owner}", row.name, row.image);
        println!("  {} — {}", row.state, row.status);
        if !row.ports.is_empty() {
            println!("  {}", row.ports.join(", "));
        }
        if with_size && let Some(bytes) = row.size_rw {
            println!("  {}", monitor::human_bytes(bytes));
        }
    }
}

fn print_container_stats(rows: &[(String, f64, u64, Option<u64>)]) {
    if rows.is_empty() {
        println!("{}", t(Msg::DockerNoContainers));
        return;
    }
    for (id, cpu, memory, limit) in rows {
        let short = id.chars().take(12).collect::<String>();
        let memory = match limit {
            Some(limit) if *limit > 0 => format!(
                "{} / {}",
                monitor::human_bytes(*memory),
                monitor::human_bytes(*limit)
            ),
            _ => monitor::human_bytes(*memory),
        };
        println!("{short}  {cpu:.1}%  {memory}");
    }
}

/// Images/volumes an installed app (running or not) still needs:
/// image reference -> reason, volume name -> reason. The daemon computes the
/// same protection through `daemon::api::DockerProtection`; this is the
/// in-process fallback used when `asc docker` talks to no running daemon, so
/// both paths refuse to remove the same things.
fn docker_protection(
    config: &Config,
) -> anyhow::Result<(
    std::collections::HashMap<String, String>,
    std::collections::HashMap<String, String>,
)> {
    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    let mut images = std::collections::HashMap::new();
    let mut volumes = std::collections::HashMap::new();
    for meta in manager.visible(&ctx)? {
        let app_dir = manager.store().app_dir(&meta.id)?;
        let footprint = pkg::docker_footprint(config, &meta, &app_dir);
        let label = meta.display_name().to_string();
        if let Some(image) = footprint.image {
            images
                .entry(image)
                .or_insert_with(|| tf(Msg::DockerPruneProtectedByApp, &label));
        }
        for volume in footprint.named_volumes {
            volumes
                .entry(volume)
                .or_insert_with(|| tf(Msg::DockerPruneProtectedByApp, &label));
        }
    }
    Ok((images, volumes))
}

/// One row of `asc docker images`, from either backend.
struct DockerImageRow {
    id: String,
    tags: Vec<String>,
    size_bytes: u64,
    dangling: bool,
    protected_reason: Option<String>,
}

/// `asc docker images`: every image on the host, ASC-managed or
/// not, through the daemon when its socket is there, in-process otherwise.
fn docker_images_cmd(config: &Config) -> anyhow::Result<()> {
    let rows: Vec<DockerImageRow> = if let Some(daemon) = daemon_backend(config)? {
        daemon
            .list_images()?
            .into_iter()
            .map(|i| DockerImageRow {
                id: i.id,
                tags: i.tags,
                size_bytes: i.size_bytes,
                dangling: i.dangling,
                protected_reason: i.protected_reason,
            })
            .collect()
    } else {
        require_root_for_docker()?;
        let (protection, _) = docker_protection(config)?;
        docker::list_images(&config.docker)?
            .into_iter()
            .map(|i| {
                let reason = i
                    .tags
                    .iter()
                    .find_map(|tag| protection.get(tag))
                    .or_else(|| protection.get(&i.id))
                    .cloned();
                DockerImageRow {
                    id: i.id,
                    tags: i.tags,
                    size_bytes: i.size,
                    dangling: i.dangling,
                    protected_reason: reason,
                }
            })
            .collect()
    };
    if rows.is_empty() {
        println!("{}", t(Msg::DockerNoImages));
        return Ok(());
    }
    for row in &rows {
        let short = row
            .id
            .trim_start_matches("sha256:")
            .chars()
            .take(12)
            .collect::<String>();
        let name = if row.tags.is_empty() {
            "<none>".to_string()
        } else {
            row.tags.join(", ")
        };
        let flag = if row.dangling { "  (dangling)" } else { "" };
        println!(
            "{short}  {name}  {}{flag}",
            monitor::human_bytes(row.size_bytes)
        );
        if let Some(reason) = &row.protected_reason {
            println!("  {reason}");
        }
    }
    Ok(())
}

/// One row of `asc docker volumes`, from either backend.
struct DockerVolumeRow {
    name: String,
    driver: String,
    ref_count: Option<i32>,
    size_bytes: Option<u64>,
    protected_reason: Option<String>,
}

/// `asc docker volumes`: every named volume on the host, through
/// the daemon when its socket is there, in-process otherwise.
fn docker_volumes_cmd(config: &Config) -> anyhow::Result<()> {
    let rows: Vec<DockerVolumeRow> = if let Some(daemon) = daemon_backend(config)? {
        daemon
            .list_volumes()?
            .into_iter()
            .map(|v| DockerVolumeRow {
                name: v.name,
                driver: v.driver,
                ref_count: v.ref_count,
                size_bytes: v.size_bytes,
                protected_reason: v.protected_reason,
            })
            .collect()
    } else {
        require_root_for_docker()?;
        let (_, protection) = docker_protection(config)?;
        docker::list_volumes(&config.docker)?
            .into_iter()
            .map(|v| {
                let reason = protection.get(&v.name).cloned();
                DockerVolumeRow {
                    name: v.name,
                    driver: v.driver,
                    ref_count: v.ref_count.and_then(|c| i32::try_from(c).ok()),
                    size_bytes: v.size_bytes,
                    protected_reason: reason,
                }
            })
            .collect()
    };
    if rows.is_empty() {
        println!("{}", t(Msg::DockerNoVolumes));
        return Ok(());
    }
    for row in &rows {
        let size = row
            .size_bytes
            .map(monitor::human_bytes)
            .unwrap_or_else(|| "-".to_string());
        let refs = row
            .ref_count
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!("{}  {}  {size}  refs={refs}", row.name, row.driver);
        if let Some(reason) = &row.protected_reason {
            println!("  {reason}");
        }
    }
    Ok(())
}

/// `asc docker networks`: every network on the host, inventory
/// only — through the daemon when its socket is there, in-process otherwise.
fn docker_networks_cmd(config: &Config) -> anyhow::Result<()> {
    struct Row {
        name: String,
        driver: String,
        scope: String,
        internal: bool,
    }
    let rows: Vec<Row> = if let Some(daemon) = daemon_backend(config)? {
        daemon
            .list_networks()?
            .into_iter()
            .map(|n| Row {
                name: n.name,
                driver: n.driver,
                scope: n.scope,
                internal: n.internal,
            })
            .collect()
    } else {
        require_root_for_docker()?;
        docker::list_networks(&config.docker)?
            .into_iter()
            .map(|n| Row {
                name: n.name,
                driver: n.driver,
                scope: n.scope,
                internal: n.internal,
            })
            .collect()
    };
    if rows.is_empty() {
        println!("{}", t(Msg::DockerNoNetworks));
        return Ok(());
    }
    for row in &rows {
        let internal = if row.internal { "  (internal)" } else { "" };
        println!("{}  {}  {}{internal}", row.name, row.driver, row.scope);
    }
    Ok(())
}

/// `asc docker df`: disk usage summary, like `docker system df`.
fn docker_df_cmd(config: &Config) -> anyhow::Result<()> {
    struct Group {
        active: i64,
        total: i64,
        size: u64,
        reclaimable: u64,
    }
    let (images, containers, volumes, build_cache) = if let Some(daemon) = daemon_backend(config)? {
        let usage = daemon.docker_disk_usage()?;
        let g = |u: client::RemoteDiskUsageGroup| Group {
            active: u.active_count,
            total: u.total_count,
            size: u.size_bytes,
            reclaimable: u.reclaimable_bytes,
        };
        (
            g(usage.images),
            g(usage.containers),
            g(usage.volumes),
            g(usage.build_cache),
        )
    } else {
        require_root_for_docker()?;
        let usage = docker::disk_usage(&config.docker)?;
        let g = |u: docker::DiskUsageGroup| Group {
            active: u.active_count,
            total: u.total_count,
            size: u.size_bytes,
            reclaimable: u.reclaimable_bytes,
        };
        (
            g(usage.images),
            g(usage.containers),
            g(usage.volumes),
            g(usage.build_cache),
        )
    };
    println!(
        "{:<14}  {:>8}  {:>8}  {:>10}  {:>12}",
        "TYPE", "ACTIVE", "TOTAL", "SIZE", "RECLAIMABLE"
    );
    for (label, group) in [
        ("Images", &images),
        ("Containers", &containers),
        ("Local Volumes", &volumes),
        ("Build Cache", &build_cache),
    ] {
        println!(
            "{:<14}  {:>8}  {:>8}  {:>10}  {:>12}",
            label,
            group.active,
            group.total,
            monitor::human_bytes(group.size),
            monitor::human_bytes(group.reclaimable),
        );
    }
    Ok(())
}

/// `asc docker prune <target>`: remove unused images/volumes/build
/// cache one item at a time — never anything an installed app still needs.
fn docker_prune_cmd(
    target: PruneTargetArg,
    dry_run: bool,
    dangling: bool,
    config: &Config,
) -> anyhow::Result<()> {
    let result = if let Some(daemon) = daemon_backend(config)? {
        let r = daemon.prune_docker(target.as_wire(), dry_run, dangling)?;
        PruneCmdResult {
            removed: r.removed,
            reclaimed_bytes: r.reclaimed_bytes,
            skipped: r.skipped.into_iter().map(|s| (s.name, s.reason)).collect(),
        }
    } else {
        require_root_for_docker()?;
        in_process_prune(target, dry_run, dangling, config)?
    };
    if dry_run {
        println!("Plan (dry run, nothing removed):");
    }
    if result.removed.is_empty() && result.skipped.is_empty() {
        println!("{}", t(Msg::DockerPruneNothingToDo));
        return Ok(());
    }
    for name in &result.removed {
        println!(
            "{} {name}",
            if dry_run { "would remove" } else { "removed" }
        );
    }
    println!(
        "reclaimed: {}",
        monitor::human_bytes(result.reclaimed_bytes)
    );
    for (name, reason) in &result.skipped {
        println!("skipped {name}: {reason}");
    }
    Ok(())
}

/// In-process fallback of [`docker_prune_cmd`], the same per-item logic the
/// daemon's `ApiState::prune_docker` runs, duplicated here because there is
/// no daemon socket to call through (the two-backend shape).
fn in_process_prune(
    target: PruneTargetArg,
    dry_run: bool,
    dangling_only: bool,
    config: &Config,
) -> anyhow::Result<PruneCmdResult> {
    let cfg = &config.docker;
    match target {
        PruneTargetArg::Images => {
            let (protection, _) = docker_protection(config)?;
            let mut removed = Vec::new();
            let mut skipped = Vec::new();
            let mut reclaimed_bytes = 0u64;
            for image in docker::list_images(cfg)? {
                if dangling_only && !image.dangling {
                    continue;
                }
                let label = image.tags.first().cloned().unwrap_or_else(|| {
                    image
                        .id
                        .trim_start_matches("sha256:")
                        .chars()
                        .take(12)
                        .collect()
                });
                let reason = image
                    .tags
                    .iter()
                    .find_map(|tag| protection.get(tag))
                    .or_else(|| protection.get(&image.id));
                if let Some(reason) = reason {
                    skipped.push((label, reason.clone()));
                    continue;
                }
                if dry_run {
                    removed.push(label);
                    reclaimed_bytes += image.size;
                    continue;
                }
                match docker::remove_image(cfg, &image.id) {
                    Ok(()) => {
                        removed.push(label);
                        reclaimed_bytes += image.size;
                    }
                    Err(err) => skipped.push((label, format!("{err:#}"))),
                }
            }
            Ok(PruneCmdResult {
                removed,
                reclaimed_bytes,
                skipped,
            })
        }
        PruneTargetArg::Volumes => {
            let (_, protection) = docker_protection(config)?;
            let mut removed = Vec::new();
            let mut skipped = Vec::new();
            let mut reclaimed_bytes = 0u64;
            for volume in docker::list_volumes(cfg)? {
                if let Some(reason) = protection.get(&volume.name) {
                    skipped.push((volume.name, reason.clone()));
                    continue;
                }
                let size = volume.size_bytes.unwrap_or(0);
                if dry_run {
                    removed.push(volume.name);
                    reclaimed_bytes += size;
                    continue;
                }
                match docker::remove_volume(cfg, &volume.name) {
                    Ok(()) => {
                        removed.push(volume.name);
                        reclaimed_bytes += size;
                    }
                    Err(err) => skipped.push((volume.name, format!("{err:#}"))),
                }
            }
            Ok(PruneCmdResult {
                removed,
                reclaimed_bytes,
                skipped,
            })
        }
        PruneTargetArg::BuildCache => {
            if !dry_run {
                let (removed, reclaimed_bytes) = docker::prune_build_cache(cfg)?;
                return Ok(PruneCmdResult {
                    removed,
                    reclaimed_bytes,
                    skipped: Vec::new(),
                });
            }
            let mut removed = Vec::new();
            let mut skipped = Vec::new();
            let mut reclaimed_bytes = 0u64;
            for entry in docker::build_cache_entries(cfg)? {
                if entry.in_use {
                    skipped.push((entry.id, t(Msg::DockerBuildCacheInUse).to_string()));
                    continue;
                }
                reclaimed_bytes += entry.size_bytes;
                removed.push(entry.id);
            }
            Ok(PruneCmdResult {
                removed,
                reclaimed_bytes,
                skipped,
            })
        }
    }
}

struct PruneCmdResult {
    removed: Vec<String>,
    reclaimed_bytes: u64,
    skipped: Vec<(String, String)>,
}

/// `asc ports [<app>]` / `asc app ports [<app>]`: with an id, the
/// app's published ports one per line; without one, a table of every visible
/// app and its ports (root sees all users' apps, like [`print_app_list`]).
/// Through the daemon when its socket is there, in-process
/// otherwise.
fn ports_cmd(reference: Option<&str>, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::apps::ports;

    if let Some(daemon) = daemon_backend(config)? {
        return match reference {
            Some(reference) => {
                let (app, ports) = daemon.app_ports(reference)?;
                print_app_ports(&app.id, &app.name, &ports);
                Ok(())
            }
            None => {
                let rows: Vec<PortsRow> = daemon
                    .ports_summary()?
                    .iter()
                    .map(remote_ports_row)
                    .collect();
                print_ports_summary(&rows, UserContext::current().is_root);
                Ok(())
            }
        };
    }

    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    let Some(reference) = reference else {
        return ports_summary_cmd(&manager, &ctx, config);
    };
    let meta = manager.get_authorized(&ctx, reference)?;
    let list = ports::published(config, manager.store(), &meta)?;
    print_app_ports(&meta.id, meta.display_name(), &list);
    Ok(())
}

/// `asc ports --listening`: real host listening ports, merged
/// with Docker and app attribution — through the daemon when its socket is
/// there, in-process otherwise, the same two-backend shape [`ports_cmd`]
/// uses.
fn listening_ports_cmd(config: &Config) -> anyhow::Result<()> {
    if let Some(daemon) = daemon_backend(config)? {
        let rows: Vec<ListeningPortRow> = daemon
            .listening_ports()?
            .iter()
            .map(remote_listening_port_row)
            .collect();
        print_listening_ports(&rows);
        return Ok(());
    }

    let manager = AppManager::new(config);
    let ctx = UserContext::current();

    let sockets = asc_daemon::daemon::monitor::sockets::listening();
    let containers = docker::list_containers(&config.docker, false, false).unwrap_or_default();

    // Container name -> owning app id, the same cross-reference
    // `docker_ps_cmd` builds: `docker::ContainerInfo` itself carries no app
    // identity, only names, so ownership is resolved from the app store.
    let apps_for_owners = manager.visible(&ctx)?;
    let owners: std::collections::HashMap<String, String> = apps_for_owners
        .iter()
        .filter_map(|meta| match &meta.runtime {
            asc_daemon::daemon::apps::meta::Runtime::Docker { container, .. } => {
                Some((container.clone(), meta.id.clone()))
            }
            _ => None,
        })
        .collect();

    // (port, transport) -> (container name, owning app id), first match wins.
    let mut container_ports: std::collections::HashMap<
        (u16, &'static str),
        (String, Option<String>),
    > = std::collections::HashMap::new();
    for container in &containers {
        let name = container
            .names
            .first()
            .cloned()
            .unwrap_or_else(|| container.id.clone());
        let owner_app_id = container.names.iter().find_map(|n| owners.get(n).cloned());
        for port in &container.ports {
            let Some(public) = port.public else { continue };
            let transport = if port.protocol == "udp" { "udp" } else { "tcp" };
            container_ports
                .entry((public, transport))
                .or_insert_with(|| (name.clone(), owner_app_id.clone()));
        }
    }

    let daemon_ports: Vec<u16> = [listen_port(&config.api.listen)]
        .into_iter()
        .flatten()
        .collect();

    let mut live: std::collections::HashSet<(u16, &'static str)> = std::collections::HashSet::new();
    let mut rows: Vec<ListeningPortRow> = sockets
        .into_iter()
        .map(|socket| {
            live.insert((socket.port, socket.protocol));
            let attributed = container_ports.get(&(socket.port, socket.protocol));
            ListeningPortRow {
                is_daemon: socket.protocol == "tcp" && daemon_ports.contains(&socket.port),
                port: socket.port,
                protocol: socket.protocol.to_string(),
                address: socket.address,
                pid: socket.pid,
                process: socket.process,
                container_name: attributed.map(|(name, _)| name.clone()),
                app_id: attributed.and_then(|(_, app_id)| app_id.clone()),
                declared_only: false,
            }
        })
        .collect();

    for meta in &apps_for_owners {
        if !matches!(
            meta.runtime,
            asc_daemon::daemon::apps::meta::Runtime::Docker { .. }
        ) {
            continue;
        }
        let Ok(declared) =
            asc_daemon::daemon::apps::ports::published(config, manager.store(), meta)
        else {
            continue;
        };
        for declared_port in declared {
            for transport in declared_port.protocol.transports() {
                if live.contains(&(declared_port.host, *transport)) {
                    continue;
                }
                rows.push(ListeningPortRow {
                    port: declared_port.host,
                    protocol: transport.to_string(),
                    address: String::new(),
                    pid: None,
                    process: None,
                    container_name: None,
                    app_id: Some(meta.id.clone()),
                    declared_only: true,
                    is_daemon: false,
                });
            }
        }
    }

    print_listening_ports(&rows);
    Ok(())
}

/// Port number out of a `"host:port"` or `"[host]:port"` listen address —
/// mirrors `asc_daemon::daemon::api::listen_port` (not exported; the CLI's
/// in-process path has no `ApiState` to call it through).
fn listen_port(address: &str) -> Option<u16> {
    address.rsplit_once(':')?.1.parse().ok()
}

/// One row of `asc ports --listening`, from either backend.
struct ListeningPortRow {
    port: u16,
    protocol: String,
    address: String,
    pid: Option<u32>,
    process: Option<String>,
    container_name: Option<String>,
    app_id: Option<String>,
    declared_only: bool,
    is_daemon: bool,
}

fn remote_listening_port_row(row: &client::RemoteListeningPort) -> ListeningPortRow {
    ListeningPortRow {
        port: row.port,
        protocol: row.protocol.clone(),
        address: row.address.clone(),
        pid: row.pid,
        process: row.process.clone(),
        container_name: row.container_name.clone(),
        app_id: row.app_id.clone(),
        declared_only: row.declared_only,
        is_daemon: row.is_daemon,
    }
}

fn print_listening_ports(rows: &[ListeningPortRow]) {
    if rows.is_empty() {
        println!("{}", t(Msg::PortsListeningEmpty));
        return;
    }
    for row in rows {
        let owner = if row.is_daemon {
            "  [asc-daemon]".to_string()
        } else if let Some(app_id) = &row.app_id {
            format!("  [{app_id}]")
        } else if let Some(name) = &row.container_name {
            format!("  ({name})")
        } else if let Some(process) = &row.process {
            format!("  {process}")
        } else {
            String::new()
        };
        let pid = row.pid.map(|pid| format!(" pid={pid}")).unwrap_or_default();
        let reserved = if row.declared_only { " (reserved)" } else { "" };
        let address = if row.address.is_empty() {
            String::new()
        } else {
            format!("{}:", row.address)
        };
        println!(
            "{address}{}/{}{pid}{owner}{reserved}",
            row.port, row.protocol
        );
    }
}

/// One app's published ports, one per line.
fn print_app_ports(id: &str, name: &str, ports: &[docker::PublishedPort]) {
    println!("{id}  {name}");
    if ports.is_empty() {
        println!("  {}", t(Msg::PortsNone));
    } else {
        for port in ports {
            println!("  {}", port_label(*port));
        }
    }
}

/// `asc ports` with no id, in-process: every visible app and the ports it
/// publishes (root sees all users' apps, like [`print_app_list`]). Ports come
/// from the app's settings ([`ports::published`]); an app whose manifest
/// cannot be read shows no ports rather than failing the report.
fn ports_summary_cmd(
    manager: &AppManager,
    ctx: &UserContext,
    config: &Config,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::apps::ports;

    let rows: Vec<PortsRow> = manager
        .list(ctx)?
        .into_iter()
        .map(|app| PortsRow {
            ports: ports::published(config, manager.store(), &app.meta).unwrap_or_default(),
            name: app.meta.display_name().to_string(),
            id: app.meta.id,
            owner: app.meta.owner.name,
        })
        .collect();
    print_ports_summary(&rows, ctx.is_root);
    Ok(())
}

/// One app's line in the ports report, from either backend.
struct PortsRow {
    id: String,
    name: String,
    owner: String,
    ports: Vec<docker::PublishedPort>,
}

fn remote_ports_row(row: &client::RemotePortsRow) -> PortsRow {
    PortsRow {
        id: row.id.clone(),
        name: row.name.clone(),
        owner: row.owner.clone(),
        ports: row.ports.clone(),
    }
}

fn print_ports_summary(rows: &[PortsRow], show_user: bool) {
    if rows.is_empty() {
        println!("{}", t(Msg::AppListEmpty));
        return;
    }
    let labels: Vec<String> = rows
        .iter()
        .map(|row| match row.ports.is_empty() {
            true => "-".to_string(),
            false => row
                .ports
                .iter()
                .map(|port| port_label(*port))
                .collect::<Vec<_>>()
                .join(", "),
        })
        .collect();
    let id_w = rows
        .iter()
        .map(|row| row.id.len())
        .max()
        .unwrap_or(2)
        .max(2);
    let name_w = rows
        .iter()
        .map(|row| row.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let user_w = rows
        .iter()
        .map(|row| row.owner.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    if show_user {
        println!(
            "{:<id_w$}  {:<name_w$}  {:<user_w$}  PORTS",
            "ID", "NAME", "USER"
        );
    } else {
        println!("{:<id_w$}  {:<name_w$}  PORTS", "ID", "NAME");
    }
    for (row, label) in rows.iter().zip(&labels) {
        if show_user {
            println!(
                "{:<id_w$}  {:<name_w$}  {:<user_w$}  {}",
                row.id, row.name, row.owner, label,
            );
        } else {
            println!("{:<id_w$}  {:<name_w$}  {}", row.id, row.name, label);
        }
    }
}

/// One published port with its transport, `docker ps`-style: `27015/tcp`,
/// `27015/udp`, or `27015/tcp+udp` when both transports share the port. A
/// port the package remaps (`container:`) reads as `8080->3000/tcp`: the
/// host side first, because that is the one the user connects to and the one
/// they chose.
fn port_label(port: docker::PublishedPort) -> String {
    let transports = port.protocol.transports().join("+");
    if port.is_remapped() {
        format!("{}->{}/{transports}", port.host, port.container)
    } else {
        format!("{}/{transports}", port.host)
    }
}

/// Static `[████░░░░]`-style bar (not `indicatif` — that's for streaming
/// operations; this renders once for a plain snapshot).
fn static_bar(used: u64, total: u64, width: usize) -> String {
    let filled = if total == 0 {
        0
    } else {
        ((used as u128 * width as u128) / total as u128).min(width as u128) as usize
    };
    format!("[{}{}]", "█".repeat(filled), "░".repeat(width - filled))
}

/// `asc app clone <id>`: a full copy of an app instance (data,
/// env, settings) under a new id — the CLI's part is the same custom-name
/// prompt as `asc install` plus a live byte-progress bar over the copy
/// (`docker pull`/`git clone` style, on by default on a terminal).
fn clone_cmd(reference: &str, name: Option<String>, config: &Config) -> anyhow::Result<()> {
    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    let source = manager.get_authorized(&ctx, reference)?;
    let name = match name {
        Some(name) => Some(name),
        None => prompt_app_name(&source.id, config, None)?,
    };

    // The source directory's total size is only known once `pkg::clone_app`
    // measures it internally, so the bar starts empty and grows its length
    // on the first progress callback instead of being sized upfront.
    let bar = progress::interactive().then(|| progress::CopyBar::new(0));
    let mut bar_total = 0u64;
    let report = pkg::clone_app(
        config,
        &ctx,
        manager.store(),
        &source,
        name.as_deref(),
        |copied, total| {
            if let Some(bar) = &bar {
                if total != bar_total {
                    bar.set_length(total);
                    bar_total = total;
                }
                bar.set_position(copied);
            }
        },
    );
    if let Some(bar) = bar {
        bar.finish();
    }
    let meta = report?;
    println!("{}", tf2(Msg::AppCloned, &source.id, &meta.id));
    println!("{}", tf(Msg::PkgStartHint, &meta.id));
    Ok(())
}

/// `asc app settings <id>` — interactive settings editor.
/// The user first picks a **category** — environments, ports, volumes,
/// quota, start_command — then edits its settings. Package-defined settings
/// are validated against asc.settings.yaml; quota and start_command take
/// app-level overrides on top of the package values. Everything lands in
/// `.asc/settings.json`; the runtime picks it up on the next restart.
fn app_settings_cmd(reference: &str, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::dockerfile;
    use asc_daemon::daemon::pkg::settings::{SettingValues, locate_installed};

    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    // The canonical id: `reference` may have been the app's custom name.
    let meta = manager.get_authorized(&ctx, reference)?;
    let id = meta.id.clone();
    let app_dir = manager.store().app_dir(&id)?;

    // A compose app declares no settings at all — an empty schema,
    // not an error, same as a manifest with no `settings:`.
    let file = if matches!(
        meta.runtime,
        asc_daemon::daemon::apps::meta::Runtime::Compose { .. }
    ) {
        None
    } else {
        let (manifest_dir, _) = locate_installed(config, &meta, &app_dir)?;
        dockerfile::resolve_installed(&meta, &manifest_dir)?.1
    };

    let config_dir = asc_daemon::daemon::apps::layout::settings_dir(&app_dir);
    let mut values = SettingValues::load(&config_dir)?;
    if let Some(file) = &file {
        values.merge_defaults(&file.settings);
    }
    settings_editor(&id, file, values, &SettingsSink::Local(config_dir))
}

/// `asc app settings <id>` against the daemon: the schema and the
/// values come from — and go back to — the daemon, so the editor works for a
/// user whose app lives in the root-owned system tree they cannot read. The
/// editing itself is the same code as in-process.
fn app_settings_cmd_daemon(daemon: &client::Daemon, reference: &str) -> anyhow::Result<()> {
    // The canonical id: `reference` may have been the app's custom name.
    let id = daemon.info(reference)?.id;
    let (file, values) = daemon.settings(&id)?;
    settings_editor(&id, file, values, &SettingsSink::Daemon(daemon, id.clone()))
}

/// Where the editor persists what it changes: the app's own config directory
/// when the CLI can write it, the daemon otherwise.
enum SettingsSink<'a> {
    Local(std::path::PathBuf),
    Daemon(&'a client::Daemon, String),
}

impl SettingsSink<'_> {
    fn save(
        &self,
        values: &asc_daemon::daemon::pkg::settings::SettingValues,
    ) -> anyhow::Result<()> {
        match self {
            SettingsSink::Local(config_dir) => values.save(config_dir),
            SettingsSink::Daemon(daemon, id) => daemon.save_settings(id, values),
        }
    }
}

/// The editor itself: pick a category, edit its settings, repeat. Shared by
/// the in-process and the over-the-daemon entry points, which differ only in
/// where the values come from and where they are written back.
fn settings_editor(
    id: &str,
    file: Option<asc_daemon::daemon::pkg::settings::SettingsFile>,
    mut values: asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::settings::SettingCategory;

    let Some(file) = file else {
        println!("{}", tf(Msg::SettingsNone, id));
        return Ok(());
    };

    let mut changed = false;
    loop {
        println!();
        println!("{}", tf(Msg::SettingsHeader, id));
        for (i, category) in SettingCategory::ALL.iter().enumerate() {
            let count = file
                .settings
                .iter()
                .filter(|d| d.kind.category() == *category)
                .count();
            let suffix = match category {
                SettingCategory::Quota
                | SettingCategory::StartCommand
                | SettingCategory::Backups
                | SettingCategory::Gpus => String::new(),
                _ => format!(" ({count})"),
            };
            println!("  {}) {}{suffix}", i + 1, category.label());
        }
        println!();
        let line = read_line(t(Msg::SettingsPromptCategory))?;
        if line.is_empty() || line.eq_ignore_ascii_case("q") {
            break;
        }
        let Some(category) = line
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| SettingCategory::ALL.get(i))
        else {
            eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
            continue;
        };
        match category {
            SettingCategory::Quota => edit_quota(&file, &mut values, sink, &mut changed)?,
            SettingCategory::StartCommand => {
                edit_start_command(&file, &mut values, sink, &mut changed)?
            }
            SettingCategory::Backups => edit_backup_policy(&mut values, sink, &mut changed)?,
            SettingCategory::Gpus => edit_gpus(&mut values, sink, &mut changed)?,
            _ => {
                let defs: Vec<_> = file
                    .settings
                    .iter()
                    .filter(|d| d.kind.category() == *category)
                    .collect();
                edit_setting_defs(&defs, &mut values, sink, &mut changed)?;
            }
        }
    }
    if changed {
        println!("{}", tf(Msg::SettingsRestartHint, id));
    }
    Ok(())
}

/// One category of package-defined settings: the numbered list → pick →
/// validate → save loop of the editor.
fn edit_setting_defs(
    defs: &[&asc_daemon::daemon::pkg::settings::SettingDef],
    values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
    changed: &mut bool,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::settings::SettingKind;

    if defs.is_empty() {
        println!("{}", t(Msg::SettingsCategoryEmpty));
        return Ok(());
    }
    let key_w = defs.iter().map(|d| d.key.len()).max().unwrap_or(4);
    loop {
        println!();
        for (i, def) in defs.iter().enumerate() {
            let hint = def
                .constraint_hint()
                .map(|h| format!("  ({h})"))
                .unwrap_or_default();
            let title = def
                .title
                .as_deref()
                .map(|t| format!("  — {t}"))
                .unwrap_or_default();
            println!(
                "  {:>2}) {:<key_w$} = {}{hint}{title}",
                i + 1,
                def.key,
                values.display(def),
            );
        }
        println!();
        let line = read_line(t(Msg::SettingsPromptSelect))?;
        if line.is_empty() || line.eq_ignore_ascii_case("q") {
            break;
        }
        let Some(def) = line
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| defs.get(i))
        else {
            eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
            continue;
        };

        // Enums are picked from a numbered list; everything else is typed in.
        if def.kind == SettingKind::Enum {
            for (i, value) in def.values.iter().enumerate() {
                println!("  {}) {}", i + 1, def.display_of(&serde_json::json!(value)));
            }
        }
        let hint = def
            .constraint_hint()
            .map(|h| format!(" ({h})"))
            .unwrap_or_default();
        let mut raw = read_line(&tf2(Msg::SettingsPromptValue, &def.key, hint))?;
        if raw.is_empty() {
            continue;
        }
        // An enum answer may be the option number instead of the value.
        if def.kind == SettingKind::Enum
            && let Ok(n) = raw.parse::<usize>()
            && (1..=def.values.len()).contains(&n)
            && let Ok(picked) = serde_json::to_value(&def.values[n - 1])
        {
            raw = match &picked {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
        }
        match def.parse_value(&raw) {
            Ok(value) => {
                let shown = def.display_of(&value);
                values.set(&def.key, value);
                sink.save(values)?;
                *changed = true;
                println!("{}", tf2(Msg::SettingsSaved, &def.key, shown));
            }
            Err(err) => eprintln!("asc: {err:#}"),
        }
    }
    Ok(())
}

/// The quota category: max_cpu / max_ram / max_disk overrides on top of the
/// package `quota:` section. '-' resets a field to the package value.
fn edit_quota(
    file: &asc_daemon::daemon::pkg::settings::SettingsFile,
    values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
    changed: &mut bool,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::settings::{QuotaSpec, SettingValues, parse_size};

    const FIELDS: [&str; 3] = ["max_cpu", "max_ram", "max_disk"];
    loop {
        let over = values.quota_override()?.unwrap_or(QuotaSpec {
            max_cpu: None,
            max_ram: None,
            max_disk: None,
        });
        let package = file.quota.as_ref();
        let effective = [
            over.max_cpu
                .map(|c| c.to_string())
                .or_else(|| package.and_then(|q| q.max_cpu).map(|c| c.to_string())),
            over.max_ram
                .clone()
                .or_else(|| package.and_then(|q| q.max_ram.clone())),
            over.max_disk
                .clone()
                .or_else(|| package.and_then(|q| q.max_disk.clone())),
        ];
        println!();
        for (i, field) in FIELDS.iter().enumerate() {
            println!(
                "  {}) {:<8} = {}",
                i + 1,
                field,
                effective[i].as_deref().unwrap_or("-")
            );
        }
        println!();
        let line = read_line(t(Msg::SettingsPromptSelect))?;
        if line.is_empty() || line.eq_ignore_ascii_case("q") {
            break;
        }
        let Some(index) = line
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|i| *i < FIELDS.len())
        else {
            eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
            continue;
        };
        let raw = read_line(&tf(Msg::SettingsValueOrReset, FIELDS[index]))?;
        if raw.is_empty() {
            continue;
        }
        let mut over = over;
        if raw == "-" {
            match index {
                0 => over.max_cpu = None,
                1 => over.max_ram = None,
                _ => over.max_disk = None,
            }
        } else {
            // Validate before storing: max_cpu is a positive core count,
            // sizes must parse like the quota section does.
            match index {
                0 => match raw.parse::<f64>() {
                    Ok(cores) if cores > 0.0 => over.max_cpu = Some(cores),
                    _ => {
                        eprintln!("asc: {}", t(Msg::ErrQuotaCpu));
                        continue;
                    }
                },
                _ => {
                    if let Err(err) = parse_size(&raw) {
                        eprintln!("asc: {err:#}");
                        continue;
                    }
                    if index == 1 {
                        over.max_ram = Some(raw.clone());
                    } else {
                        over.max_disk = Some(raw.clone());
                    }
                }
            }
        }
        // Store only the set fields; an all-default override disappears.
        let mut object = serde_json::Map::new();
        if let Some(cpu) = over.max_cpu {
            object.insert("max_cpu".into(), serde_json::json!(cpu));
        }
        if let Some(ram) = &over.max_ram {
            object.insert("max_ram".into(), serde_json::json!(ram));
        }
        if let Some(disk) = &over.max_disk {
            object.insert("max_disk".into(), serde_json::json!(disk));
        }
        if object.is_empty() {
            values.remove(SettingValues::QUOTA_KEY);
        } else {
            values.set(SettingValues::QUOTA_KEY, serde_json::Value::Object(object));
        }
        sink.save(values)?;
        *changed = true;
        if raw == "-" {
            println!("{}", tf(Msg::SettingsReset, FIELDS[index]));
        } else {
            println!("{}", tf2(Msg::SettingsSaved, FIELDS[index], &raw));
        }
    }
    Ok(())
}

/// The start_command category: an app-level override of the package's start
/// command ('${VAR}' references resolve from the settings env at apply time).
fn edit_start_command(
    file: &asc_daemon::daemon::pkg::settings::SettingsFile,
    values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
    changed: &mut bool,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::settings::SettingValues;

    let effective = values
        .start_command_override()
        .or(file.start_command.as_deref())
        .unwrap_or("-");
    println!();
    println!("  start_command = {effective}");
    println!();
    let raw = read_line(&tf(Msg::SettingsValueOrReset, "start_command"))?;
    if raw.is_empty() {
        return Ok(());
    }
    if raw == "-" {
        values.remove(SettingValues::START_COMMAND_KEY);
        sink.save(values)?;
        *changed = true;
        println!("{}", tf(Msg::SettingsReset, "start_command"));
        return Ok(());
    }
    values.set(SettingValues::START_COMMAND_KEY, serde_json::json!(raw));
    sink.save(values)?;
    *changed = true;
    println!("{}", tf2(Msg::SettingsSaved, "start_command", &raw));
    Ok(())
}

/// The backups category: which configured storages to back up to
/// (multi-select — toggle numbers on and off), how many copies to keep per
/// storage, and a schedule the daemon's scheduler enforces —
/// `daily@HH:MM` or a cron expression, validated on input here. Stored under
/// the `$backup` reserved key, same convention as quota/start_command; an
/// all-default policy is removed rather than stored empty.
fn edit_backup_policy(
    values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
    changed: &mut bool,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::backup::storage::StorageList;
    use asc_daemon::daemon::pkg::settings::SettingValues;

    let storages = StorageList::load()?.names();
    const FIELDS: [&str; 3] = ["storages", "keep", "schedule"];
    loop {
        let mut policy = values.backup_policy()?.unwrap_or_default();
        println!();
        for (i, field) in FIELDS.iter().enumerate() {
            let shown = match *field {
                "storages" if policy.storages.is_empty() => "-".to_string(),
                "storages" => policy.storages.join(", "),
                "keep" => policy
                    .keep
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| "-".into()),
                _ => policy.schedule.clone().unwrap_or_else(|| "-".into()),
            };
            println!("  {}) {:<9} = {}", i + 1, field, shown);
        }
        println!();
        let line = read_line(t(Msg::SettingsPromptSelect))?;
        if line.is_empty() || line.eq_ignore_ascii_case("q") {
            break;
        }
        let Some(index) = line
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|i| *i < FIELDS.len())
        else {
            eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
            continue;
        };
        match index {
            0 => {
                println!();
                for (i, name) in storages.iter().enumerate() {
                    let mark = if policy.storages.iter().any(|s| s == name) {
                        "x"
                    } else {
                        " "
                    };
                    println!("  {}) [{mark}] {name}", i + 1);
                }
                let raw = read_line(t(Msg::BackupPolicyStorageToggle))?;
                if raw.is_empty() {
                    continue;
                }
                for token in raw.split([',', ' ']).filter(|t| !t.is_empty()) {
                    let Some(n) = token
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=storages.len()).contains(n))
                    else {
                        eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
                        continue;
                    };
                    let name = &storages[n - 1];
                    match policy.storages.iter().position(|s| s == name) {
                        Some(pos) => {
                            policy.storages.remove(pos);
                        }
                        None => policy.storages.push(name.clone()),
                    }
                }
            }
            1 => {
                let raw = read_line(t(Msg::BackupPolicyKeepPrompt))?;
                if raw.is_empty() {
                    continue;
                }
                if raw == "-" {
                    policy.keep = None;
                } else {
                    match raw.parse::<u32>() {
                        Ok(n) if n > 0 => policy.keep = Some(n),
                        _ => {
                            eprintln!("asc: keep must be a positive integer");
                            continue;
                        }
                    }
                }
            }
            _ => {
                let raw = read_line(t(Msg::BackupPolicySchedulePrompt))?;
                if raw.is_empty() {
                    continue;
                }
                if raw == "-" {
                    policy.schedule = None;
                } else {
                    // The scheduler will run this — reject what it cannot parse.
                    if let Err(err) = asc_daemon::daemon::scheduler::Schedule::parse(&raw) {
                        eprintln!("asc: {err}");
                        continue;
                    }
                    policy.schedule = Some(raw);
                }
            }
        }
        if policy.is_empty() {
            values.remove(SettingValues::BACKUP_KEY);
        } else {
            values.set(SettingValues::BACKUP_KEY, serde_json::to_value(&policy)?);
        }
        sink.save(values)?;
        *changed = true;
    }
    Ok(())
}

/// `asc attach` — through the daemon when one is running (no
/// docker-group membership and no access to the system app tree needed),
/// straight to the Engine otherwise (standalone install).
fn attach_anywhere(id: &str, config: &Config) -> anyhow::Result<()> {
    if let Some(daemon) = daemon_backend(config)? {
        eprintln!("{}", tf(Msg::AttachHint, id));
        return daemon.attach(id);
    }
    attach_cmd(id, config)
}

/// `asc attach` in-process — interactive app console in the terminal: the
/// app's output goes to stdout, the terminal's stdin goes to the app. Talks
/// straight to the Engine API (no running daemon needed); Docker fans the
/// output out to every attached client, so the CLI and browser tabs coexist.
fn attach_cmd(id: &str, config: &Config) -> anyhow::Result<()> {
    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    let status = manager.status(&ctx, id)?;
    let Runtime::Docker { container, .. } = &status.meta.runtime else {
        anyhow::bail!(tf2(Msg::AttachDockerOnly, id, status.meta.runtime.kind()));
    };
    if status.state != RuntimeState::Running {
        anyhow::bail!(tf2(Msg::AttachStartFirst, id, id));
    }
    // The hint goes to stderr so piped stdout stays pure app output.
    eprintln!("{}", tf(Msg::AttachHint, id));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(attach_loop(&config.docker, container));
    // tokio's stdin reads on the blocking pool; a plain drop of the runtime
    // would wait for the pending read (i.e. for the user to press Enter).
    runtime.shutdown_background();
    result
}

async fn attach_loop(
    cfg: &asc_daemon::daemon::config::DockerConfig,
    container: &str,
) -> anyhow::Result<()> {
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut attach = docker::attach(cfg, container, false).await?;
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut buf = [0u8; 4096];
    loop {
        tokio::select! {
            output = attach.output.next() => match output {
                Some(Ok(chunk)) => {
                    stdout.write_all(&chunk.into_bytes()).await?;
                    stdout.flush().await?;
                }
                Some(Err(err)) => anyhow::bail!("docker attach: {err}"),
                None => break, // app stopped
            },
            read = stdin.read(&mut buf) => {
                let n = read?;
                if n == 0 {
                    break; // stdin closed (Ctrl+D / piped input finished)
                }
                attach.input.write_all(&buf[..n]).await?;
            }
        }
    }
    Ok(())
}

/// `asc stats` — resource usage per app, like `docker stats --no-stream`;
/// with `--live`, keeps refreshing in place instead of exiting after one
/// sample, like plain `docker stats`. Root gets everyone's apps grouped by
/// owner. Each sample already costs ~500ms (CPU is a delta over a wall-clock
/// interval, [`AppManager::stats`] sleeps for it) — that doubles as the live
/// refresh cadence, no extra sleep needed.
fn stats_cmd(sort: StatsSort, live: bool, config: &Config) -> anyhow::Result<()> {
    // Through the daemon when its socket is there: it owns the app
    // tree and the Docker connection, so the counters are readable without
    // sudo and without the docker group. In-process otherwise.
    let daemon = daemon_backend(config)?;
    let manager = AppManager::new(config);
    let ctx = UserContext::current();
    loop {
        let mut stats: Vec<StatsRow> = match &daemon {
            Some(daemon) => daemon.stats()?.iter().map(remote_stats_row).collect(),
            None => manager.stats(&ctx)?.iter().map(local_stats_row).collect(),
        };
        if live {
            // Clear the screen and home the cursor before each redraw, like
            // `docker stats`/`top`.
            print!("\x1b[2J\x1b[H");
        }
        if stats.is_empty() {
            println!("{}", t(Msg::AppListEmpty));
        } else {
            print_stats_table(&mut stats, sort, ctx.is_root);
        }
        if !live {
            return Ok(());
        }
    }
}

/// One app's line in the stats table, from either backend — the fields
/// [`print_stats_table`] renders, and nothing else.
struct StatsRow {
    id: String,
    kind: String,
    owner: String,
    cpu_percent: Option<f64>,
    memory_bytes: Option<u64>,
    disk_bytes: u64,
    quota_disk_bytes: Option<u64>,
    disk_read_bytes: Option<u64>,
    disk_write_bytes: Option<u64>,
    net_rx_bytes: Option<u64>,
    net_tx_bytes: Option<u64>,
    disk_read_rate: Option<f64>,
    disk_write_rate: Option<f64>,
    net_rx_rate: Option<f64>,
    net_tx_rate: Option<f64>,
}

fn local_stats_row(s: &AppStats) -> StatsRow {
    StatsRow {
        id: s.meta.id.clone(),
        kind: s.meta.runtime.kind().to_string(),
        owner: s.meta.owner.name.clone(),
        cpu_percent: s.cpu_percent,
        memory_bytes: s.memory_bytes,
        disk_bytes: s.disk_bytes,
        quota_disk_bytes: s.quota_disk_bytes,
        disk_read_bytes: s.disk_read_bytes,
        disk_write_bytes: s.disk_write_bytes,
        net_rx_bytes: s.net_rx_bytes,
        net_tx_bytes: s.net_tx_bytes,
        disk_read_rate: s.disk_read_rate,
        disk_write_rate: s.disk_write_rate,
        net_rx_rate: s.net_rx_rate,
        net_tx_rate: s.net_tx_rate,
    }
}

fn remote_stats_row(s: &client::RemoteStats) -> StatsRow {
    StatsRow {
        id: s.id.clone(),
        kind: s.kind.clone(),
        owner: s.owner.clone(),
        cpu_percent: s.cpu_percent,
        memory_bytes: s.memory_bytes,
        disk_bytes: s.disk_bytes,
        quota_disk_bytes: s.quota_disk_bytes,
        disk_read_bytes: s.disk_read_bytes,
        disk_write_bytes: s.disk_write_bytes,
        net_rx_bytes: s.net_rx_bytes,
        net_tx_bytes: s.net_tx_bytes,
        disk_read_rate: s.disk_read_rate,
        disk_write_rate: s.disk_write_rate,
        net_rx_rate: s.net_rx_rate,
        net_tx_rate: s.net_tx_rate,
    }
}

/// "rx / tx" (or "read / write"), like `docker stats`'s NET I/O / BLOCK I/O
/// columns — cumulative since the app started, not a rate. A dash when the
/// runtime cannot report the pair at all (e.g. network I/O for a systemd or
/// process app, which has no network namespace of its own).
fn format_io_pair(a: Option<u64>, b: Option<u64>) -> String {
    match (a, b) {
        (Some(a), Some(b)) => format!("{} / {}", monitor::human_bytes(a), monitor::human_bytes(b)),
        _ => "-".to_string(),
    }
}

/// "rx/s / tx/s" (or "read/s / write/s") — current throughput, the delta of
/// the same two samples the CPU% comes from. A dash under the same
/// conditions as [`format_io_pair`].
fn format_rate_pair(a: Option<f64>, b: Option<f64>) -> String {
    match (a, b) {
        (Some(a), Some(b)) => format!(
            "{}/s / {}/s",
            monitor::human_bytes(a.round() as u64),
            monitor::human_bytes(b.round() as u64)
        ),
        _ => "-".to_string(),
    }
}

/// One `asc stats` render: sorts (highest consumer first, stopped apps
/// last) and prints, grouped by owner for root.
fn print_stats_table(stats: &mut [StatsRow], sort: StatsSort, group_by_owner: bool) {
    stats.sort_by(|a, b| {
        let key = |s: &StatsRow| match sort {
            StatsSort::Cpu => s.cpu_percent.unwrap_or(-1.0),
            StatsSort::Mem => s.memory_bytes.map(|m| m as f64).unwrap_or(-1.0),
        };
        key(b).total_cmp(&key(a))
    });

    let id_w = stats.iter().map(|s| s.id.len()).max().unwrap_or(2).max(2);
    let print_rows = |rows: &[&StatsRow]| {
        println!(
            "{:<id_w$}  {:<7}  {:>7}  {:>10}  {:<12}  {:>10}  {:<24}  {:<24}  {:<21}  DISK I/O",
            "ID", "KIND", "CPU %", "MEM", "QUOTA", "DISK", "NET/s", "DISK/s", "NET I/O"
        );
        for s in rows {
            let cpu = s
                .cpu_percent
                .map(|c| format!("{c:.1}%"))
                .unwrap_or_else(|| "-".into());
            let mem = s
                .memory_bytes
                .map(monitor::human_bytes)
                .unwrap_or_else(|| "-".into());
            let quota = match s.quota_disk_bytes {
                Some(quota) => static_bar(s.disk_bytes, quota, 10),
                None => "-".to_string(),
            };
            println!(
                "{:<id_w$}  {:<7}  {:>7}  {:>10}  {:<12}  {:>10}  {:<24}  {:<24}  {:<21}  {}",
                s.id,
                s.kind,
                cpu,
                mem,
                quota,
                monitor::human_bytes(s.disk_bytes),
                format_rate_pair(s.net_rx_rate, s.net_tx_rate),
                format_rate_pair(s.disk_read_rate, s.disk_write_rate),
                format_io_pair(s.net_rx_bytes, s.net_tx_bytes),
                format_io_pair(s.disk_read_bytes, s.disk_write_bytes),
            );
        }
    };
    if group_by_owner {
        let mut owners: Vec<&str> = stats.iter().map(|s| s.owner.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        for (i, owner) in owners.iter().enumerate() {
            if i > 0 {
                println!();
            }
            println!("{}", tf(Msg::OwnerLabel, owner));
            let rows: Vec<&StatsRow> = stats.iter().filter(|s| s.owner == *owner).collect();
            print_rows(&rows);
        }
    } else {
        let rows: Vec<&StatsRow> = stats.iter().collect();
        print_rows(&rows);
    }
}

fn state_label(state: RuntimeState) -> &'static str {
    match state {
        RuntimeState::Running => t(Msg::StateActive),
        RuntimeState::Stopped => t(Msg::StateInactive),
    }
}

/// The API's "running"/"stopped" strings, translated like [`state_label`].
fn remote_state_label(state: &str) -> &'static str {
    if state == "running" {
        t(Msg::StateActive)
    } else {
        t(Msg::StateInactive)
    }
}

/// Whether ANSI colors should be written: only when stdout is a real
/// terminal and the user has not opted out via `NO_COLOR` (no-color.org).
fn color_enabled() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// `label` padded to `width` first, *then* wrapped in a color escape — doing
/// it in that order keeps the escape bytes out of the padding, so later
/// `{:<n}` columns stay aligned in the terminal.
fn colored_state(label: &str, is_running: bool, width: usize) -> String {
    let padded = format!("{label:<width$}");
    if !color_enabled() {
        return padded;
    }
    let code = if is_running { "32" } else { "31" }; // green / red
    format!("\x1b[{code}m{padded}\x1b[0m")
}

/// One `asc app list` table row — the common shape of an app whether it
/// came from the local store or from the daemon API.
struct AppRow {
    id: String,
    uuid: Option<String>,
    name: String,
    kind: String,
    state: &'static str,
    is_running: bool,
    version: Option<String>,
    owner: String,
}

fn local_row(app: &AppStatus) -> AppRow {
    AppRow {
        id: app.meta.id.clone(),
        uuid: app.meta.uuid.clone(),
        name: app.meta.display_name().to_string(),
        kind: app.meta.runtime.kind().to_string(),
        state: state_label(app.state),
        is_running: app.state == RuntimeState::Running,
        version: app.meta.version.clone(),
        owner: app.meta.owner.name.clone(),
    }
}

fn remote_row(app: &RemoteApp) -> AppRow {
    AppRow {
        id: app.id.clone(),
        uuid: app.uuid.clone(),
        name: app.name.clone(),
        kind: app.kind.clone(),
        state: remote_state_label(&app.state),
        is_running: app.state == "running",
        version: app.version.clone(),
        owner: app.owner.clone(),
    }
}

/// Table of apps; root also gets a USER column (their apps span every
/// account, unlike a regular user who only ever sees their own). Column
/// headers are technical identifiers and stay English by convention (like
/// `docker ps`). NAME is the user's custom name (or the package title): both
/// it and the ID address the app in commands. STATE is colored (green =
/// running, red = stopped) when stdout is a terminal. `indent` prefixes every
/// printed line — used by `asc stacks` to nest a stack's apps under its name;
/// pass "" for a flat, unnested list.
fn print_app_list(apps: &[AppRow], show_user: bool, indent: &str) {
    print_app_list_inner(apps, show_user, indent, false);
}

/// Same table, but each row gets a tree connector (`├── `/`└── `) instead of
/// a fixed indent — used by `asc stacks` to draw its apps as a branch under
/// the stack name. `header_indent` must be as wide as a connector (4 cols)
/// so the column header still lines up with the rows.
fn print_app_tree(apps: &[AppRow], show_user: bool, header_indent: &str) {
    print_app_list_inner(apps, show_user, header_indent, true);
}

fn print_app_list_inner(apps: &[AppRow], show_user: bool, indent: &str, tree: bool) {
    if apps.is_empty() {
        println!("{indent}{}", t(Msg::AppListEmpty));
        return;
    }
    let row_prefix = |i: usize| -> &str {
        if !tree {
            indent
        } else if i + 1 == apps.len() {
            "└── "
        } else {
            "├── "
        }
    };
    let id_w = apps.iter().map(|a| a.id.len()).max().unwrap_or(2).max(2);
    let name_w = apps
        .iter()
        .map(|a| a.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let state_w = 10;
    // VERSION is no longer the trailing column (UUID is), so it needs a width.
    let version_w = apps
        .iter()
        .map(|a| a.version.as_deref().unwrap_or("-").chars().count())
        .max()
        .unwrap_or(7)
        .max(7);
    if show_user {
        let user_w = apps
            .iter()
            .map(|a| a.owner.chars().count())
            .max()
            .unwrap_or(4)
            .max(4);
        println!(
            "{indent}{:<id_w$}  {:<name_w$}  {:<7}  {:<state_w$}  {:<user_w$}  {:<version_w$}  UUID",
            "ID", "NAME", "KIND", "STATE", "USER", "VERSION"
        );
        for (i, app) in apps.iter().enumerate() {
            println!(
                "{}{:<id_w$}  {:<name_w$}  {:<7}  {}  {:<user_w$}  {:<version_w$}  {}",
                row_prefix(i),
                app.id,
                app.name,
                app.kind,
                colored_state(app.state, app.is_running, state_w),
                app.owner,
                app.version.as_deref().unwrap_or("-"),
                app.uuid.as_deref().unwrap_or("-"),
            );
        }
    } else {
        println!(
            "{indent}{:<id_w$}  {:<name_w$}  {:<7}  {:<state_w$}  {:<version_w$}  UUID",
            "ID", "NAME", "KIND", "STATE", "VERSION"
        );
        for (i, app) in apps.iter().enumerate() {
            println!(
                "{}{:<id_w$}  {:<name_w$}  {:<7}  {}  {:<version_w$}  {}",
                row_prefix(i),
                app.id,
                app.name,
                app.kind,
                colored_state(app.state, app.is_running, state_w),
                app.version.as_deref().unwrap_or("-"),
                app.uuid.as_deref().unwrap_or("-"),
            );
        }
    }
}

/// `asc stacks`: installed apps grouped by the stack (`asc.stack.yaml`
/// package) they came from — a tree per stack (`├──`/`└──` branches over its
/// apps, sorted by id), the stack name annotated with how many of its apps
/// are running (root sees all users' apps, like [`print_app_list`]). An
/// app's stack is read from `meta.package` (recorded as
/// `"<stack>/<app>"` at install); an app installed on its own has no `/` in
/// `package` and is not part of any stack, so it never appears here.
fn stacks_cmd(config: &Config) -> anyhow::Result<()> {
    // Same backend rule as `asc ls`: the daemon when it is there,
    // in-process otherwise. The grouping is the CLI's own work either way.
    let apps: Vec<(String, AppRow)> = match daemon_backend(config)? {
        Some(daemon) => daemon
            .list()?
            .iter()
            .filter_map(|app| Some((stack_of(app.package.as_deref())?, remote_row(app))))
            .collect(),
        None => AppManager::new(config)
            .list(&UserContext::current())?
            .iter()
            .filter_map(|app| Some((stack_of(app.meta.package.as_deref())?, local_row(app))))
            .collect(),
    };

    let mut stacks: std::collections::BTreeMap<String, Vec<AppRow>> =
        std::collections::BTreeMap::new();
    for (stack, row) in apps {
        stacks.entry(stack).or_default().push(row);
    }

    if stacks.is_empty() {
        println!("{}", t(Msg::StacksEmpty));
        return Ok(());
    }

    let show_user = UserContext::current().is_root;
    for (i, (stack, mut apps)) in stacks.into_iter().enumerate() {
        if i > 0 {
            println!();
        }
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        let running = apps.iter().filter(|a| a.is_running).count();
        println!("{stack} [{running}/{}]", apps.len());
        print_app_tree(&apps, show_user, "    ");
    }
    Ok(())
}

/// The stack an app belongs to: the part before the `/` of its install spec
/// (`"<stack>/<app>"`). `None` for an app installed on its own.
fn stack_of(package: Option<&str>) -> Option<String> {
    package
        .and_then(|package| package.split_once('/'))
        .map(|(stack, _)| stack.to_string())
}

fn service_cmd(action: ServiceAction) -> anyhow::Result<()> {
    if !matches!(action, ServiceAction::Status) {
        service::require_root()?;
    }
    let manager = service::detect()?;
    match action {
        ServiceAction::Install => {
            manager.install()?;
            println!("{}", t(Msg::ServiceInstalled));
        }
        ServiceAction::Uninstall => {
            manager.uninstall()?;
            println!("{}", t(Msg::ServiceUninstalled));
        }
        ServiceAction::Start => {
            manager.start()?;
            println!("{}", t(Msg::ServiceStarted));
        }
        ServiceAction::Stop => {
            manager.stop()?;
            println!("{}", t(Msg::ServiceStopped));
        }
        ServiceAction::Restart => {
            manager.restart()?;
            println!("{}", t(Msg::ServiceRestarted));
        }
        ServiceAction::Status => print_service_state()?,
    }
    Ok(())
}

/// Bind this node to a platform. Writing the token and the platform URL
/// touches root-owned files, so the command requires root just like
/// `asc service install`.
fn connect_cmd(mut config: Config, token: &str, url: Option<&str>) -> anyhow::Result<()> {
    service::require_root()?;
    if url.is_some_and(|value| value.starts_with("http://")) {
        eprintln!("{}", t(Msg::PlatformInsecureUrl));
    }
    let registration = platform::register(&mut config, token, url)?;
    println!(
        "{}",
        tf2(
            Msg::PlatformRegistered,
            &registration.platform_url,
            &registration.node_id
        )
    );
    platform::print_ssh_access(&registration.ssh_access);
    Ok(())
}

/// `asc api …` — the daemon's API surface and its bearer tokens.
/// Everything here goes through the unix socket, where the peer
/// uid is the authorization: the daemon itself decides whether this caller
/// may manage tokens, so the CLI does not second-guess it with its own root
/// check. What the CLI does insist on is a running daemon — the token store
/// lives in its memory, and an in-process fallback would answer about a
/// state nobody is serving.
fn api_cmd(action: ApiAction, config: Config) -> anyhow::Result<()> {
    // Writing config.toml touches a root-owned file and needs no daemon;
    // everything else reads live state out of the running one.
    match action {
        ApiAction::Tls {
            mode,
            domain,
            cert,
            key,
        } => return api_tls_cmd(config, mode.into(), domain, cert, key),
        ApiAction::Listen { address } => return api_listen_cmd(config, address),
        _ => {}
    }

    let daemon = client::Daemon::connect(&config)?
        .ok_or_else(|| anyhow::anyhow!(t(Msg::TokenNeedsDaemon)))?;
    match action {
        ApiAction::Status => api_status_cmd(&daemon, &config),
        ApiAction::Token { action } => match action {
            TokenAction::Show => {
                println!("{}", daemon.primary_token()?);
                Ok(())
            }
            TokenAction::Issue { ttl, label } => {
                let (token, expires_at) =
                    daemon.issue_access_token(ttl, label.as_deref().unwrap_or("asc cli"))?;
                println!("{}", t(Msg::TokenIssued));
                println!("{token}");
                println!("{}", tf(Msg::TokenIssuedExpiry, expires_at));
                Ok(())
            }
            TokenAction::Revoke => {
                println!("{}", tf(Msg::TokenRevoked, daemon.revoke_access_tokens()?));
                Ok(())
            }
            TokenAction::Rotate { grace } => {
                let (token, grace_until) = daemon.rotate_primary_token(grace)?;
                println!("{}", t(Msg::TokenRotated));
                println!("{token}");
                if let Some(until) = grace_until.filter(|value| *value > 0) {
                    println!("{}", tf(Msg::TokenRotatedGrace, until));
                }
                // Rotating from the machine leaves the platform holding a
                // token that is about to stop working. Saying so here is the
                // only warning the operator gets on this path.
                if config.platform.node_id.is_some() {
                    eprintln!("{}", t(Msg::TokenRotatedWarning));
                }
                Ok(())
            }
        },
        // Handled above, before the daemon connection.
        ApiAction::Tls { .. } | ApiAction::Listen { .. } => unreachable!(),
    }
}

/// Choose how the listener terminates TLS, validating before writing: a
/// config that cannot work should be refused where it is entered, not at the
/// next daemon start.
fn api_tls_cmd(
    mut config: Config,
    mode: TlsMode,
    domain: Option<String>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
) -> anyhow::Result<()> {
    service::require_root()?;
    config.api.tls = mode;
    if let Some(domain) = domain {
        config.api.domain = (!domain.is_empty()).then_some(domain);
    }
    if cert.is_some() {
        config.api.tls_cert = cert;
    }
    if key.is_some() {
        config.api.tls_key = key;
    }
    config.api.validate()?;

    // A self-signed certificate is issued for a fixed set of names, so a new
    // domain means the old certificate no longer covers it.
    if mode == TlsMode::SelfSigned {
        let _ = std::fs::remove_file(asc_daemon::daemon::api::tls::cert_path());
        let _ = std::fs::remove_file(asc_daemon::daemon::api::tls::key_path());
    }
    config.save()?;
    println!("{}", tf(Msg::ApiTlsSet, mode));
    println!("{}", t(Msg::ApiRestartHint));
    Ok(())
}

/// Set the listen address. Leaving loopback exposes the bearer token to the
/// network, so it is worth saying so out loud.
fn api_listen_cmd(mut config: Config, address: String) -> anyhow::Result<()> {
    service::require_root()?;
    config.api.listen = address;
    config.api.validate()?;
    if !config.api.is_loopback() && config.api.tls == TlsMode::Off {
        eprintln!("{}", t(Msg::ApiListenInsecure));
    }
    let listen = config.api.listen.clone();
    config.save()?;
    println!("{}", tf(Msg::ApiListenSet, listen));
    println!("{}", t(Msg::ApiRestartHint));
    Ok(())
}

fn api_status_cmd(daemon: &client::Daemon, config: &Config) -> anyhow::Result<()> {
    let status = daemon.token_status()?;
    println!("listen: {}", config.api.listen);
    println!("socket: {}", config.api.socket.display());
    println!("tls: {}", config.api.tls);
    if let Some(fingerprint) = asc_daemon::daemon::api::tls::current_fingerprint() {
        println!("fingerprint: {fingerprint}");
    }
    println!(
        "{}",
        tf(
            Msg::TokenPrimaryLabel,
            status["primary_digest"].as_str().unwrap_or("-")
        )
    );
    println!(
        "{}",
        tf2(
            Msg::TokenAccessLive,
            status["access_tokens_live"].as_u64().unwrap_or(0),
            status["ttl_default_secs"].as_u64().unwrap_or(0),
        )
    );
    match status["rotation"]["grace_until"]
        .as_i64()
        .filter(|v| *v > 0)
    {
        Some(until) => println!("{}", tf(Msg::TokenRotationPending, until)),
        None => println!("{}", t(Msg::TokenRotationNone)),
    }
    Ok(())
}

fn status_cmd(config: &Config) -> anyhow::Result<()> {
    // The banner is for humans: piped output (grep, scripts) stays clean.
    // SAFETY: isatty() has no preconditions.
    if unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1 {
        println!("{}", asc_daemon::BANNER);
        println!();
    }
    println!("asc {}", asc_daemon::VERSION);
    print_service_state()?;
    match (&config.platform.url, &config.platform.node_id) {
        (Some(url), Some(node_id)) => println!("{}", tf2(Msg::PlatformStatus, url, node_id)),
        _ => println!("{}", t(Msg::PlatformNotConnected)),
    }
    // Through the daemon when it answers (the counts then reflect what the
    // caller may see per SO_PEERCRED); silently in-process otherwise —
    // status is diagnostics and must work with a broken daemon too.
    let (running, total) = match client::Daemon::connect(config).ok().flatten() {
        Some(daemon) => {
            let (_, running, total) = daemon.status()?;
            (running as usize, total as usize)
        }
        None => {
            let manager = AppManager::new(config);
            let apps = manager.list(&UserContext::current())?;
            let running = apps
                .iter()
                .filter(|a| a.state == RuntimeState::Running)
                .count();
            (running, apps.len())
        }
    };
    println!("{}", tf2(Msg::StatusApps, running, total));
    print_system_metrics();
    Ok(())
}

/// System metrics block of `asc status`. Sampled by the CLI itself (no
/// running daemon required); skipped silently if /proc is unreadable.
fn print_system_metrics() {
    let Ok(metrics) = monitor::system::snapshot_blocking() else {
        return;
    };
    let usage = metrics
        .cpu
        .usage_percent
        .map(|u| format!("{u:.0}%"))
        .unwrap_or_else(|| "-".into());
    let load = format!(
        "{:.2} {:.2} {:.2}",
        metrics.cpu.load1, metrics.cpu.load5, metrics.cpu.load15
    );
    println!("{}", tf3(Msg::StatusCpu, usage, metrics.cpu.cores, load));
    println!(
        "{}",
        tf(
            Msg::StatusMemory,
            usage_string(metrics.memory.used, metrics.memory.total)
        )
    );
    for disk in &metrics.disks {
        println!(
            "{}",
            tf2(
                Msg::StatusDisk,
                &disk.mount,
                usage_string(disk.used, disk.total)
            )
        );
    }
    // Nothing is printed on a machine without a GPU: an empty list is the
    // normal case on a server, not a failure worth a line.
    for gpu in &metrics.gpus {
        let load = gpu
            .utilization_percent
            .map(|u| format!("{u:.0}%"))
            .unwrap_or_else(|| "-".into());
        println!(
            "{}",
            tf3(
                Msg::StatusGpu,
                &gpu.name,
                load,
                usage_string(gpu.memory_used, gpu.memory_total)
            )
        );
    }
}

/// `asc hardware`: the machine's inventory plus the live
/// readings of every temperature and fan sensor. Read in-process, like the
/// metrics block of `asc status` — it needs no running daemon.
fn hardware_cmd(json: bool) -> anyhow::Result<()> {
    use monitor::hardware;

    let info = hardware::hardware_info(true);
    let sensors = monitor::sensors::collect();
    if json {
        let mut value = serde_json::to_value(&info)?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "temperatures".into(),
                serde_json::to_value(&sensors.temperatures)?,
            );
            object.insert("fans".into(), serde_json::to_value(&sensors.fans)?);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    let machine_type = match info.machine.machine_type.as_str() {
        "bare_metal" => t(Msg::HwMachineBareMetal),
        "virtual_machine" => t(Msg::HwMachineVirtual),
        "container" => t(Msg::HwMachineContainer),
        _ => t(Msg::HwMachineUnknown),
    };
    let mut machine = machine_type.to_string();
    if !matches!(info.machine.virtualization.as_str(), "" | "none") {
        machine.push_str(&format!(" ({})", info.machine.virtualization));
    }
    let provider = info.machine.hypervisor_vendor.clone().or_else(|| {
        let parts: Vec<&str> = [
            info.machine.system_vendor.as_deref(),
            info.machine.product_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    });
    if let Some(provider) = provider {
        machine.push_str(&format!(" — {provider}"));
    }
    println!("{}: {machine}", t(Msg::HwMachine));

    let cpu = &info.cpu;
    let mut cpu_line = cpu
        .model
        .clone()
        .or_else(|| cpu.vendor.clone())
        .unwrap_or_else(|| t(Msg::HwHidden).to_string());
    cpu_line.push_str(&format!(
        " · {}",
        tf3(
            Msg::HwCpuTopology,
            cpu.sockets,
            cpu.physical_cores,
            cpu.threads
        )
    ));
    if let Some(mhz) = cpu.max_mhz {
        cpu_line.push_str(&format!(" · {:.1} GHz", mhz / 1000.0));
    }
    println!("{}: {cpu_line}", t(Msg::HwCpu));

    let board = &info.board;
    let board_name = [board.vendor.as_deref(), board.name.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let bios = [board.bios_vendor.as_deref(), board.bios_version.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let board_line = match (board_name.is_empty(), bios.is_empty()) {
        (true, true) => t(Msg::HwHidden).to_string(),
        (false, true) => board_name,
        (true, false) => format!("BIOS {bios}"),
        (false, false) => format!("{board_name} · BIOS {bios}"),
    };
    println!("{}: {board_line}", t(Msg::HwBoard));

    println!(
        "{}: {}",
        t(Msg::HwMemory),
        monitor::human_bytes(info.memory.total_bytes)
    );
    if info.memory.modules.is_empty() {
        println!("  {}", t(Msg::HwMemoryHidden));
    }
    for module in &info.memory.modules {
        let mut parts = vec![monitor::human_bytes(module.size_bytes)];
        parts.extend(module.kind.clone());
        if let Some(speed) = module.configured_speed_mts.or(module.speed_mts) {
            parts.push(format!("{speed} MT/s"));
        }
        parts.extend(module.manufacturer.clone());
        parts.extend(module.part_number.clone());
        println!(
            "  {:<10} {}",
            module.slot.as_deref().unwrap_or("-"),
            parts.join(" · ")
        );
    }

    println!("{}:", t(Msg::HwDisks));
    if info.disks.is_empty() {
        println!("  {}", t(Msg::HwNone));
    }
    for disk in &info.disks {
        println!(
            "  {:<10} {:>10}  {:<7} {}",
            disk.name,
            monitor::human_bytes(disk.size_bytes),
            disk.kind,
            disk.model.as_deref().unwrap_or("")
        );
    }

    println!("{}:", t(Msg::HwGpus));
    if info.gpus.is_empty() {
        println!("  {}", t(Msg::HwNone));
    }
    for gpu in &info.gpus {
        let vram = gpu
            .vram_bytes
            .map(monitor::human_bytes)
            .unwrap_or_else(|| "-".into());
        println!("  {}  {}  {vram}", gpu.id, gpu.model);
        let status = if gpu.attachable {
            t(Msg::HwAttachable).to_string()
        } else {
            tf(
                Msg::HwNotAttachable,
                gpu_hint_text(gpu.attach_hint.as_deref()),
            )
        };
        println!("    {status}");
    }

    println!("{}:", t(Msg::HwSensors));
    if sensors.temperatures.is_empty() {
        println!("  {}", t(Msg::HwNoSensors));
    }
    for sensor in &sensors.temperatures {
        println!(
            "  {:<8} {:<14} {:<20} {:>6.1} °C",
            sensor.kind, sensor.device_id, sensor.label, sensor.temperature_c
        );
    }
    if !sensors.fans.is_empty() {
        println!("{}:", t(Msg::HwFans));
        for fan in &sensors.fans {
            println!("  {:<14} {:<20} {:>6} RPM", fan.chip, fan.label, fan.rpm);
        }
    }
    Ok(())
}

/// The reason code of a GPU that cannot be attached, in the CLI's language.
fn gpu_hint_text(code: Option<&str>) -> &'static str {
    match code {
        Some("driver_not_loaded") => t(Msg::HwHintDriver),
        Some("toolkit_missing") => t(Msg::HwHintToolkit),
        Some("no_render_node") => t(Msg::HwHintRender),
        _ => t(Msg::HwHintVendor),
    }
}

/// The gpus category of `asc app settings`: which of the host's
/// video cards the app's container is given. Multi-select by toggling
/// numbers, like the backup storages; stored as PCI addresses under the
/// `$gpus` reserved key. A card that cannot be attached cannot be added, but
/// one already selected and since removed from the host can still be dropped.
fn edit_gpus(
    values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
    sink: &SettingsSink<'_>,
    changed: &mut bool,
) -> anyhow::Result<()> {
    use asc_daemon::daemon::pkg::settings::SettingValues;

    let inventory = monitor::hardware::hardware_info(false);
    loop {
        let mut selected = values.gpus()?;
        let mut rows: Vec<(String, String, bool)> = inventory
            .gpus
            .iter()
            .map(|gpu| {
                let vram = gpu
                    .vram_bytes
                    .map(monitor::human_bytes)
                    .unwrap_or_else(|| "-".into());
                let note = if gpu.attachable {
                    String::new()
                } else {
                    format!(
                        "  ({})",
                        tf(
                            Msg::HwNotAttachable,
                            gpu_hint_text(gpu.attach_hint.as_deref())
                        )
                    )
                };
                (
                    gpu.id.clone(),
                    format!("{}  {vram}{note}", gpu.model),
                    gpu.attachable,
                )
            })
            .collect();
        for address in &selected {
            if !rows.iter().any(|(id, _, _)| id == address) {
                rows.push((address.clone(), "?".to_string(), true));
            }
        }
        if rows.is_empty() {
            println!("{}", t(Msg::SettingsGpuNone));
            return Ok(());
        }
        println!();
        for (i, (id, label, _)) in rows.iter().enumerate() {
            let mark = if selected.contains(id) { "x" } else { " " };
            println!("  {}) [{mark}] {id}  {label}", i + 1);
        }
        let raw = read_line(t(Msg::SettingsGpuToggle))?;
        if raw.is_empty() {
            break;
        }
        let previous = selected.clone();
        for token in raw.split([',', ' ']).filter(|t| !t.is_empty()) {
            let Some(n) = token
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=rows.len()).contains(n))
            else {
                eprintln!("asc: {}", t(Msg::AuthInvalidChoice));
                continue;
            };
            let (id, _, attachable) = &rows[n - 1];
            match selected.iter().position(|s| s == id) {
                Some(pos) => {
                    selected.remove(pos);
                }
                None if *attachable => selected.push(id.clone()),
                None => eprintln!(
                    "asc: {id}: {}",
                    tf(
                        Msg::HwNotAttachable,
                        gpu_hint_text(
                            inventory
                                .gpus
                                .iter()
                                .find(|gpu| &gpu.id == id)
                                .and_then(|gpu| gpu.attach_hint.as_deref())
                        )
                    )
                ),
            }
        }
        selected.sort();
        selected.dedup();
        let store = |values: &mut asc_daemon::daemon::pkg::settings::SettingValues,
                     list: &[String]| {
            if list.is_empty() {
                values.remove(SettingValues::GPUS_KEY);
            } else {
                values.set(SettingValues::GPUS_KEY, serde_json::json!(list));
            }
        };
        store(values, &selected);
        if let Err(err) = sink.save(values) {
            eprintln!("asc: {err:#}");
            store(values, &previous);
            continue;
        }
        *changed = true;
    }
    Ok(())
}

/// "1.2 GiB / 15.6 GiB (7%)" — language-neutral usage figure.
fn usage_string(used: u64, total: u64) -> String {
    let percent = (used * 100).checked_div(total).unwrap_or(0);
    format!(
        "{} / {} ({percent}%)",
        monitor::human_bytes(used),
        monitor::human_bytes(total)
    )
}

fn print_service_state() -> anyhow::Result<()> {
    let state = match service::detect() {
        Ok(manager) => match manager.state()? {
            ServiceState::Active => t(Msg::StateActive).to_string(),
            ServiceState::Inactive => t(Msg::StateInactive).to_string(),
            ServiceState::NotInstalled => t(Msg::StateNotInstalled).to_string(),
        },
        // Unsupported host (no systemd / not Linux): report why instead of failing.
        Err(err) => err.to_string(),
    };
    println!("{}", tf(Msg::StatusService, state));
    Ok(())
}

fn config_cmd(action: ConfigAction, mut config: Config) -> anyhow::Result<()> {
    match action {
        ConfigAction::Lang { lang: None } => {
            println!("{}", tf(Msg::ConfigLangCurrent, config.language));
        }
        ConfigAction::Lang { lang: Some(lang) } => {
            config.language = lang;
            config.save()?;
            i18n::set_lang(lang);
            println!("{}", tf(Msg::ConfigLangSet, lang));
        }
        ConfigAction::Debug { state: None } => {
            let current = if config.log.level == "debug" {
                OnOff::On
            } else {
                OnOff::Off
            };
            println!("{}", tf(Msg::ConfigDebugCurrent, current));
        }
        ConfigAction::Debug { state: Some(state) } => {
            config.log.level = match state {
                OnOff::On => "debug".to_string(),
                OnOff::Off => "info".to_string(),
            };
            let daemon_running = config.api.socket.exists();
            config.save()?;
            println!("{}", tf(Msg::ConfigDebugSet, state));
            // The level just written is this caller's own (root writes
            // /etc/asc/config.toml, a regular user ~/.asc/config.toml), and
            // the daemon reads its copy once, at startup. Anything the daemon
            // does on the CLI's behalf — installs and image builds above all —
            // therefore keeps logging at the old level until it restarts,
            // which is exactly the trap that makes `asc install` look silent.
            if daemon_running {
                println!("{}", tf(Msg::ConfigDebugDaemonHint, state));
            }
        }
    }
    Ok(())
}

// ── asc web ──────────────────────────────────────────────

#[derive(Subcommand)]
enum WebAction {
    /// Show the web server: engine, mode, version, state, last apply
    Status,
    /// Install nginx (or adopt the one already on this host) and apply
    Install {
        /// system — distribution/nginx.org package under systemd;
        /// docker — the asc-webserver container on the host network
        #[arg(long, value_enum, default_value_t = WebModeArg::System)]
        mode: WebModeArg,
    },
    /// Remove the web server (an adopted nginx gets its own config back)
    Uninstall {
        /// Also delete generated configs, sites and certificates
        #[arg(long)]
        purge: bool,
    },
    /// Check the configuration with `nginx -t` without applying it
    Test,
    /// Re-render the configuration, check it and reload nginx
    Reload,
    /// Sites: domains proxied to apps or addresses
    Site {
        #[command(subcommand)]
        action: WebSiteAction,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum WebModeArg {
    System,
    Docker,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum WebBalanceArg {
    RoundRobin,
    LeastConn,
    IpHash,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum WebHealthArg {
    Off,
    Tcp,
    Http,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum WebTlsArg {
    None,
    Letsencrypt,
}

#[derive(Subcommand)]
enum WebSiteAction {
    /// List sites with their TLS and apply state
    List,
    /// Add or replace a site: `asc web site add app.example.com --app grafana --port 3000 --tls letsencrypt`
    Add(Box<WebSiteAddArgs>),
    /// Show one site, including the last nginx error
    Show { id: String },
    /// Remove a site
    Remove { id: String },
    /// Request a Let's Encrypt certificate now, ignoring the retry backoff
    Renew { id: String },
}

#[derive(clap::Args)]
struct WebSiteAddArgs {
    /// Domain names the site answers to
    #[arg(required = true)]
    names: Vec<String>,
    /// Site id (default: the first name)
    #[arg(long)]
    id: Option<String>,
    /// Installed app to proxy to (id or name)
    #[arg(long)]
    app: Option<String>,
    /// The app's container-side port
    #[arg(long)]
    port: Option<u16>,
    /// Proxy to an address instead of an app: host:port. Repeat it to load
    /// balance between several servers
    #[arg(long, conflicts_with_all = ["app", "port"])]
    to: Vec<String>,
    /// Load balancing method between several --to servers
    #[arg(long, value_enum, default_value_t = WebBalanceArg::RoundRobin)]
    balance: WebBalanceArg,
    /// Active health checks of the servers: a failing one leaves rotation
    #[arg(long, value_enum, default_value_t = WebHealthArg::Off)]
    health: WebHealthArg,
    /// Request path of an http health check
    #[arg(long, default_value = "/")]
    health_path: String,
    /// HTTPS: none or a Let's Encrypt certificate issued by the daemon
    #[arg(long, value_enum, default_value_t = WebTlsArg::None)]
    tls: WebTlsArg,
    /// The domain is proxied by Cloudflare: log visitors' real IPs
    #[arg(long)]
    cloudflare: bool,
    /// Do not forward WebSocket upgrades
    #[arg(long)]
    no_websocket: bool,
    /// Largest request body, nginx syntax (64m, 1g)
    #[arg(long)]
    max_body: Option<String>,
}

/// Where `asc web` sends its calls: the running daemon, or — with no daemon
/// on this host — the web server manager in-process, as root.
enum WebBackend {
    Daemon(client::Daemon),
    Local(Box<asc_daemon::daemon::webserver::WebServer>),
}

impl WebBackend {
    fn open(config: &Config) -> anyhow::Result<Self> {
        match daemon_backend(config)? {
            Some(daemon) => Ok(Self::Daemon(daemon)),
            None if UserContext::current().is_root => Ok(Self::Local(Box::new(
                asc_daemon::daemon::webserver::WebServer::new(config),
            ))),
            None => anyhow::bail!("{}", t(Msg::WebRootRequired)),
        }
    }

    fn overview(&self) -> anyhow::Result<serde_json::Value> {
        match self {
            Self::Daemon(d) => d.web("GET", "/v1/webserver", None),
            Self::Local(w) => Ok(serde_json::to_value(w.overview())?),
        }
    }

    fn sites(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let value = match self {
            Self::Daemon(d) => d.web("GET", "/v1/webserver/sites", None)?["sites"].clone(),
            Self::Local(w) => serde_json::to_value(w.sites(None)?)?,
        };
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    fn site(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let found = match self {
            Self::Daemon(d) => d.web("GET", &format!("/v1/webserver/sites/{id}"), None),
            Self::Local(w) => w
                .site(id)
                .map(|v| serde_json::to_value(v).unwrap_or_default()),
        };
        found.map_err(|_| anyhow::anyhow!(tf(Msg::WebSiteNotFound, id)))
    }
}

fn web_cmd(action: WebAction, config: &Config) -> anyhow::Result<()> {
    use asc_daemon::daemon::webserver::model;
    let backend = WebBackend::open(config)?;
    match action {
        WebAction::Status => {
            let o = backend.overview()?;
            if !o["installed"].as_bool().unwrap_or(false) {
                println!("{}", t(Msg::WebNotInstalled));
                return Ok(());
            }
            print_web_overview(&o);
        }
        WebAction::Install { mode } => {
            let mode = match mode {
                WebModeArg::System => model::Mode::System,
                WebModeArg::Docker => model::Mode::Docker,
            };
            eprintln!("{}", tf(Msg::WebInstalling, mode.label()));
            let overview = match &backend {
                WebBackend::Daemon(d) => {
                    let json = d.web(
                        "POST",
                        "/v1/webserver/install",
                        Some(serde_json::json!({ "mode": mode.label() })),
                    )?;
                    for line in json["log"].as_array().into_iter().flatten() {
                        eprintln!("  {}", line.as_str().unwrap_or_default());
                    }
                    json["webserver"].clone()
                }
                WebBackend::Local(w) => {
                    let overview = w.install(mode, &mut |line| eprintln!("  {line}"))?;
                    serde_json::to_value(overview)?
                }
            };
            println!("{}", tf(Msg::WebInstalled, web_engine_label(&overview)));
        }
        WebAction::Uninstall { purge } => {
            match &backend {
                WebBackend::Daemon(d) => {
                    let path = format!("/v1/webserver?purge={purge}");
                    let json = d.web("DELETE", &path, None)?;
                    for line in json["log"].as_array().into_iter().flatten() {
                        eprintln!("  {}", line.as_str().unwrap_or_default());
                    }
                }
                WebBackend::Local(w) => w.uninstall(purge, &mut |line| eprintln!("  {line}"))?,
            }
            println!("{}", t(Msg::WebUninstalled));
        }
        WebAction::Test => {
            let (ok, output) = match &backend {
                WebBackend::Daemon(d) => {
                    let json = d.web("POST", "/v1/webserver/test", None)?;
                    (
                        json["ok"].as_bool().unwrap_or(false),
                        json["output"].as_str().unwrap_or_default().to_string(),
                    )
                }
                WebBackend::Local(w) => w.test()?,
            };
            if ok {
                println!("{}", t(Msg::WebTestOk));
            } else {
                println!("{}\n{}", t(Msg::WebTestFailed), output.trim());
                std::process::exit(1);
            }
        }
        WebAction::Reload => {
            match &backend {
                WebBackend::Daemon(d) => {
                    d.web("POST", "/v1/webserver/reload", None)?;
                }
                WebBackend::Local(w) => w.reload()?,
            }
            println!("{}", t(Msg::WebReloaded));
        }
        WebAction::Site { action } => web_site_cmd(action, &backend)?,
    }
    Ok(())
}

fn web_engine_label(o: &serde_json::Value) -> String {
    let mut label = format!(
        "{} {}",
        o["engine"].as_str().unwrap_or("nginx"),
        o["version"].as_str().unwrap_or("")
    )
    .trim()
    .to_string();
    let mut notes = vec![o["mode"].as_str().unwrap_or("-").to_string()];
    if o["adopted"].as_bool().unwrap_or(false) {
        notes.push("adopted".into());
    }
    notes.push(if o["running"].as_bool().unwrap_or(false) {
        "running".into()
    } else {
        "stopped".into()
    });
    label.push_str(&format!(" ({})", notes.join(", ")));
    label
}

fn print_web_overview(o: &serde_json::Value) {
    println!("{:<14} {}", "WEB SERVER", web_engine_label(o));
    println!("{:<14} {}", "SITES", o["site_count"].as_u64().unwrap_or(0));
    println!(
        "{:<14} {}",
        "LAST APPLY",
        local_minute(o["last_applied"].as_i64().unwrap_or(0))
    );
    let cf = o["cloudflare_updated"].as_i64().unwrap_or(0);
    println!(
        "{:<14} {}",
        "CLOUDFLARE",
        if cf == 0 {
            "embedded list".to_string()
        } else {
            local_minute(cf)
        }
    );
    let error = o["last_error"].as_str().unwrap_or_default();
    if !error.is_empty() {
        println!("{:<14} {}", "LAST ERROR", error.trim());
    }
}

fn web_site_target(site: &serde_json::Value) -> String {
    site["upstream"]["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| match s["kind"].as_str() {
            Some("app") => format!("{}:{}", s["app"].as_str().unwrap_or("?"), s["port"]),
            _ => s["address"].as_str().unwrap_or("?").to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn web_site_cmd(action: WebSiteAction, backend: &WebBackend) -> anyhow::Result<()> {
    use asc_daemon::daemon::webserver::model::{
        Balance, HealthCheck, HealthKind, Proxy, RealIp, Site, Target, Tls, TlsMode, Upstream,
        UpstreamServer,
    };
    match action {
        WebSiteAction::List => {
            let sites = backend.sites()?;
            if sites.is_empty() {
                println!("{}", t(Msg::WebSiteListEmpty));
                return Ok(());
            }
            let id_w = sites
                .iter()
                .map(|s| s["id"].as_str().unwrap_or("").len())
                .max()
                .unwrap_or(2)
                .max(2);
            println!(
                "{:<id_w$}  {:<32}  {:<24}  {:<12}  {:<16}  {:<8}  OWNER",
                "ID", "NAMES", "TARGET", "TLS", "EXPIRES", "STATE"
            );
            for s in &sites {
                let names = s["server_names"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                println!(
                    "{:<id_w$}  {:<32}  {:<24}  {:<12}  {:<16}  {:<8}  {}",
                    s["id"].as_str().unwrap_or(""),
                    names,
                    web_site_target(s),
                    s["status"]["tls"]["state"].as_str().unwrap_or("none"),
                    local_minute(s["status"]["tls"]["not_after"].as_i64().unwrap_or(0)),
                    s["status"]["state"].as_str().unwrap_or("-"),
                    s["managed_by"].as_str().unwrap_or("local"),
                );
            }
        }
        WebSiteAction::Show { id } => {
            let s = backend.site(&id)?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        WebSiteAction::Add(args) => {
            let targets: Vec<Target> = match (&args.app, args.port) {
                _ if !args.to.is_empty() => args
                    .to
                    .iter()
                    .map(|address| Target::Address {
                        address: address.clone(),
                    })
                    .collect(),
                (Some(app), Some(port)) => vec![Target::App {
                    app: app.clone(),
                    port,
                }],
                _ => anyhow::bail!("{}", t(Msg::WebSiteTargetRequired)),
            };
            let first = args.names[0]
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let site = Site {
                id: args.id.clone().unwrap_or(first),
                server_names: args.names.clone(),
                managed_by: None,
                disabled: false,
                upstream: Upstream {
                    servers: targets
                        .into_iter()
                        .map(|target| UpstreamServer {
                            target,
                            weight: 1,
                            backup: false,
                            max_fails: 0,
                            fail_timeout_secs: 0,
                            down: false,
                        })
                        .collect(),
                    balance: match args.balance {
                        WebBalanceArg::RoundRobin => Balance::RoundRobin,
                        WebBalanceArg::LeastConn => Balance::LeastConn,
                        WebBalanceArg::IpHash => Balance::IpHash,
                    },
                    health_check: HealthCheck {
                        kind: match args.health {
                            WebHealthArg::Off => HealthKind::Off,
                            WebHealthArg::Tcp => HealthKind::Tcp,
                            WebHealthArg::Http => HealthKind::Http,
                        },
                        path: args.health_path.clone(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                tls: Tls {
                    mode: match args.tls {
                        WebTlsArg::None => TlsMode::None,
                        WebTlsArg::Letsencrypt => TlsMode::Acme,
                    },
                    redirect_http: true,
                    hsts: false,
                    http2: true,
                    ..Default::default()
                },
                proxy: Proxy {
                    websocket: !args.no_websocket,
                    client_max_body_size: args.max_body.clone().unwrap_or_default(),
                    ..Default::default()
                },
                real_ip: if args.cloudflare {
                    RealIp::Cloudflare
                } else {
                    RealIp::Off
                },
                extra_server: String::new(),
                extra_location: String::new(),
                raw_config: None,
                logs: Default::default(),
            };
            let id = site.id.clone();
            let view = match backend {
                WebBackend::Daemon(d) => d.web(
                    "PUT",
                    &format!("/v1/webserver/sites/{id}"),
                    Some(serde_json::to_value(&site)?),
                )?,
                WebBackend::Local(w) => serde_json::to_value(w.upsert_site(site)?)?,
            };
            let state = view["status"]["state"].as_str().unwrap_or("-").to_string();
            println!("{}", tf2(Msg::WebSiteSaved, &id, &state));
            let message = view["status"]["message"].as_str().unwrap_or_default();
            if !message.is_empty() {
                println!("{message}");
            }
        }
        WebSiteAction::Remove { id } => {
            let removed = match backend {
                WebBackend::Daemon(d) => {
                    d.web("DELETE", &format!("/v1/webserver/sites/{id}"), None)?["removed"]
                        .as_bool()
                        .unwrap_or(false)
                }
                WebBackend::Local(w) => w.remove_site(&id)?,
            };
            if !removed {
                anyhow::bail!(tf(Msg::WebSiteNotFound, &id));
            }
            println!("{}", tf(Msg::WebSiteRemoved, &id));
        }
        WebSiteAction::Renew { id } => {
            let view = match backend {
                WebBackend::Daemon(d) => {
                    d.web("POST", &format!("/v1/webserver/sites/{id}/renew"), None)?
                }
                WebBackend::Local(w) => serde_json::to_value(w.renew(&id)?)?,
            };
            let tls = &view["status"]["tls"];
            println!(
                "{} {}",
                tls["state"].as_str().unwrap_or("-"),
                tls["last_error"].as_str().unwrap_or_default()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AppAction, Cli, Command, InstallMethodArg, Lang, MethodPlan, docs_url, i18n, method_choice,
        method_label, plan_install_method, port_label, resource_shortages,
    };
    use asc_daemon::daemon::docker::{PortProtocol, PublishedPort};
    use asc_daemon::daemon::monitor::system::{
        CpuMetrics, DiskMetrics, MemoryMetrics, SystemMetrics,
    };
    use asc_daemon::daemon::pkg;
    use clap::Parser;

    fn detected(kind: pkg::InstallMethod, file: &str) -> pkg::DetectedMethod {
        pkg::DetectedMethod {
            kind,
            files: vec![file.to_string()],
            items: Vec::new(),
        }
    }

    fn kinds(plan: &MethodPlan) -> Vec<pkg::InstallMethod> {
        match plan {
            MethodPlan::Keep => Vec::new(),
            MethodPlan::Auto(method) => vec![method.kind],
            MethodPlan::Ask(methods) => methods.iter().map(|m| m.kind).collect(),
        }
    }

    #[test]
    fn install_method_plan_keeps_a_lone_manifest_and_nothing_found() {
        use pkg::InstallMethod::*;
        assert!(matches!(plan_install_method(Vec::new()), MethodPlan::Keep));
        let plan = plan_install_method(vec![detected(AscManifest, "asc.yaml")]);
        assert!(matches!(plan, MethodPlan::Keep));
        let plan = plan_install_method(vec![detected(AscStack, "asc.stack.yaml")]);
        assert!(matches!(plan, MethodPlan::Keep));
    }

    #[test]
    fn install_method_plan_takes_a_single_foreign_method() {
        use pkg::InstallMethod::*;
        let plan = plan_install_method(vec![detected(DockerCompose, "compose.yml")]);
        assert!(matches!(plan, MethodPlan::Auto(_)));
        assert_eq!(kinds(&plan), [DockerCompose]);
    }

    #[test]
    fn install_method_plan_asks_with_the_own_manifest_first() {
        use pkg::InstallMethod::*;
        // Detection order, as `pkg::detect` reports it: stack, manifest,
        // compose, Dockerfile — the stack collapses into the asc.yaml the
        // install would actually read.
        let plan = plan_install_method(vec![
            detected(AscStack, "asc.stack.yaml"),
            detected(AscManifest, "asc.yaml"),
            detected(DockerCompose, "compose.yml"),
            detected(Dockerfile, "Dockerfile"),
        ]);
        assert!(matches!(plan, MethodPlan::Ask(_)));
        assert_eq!(kinds(&plan), [AscManifest, DockerCompose, Dockerfile]);

        let plan = plan_install_method(vec![
            detected(DockerCompose, "compose.yml"),
            detected(Dockerfile, "Dockerfile"),
        ]);
        assert_eq!(kinds(&plan), [DockerCompose, Dockerfile]);
    }

    #[test]
    fn install_method_rows_and_choices() {
        use pkg::InstallMethod::*;
        i18n::set_lang(Lang::En);
        let mut compose = detected(DockerCompose, "deploy/compose.yml");
        compose.items = vec!["web".into(), "db".into()];
        assert_eq!(
            method_label(&compose),
            "docker compose — deploy/compose.yml (web, db)"
        );
        assert_eq!(
            method_label(&detected(Dockerfile, "docker/Dockerfile")),
            "Dockerfile — docker/Dockerfile"
        );
        assert_eq!(
            method_label(&detected(AscManifest, "asc.yaml")),
            "its own asc.yaml"
        );
        assert_eq!(method_choice(&detected(AscManifest, "asc.yaml")), None);
        assert_eq!(method_choice(&detected(AscStack, "asc.stack.yaml")), None);
        assert_eq!(method_choice(&compose), Some(DockerCompose));
    }

    #[test]
    fn both_upgrade_commands_accept_the_same_options() {
        for command in [vec!["asc", "upgrade"], vec!["asc", "app", "upgrade"]] {
            let parse = |args: &[&str]| {
                let cli = Cli::try_parse_from(command.iter().chain(args).copied()).unwrap();
                match cli.command {
                    Some(
                        Command::Upgrade(args)
                        | Command::App {
                            action: AppAction::Upgrade(args),
                        },
                    ) => args.plan(),
                    _ => panic!("expected an upgrade"),
                }
            };
            let (spec, target, mode) = parse(&["demo@v1"]).unwrap();
            assert_eq!(spec, "demo@v1");
            assert_eq!(target, pkg::UpgradeRef::Spec);
            assert_eq!(mode, pkg::UpgradeMode::Full);
            let (_, target, mode) = parse(&[
                "demo",
                "--branch",
                "develop",
                "--service",
                "frontend",
                "--service",
                "backend",
            ])
            .unwrap();
            assert_eq!(target, pkg::UpgradeRef::Branch("develop".into()));
            assert_eq!(
                mode,
                pkg::UpgradeMode::Services(vec!["frontend".into(), "backend".into()])
            );
            let (_, target, mode) = parse(&["demo", "--pull-only", "--branch", "develop"]).unwrap();
            assert_eq!(target, pkg::UpgradeRef::Branch("develop".into()));
            assert_eq!(mode, pkg::UpgradeMode::PullOnly);
            assert!(parse(&["demo@v1", "--branch", "develop"]).is_err());
            assert!(
                Cli::try_parse_from(command.iter().copied().chain([
                    "demo",
                    "--pull-only",
                    "--service",
                    "frontend"
                ]))
                .is_err()
            );
        }
    }

    #[test]
    fn install_method_accepts_docker_compose() {
        let parsed = Cli::try_parse_from([
            "asc",
            "install",
            "git@github.com:owner/repo.git",
            "--method",
            "docker-compose",
            "--name",
            "x",
        ])
        .expect("`--method docker-compose` parses");
        let Some(Command::Install { method, name, .. }) = parsed.command else {
            panic!("expected `asc install`");
        };
        assert_eq!(method, Some(InstallMethodArg::DockerCompose));
        assert_eq!(name.as_deref(), Some("x"));
        assert_eq!(
            pkg::InstallMethod::from(InstallMethodArg::DockerCompose),
            pkg::InstallMethod::DockerCompose
        );

        // `asc app install` carries the same flag.
        let parsed = Cli::try_parse_from([
            "asc",
            "app",
            "install",
            "https://github.com/owner/repo",
            "--method",
            "docker-compose",
        ])
        .expect("`asc app install --method docker-compose` parses");
        let Some(Command::App {
            action: AppAction::Install { method, .. },
        }) = parsed.command
        else {
            panic!("expected `asc app install`");
        };
        assert_eq!(method, Some(InstallMethodArg::DockerCompose));

        assert_eq!(
            pkg::InstallMethod::from(InstallMethodArg::Dockerfile),
            pkg::InstallMethod::Dockerfile
        );
        assert!(
            Cli::try_parse_from(["asc", "install", "git@h:o/r", "--method", "helm"]).is_err(),
            "detected-only kinds are not accepted"
        );
    }

    #[test]
    fn port_label_renders_transport_docker_style() {
        let direct = |protocol| port_label(PublishedPort::direct(27015, protocol));
        assert_eq!(direct(PortProtocol::Tcp), "27015/tcp");
        assert_eq!(direct(PortProtocol::Udp), "27015/udp");
        // `both` shares the same port across transports.
        assert_eq!(direct(PortProtocol::Both), "27015/tcp+udp");
    }

    #[test]
    fn help_urls_use_the_canonical_docs_domain_for_both_languages() {
        i18n::set_lang(Lang::En);
        assert_eq!(
            docs_url(&["asc".into(), "install".into()]),
            "https://docs.adminservice.cloud/commands/install"
        );

        i18n::set_lang(Lang::Ru);
        assert_eq!(
            docs_url(&[
                "asc".into(),
                "backup".into(),
                "storage".into(),
                "add".into()
            ]),
            "https://docs.adminservice.cloud/ru/commands/backup#storage-add"
        );
    }

    #[test]
    fn port_label_shows_the_mapping_only_when_the_sides_differ() {
        let remapped = PublishedPort {
            host: 8080,
            container: 3000,
            protocol: PortProtocol::Tcp,
        };
        assert_eq!(port_label(remapped), "8080->3000/tcp");
        // Same number on both sides stays a bare port — the overwhelming
        // majority of packages, and `8080->8080/tcp` reads as noise.
        assert_eq!(
            port_label(PublishedPort {
                host: 8080,
                container: 8080,
                protocol: PortProtocol::Tcp,
            }),
            "8080/tcp"
        );
    }

    #[test]
    fn shortages_cover_ram_cpu_and_the_apps_filesystem() {
        let req: asc_daemon::daemon::pkg::manifest::Requirements =
            serde_yaml::from_str("{ ram: 4G, disk: 80G, cpu: 4 }").unwrap();
        let metrics = SystemMetrics {
            timestamp: 0,
            cpu: CpuMetrics {
                usage_percent: None,
                cores: 2,
                load1: 0.0,
                load5: 0.0,
                load15: 0.0,
            },
            memory: MemoryMetrics {
                total: 8 << 30,
                used: 7 << 30,
                available: 1 << 30,
                swap_total: 0,
                swap_used: 0,
            },
            disks: vec![
                DiskMetrics {
                    mount: "/".into(),
                    filesystem: "ext4".into(),
                    total: 100 << 30,
                    used: 50 << 30,
                    available: 50 << 30,
                },
                DiskMetrics {
                    mount: "/asc".into(),
                    filesystem: "ext4".into(),
                    total: 200 << 30,
                    used: 100 << 30,
                    available: 100 << 30,
                },
            ],
            network: vec![],
            disk_io: vec![],
            gpus: vec![],
            temperatures: vec![],
            fans: vec![],
            uptime_secs: 0,
        };
        // RAM 4G > 1G free and CPU 4 > 2 cores are short; the disk check
        // uses the longest matching mount (/asc, 100G free) — enough for 80G.
        let short = resource_shortages(&req, &metrics, std::path::Path::new("/asc/apps/cs2"));
        assert_eq!(short.len(), 2, "got: {short:?}");
        assert!(short[0].starts_with("RAM"), "got: {short:?}");
        assert!(short[1].starts_with("CPU"), "got: {short:?}");

        // The same app on the root filesystem (50G free) is short on disk.
        let short = resource_shortages(&req, &metrics, std::path::Path::new("/opt/apps/cs2"));
        assert!(
            short.iter().any(|s| s.starts_with("disk")),
            "got: {short:?}"
        );
    }
}
