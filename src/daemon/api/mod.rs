//! Daemon API: gRPC (tonic; wire-compatible with the platform's
//! ConnectRPC clients) and REST (JSON) served **together on one listener**,
//! both calling the same service layer and sharing bearer-token auth.
//!
//! Remote access goes through the platform tunnel; locally the API listens
//! on localhost only (config `[api] listen`).

mod backups;
pub mod console;
mod fail2ban;
mod firewall;
mod grpc;
mod grpc_backups;
mod local;
pub mod proto;
mod rest;
mod rest_backups;
pub mod tls;
pub mod tokens;
pub mod uds;
mod webserver;
mod wireguard;
mod ws;

use std::future::Future;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use tracing::{debug, info, warn};

use crate::daemon::apps::compose_services as apps_services;
use crate::daemon::apps::meta::AppMeta;
use crate::daemon::apps::{AppManager, AppStatus, Outcome, RuntimeState, UserContext};
use crate::daemon::config::Config;
use crate::daemon::docker;
use crate::daemon::files;
use crate::daemon::i18n::{Msg, t, tf};
use crate::daemon::monitor::Monitor;
use crate::daemon::pkg;
use crate::daemon::progress;
use crate::daemon::users;

use console::ConsoleTokens;
use tokens::TokenStore;

/// Optional features this daemon build supports, reported by `GetStatus`
/// so a caller can gate UI on what actually works instead of
/// discovering it by hitting `UNIMPLEMENTED`. Append a value here in the same
/// change that ships the matching capability; never remove or rename a value
/// once released — older platform builds may still be checking for it.
pub const CAPABILITIES: &[&str] = &[
    "sources",
    "credentials",
    "ssh-credentials",
    "console.exec",
    "app.stats",
    "app.ports",
    "app.uptime",
    "users",
    "docker.containers",
    "docker.stats",
    "ports.listening",
    "docker.inventory",
    "docker.prune",
    "app.clone",
    "docker.control",
    "backups",
    "schedules",
    "processes",
    "app.repull",
    "app.repull.stream",
    "webserver",
    "webserver.logs",
    "api.certificate",
    "api.proxy",
    // GetMonitorSettings/SetMonitorSettings.
    "monitor.settings",
    // closing an install/upgrade/repull stream cancels the work.
    "app.install.cancel",
    // asc.settings.yaml `setup:`, InstallAppRequest.defer_start,
    // InspectPackageResponse.settings_json.
    "app.setup",
    // ListAppVersionsResponse.branches, UpgradeAppRequest.branch/tag.
    "app.upgrade.ref",
    // MonitorService.GetHardwareInfo, GET /v1/hardware.
    "hardware",
    // SystemMetrics.temperatures / fans.
    "sensors",
    // the reserved `$gpus` app setting.
    "app-gpus",
    // FirewallService (nftables, automatic rollback), RAW mode.
    "firewall",
    "firewall.raw",
    // Fail2banService.
    "fail2ban",
    // WireguardService.
    "wireguard",
    // UpgradeApp of a docker compose app: in place, while it runs — no
    // StopApp first.
    "app.upgrade.compose",
    // RebuildApp/RebuildAppStream, POST /v1/apps/{id}/rebuild.
    "app.rebuild",
    // ListAppServices, ControlAppService, Get/SetAppServiceSettings,
    // App.compose_services, GetAppLogsRequest.service,
    // IssueConsoleTokenRequest.service.
    "app.services",
    // DockerService.GetContainerLogs / IssueContainerConsoleToken: logs and
    // console of any container, including ones ASC does not own.
    "docker.console",
];

/// The full capability list for this host, including "app.compose" when the
/// `docker compose` plugin is actually available — unlike every
/// other entry in [`CAPABILITIES`], that one depends on a runtime probe, not
/// just the daemon build, so it cannot live in the static list itself.
pub fn capabilities(docker: &crate::daemon::config::DockerConfig) -> Vec<&'static str> {
    let mut caps = CAPABILITIES.to_vec();
    if crate::daemon::compose::available(docker) {
        caps.push("app.compose");
    }
    caps
}

/// Shared state behind both transports.
pub struct ApiState {
    pub config: Config,
    pub manager: AppManager,
    pub console_tokens: ConsoleTokens,
    /// Shared attach sessions: one source per app, many console clients.
    pub attach_hub: crate::daemon::console::hub::AttachHub,
    /// System metrics ring buffer, filled by the daemon's sampler task.
    pub monitor: Arc<Monitor>,
    /// The bearer tokens this daemon accepts: the long-lived primary and the
    /// short-lived access tokens minted from it.
    pub tokens: TokenStore,
    /// The node's web server and its sites.
    pub webserver: Arc<crate::daemon::webserver::WebServer>,
    /// The node's firewall.
    pub firewall: Arc<crate::daemon::firewall::Firewall>,
    /// The node's fail2ban.
    pub fail2ban: Arc<crate::daemon::fail2ban::Fail2ban>,
    /// The node's WireGuard tunnels.
    pub wireguard: Arc<crate::daemon::wireguard::Wireguard>,
    /// The certificate the TLS listener serves, swappable at runtime.
    /// Empty while the API is plain.
    pub api_tls: tls::Live,
}

/// Apps-wide disk report (`asc disk` with no app): what each app occupies,
/// against the capacity of the filesystem the app store lives on.
pub struct DiskSummary {
    /// `None` when the filesystem cannot be queried (statvfs failure).
    pub fs_total: Option<u64>,
    /// Largest first.
    pub apps: Vec<AppDiskRow>,
}

pub struct AppDiskRow {
    pub id: String,
    /// The name shown to the user: their custom name, else the package title.
    pub name: String,
    pub owner: String,
    pub bytes: u64,
}

pub struct AppPortsRow {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub ports: Vec<crate::daemon::docker::PublishedPort>,
}

/// Milliseconds between the two readings a CPU percentage is derived from.
/// The same window `AppManager::stats_for` uses, so `asc docker stats` and
/// `asc stats` are directly comparable.
const STATS_SAMPLE_MILLIS: u64 = 500;

/// One container of [`ApiState::list_containers`], with the ASC app it
/// belongs to resolved (if any).
pub struct ContainerRow {
    pub info: docker::ContainerInfo,
    /// Id of the installed app whose runtime is this container.
    pub app_id: Option<String>,
    /// That app's stable uuid; absent for apps installed by an older version.
    pub app_uuid: Option<String>,
}

/// One container's live resource usage — see
/// [`ApiState::list_container_stats`].
pub struct ContainerStatsRow {
    pub id: String,
    /// Percent of one host CPU; can exceed 100 on a multi-core host.
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    /// `None` when the container has no memory limit — the common case, and
    /// why a caller must not render it as 0.
    pub memory_limit_bytes: Option<u64>,
    pub net_rx_bytes: Option<u64>,
    pub net_tx_bytes: Option<u64>,
    pub block_read_bytes: Option<u64>,
    pub block_write_bytes: Option<u64>,
}

/// One counter reading of a container, or `None` with a warning logged.
///
/// A container that vanished mid-sample, or an Engine hiccup on one
/// container out of fifty, must not fail the whole listing: the row is
/// simply dropped further up.
fn usage_or_warn(
    cfg: &crate::daemon::config::DockerConfig,
    id: &str,
) -> Option<docker::ContainerUsage> {
    match docker::stats_usage(cfg, id) {
        Ok(usage) => usage,
        Err(err) => {
            warn!(container = %id, error = %format!("{err:#}"), "cannot query container stats");
            None
        }
    }
}

/// Live usage of `targets` (container ids or names): two readings around
/// one shared sleep, exactly as `AppManager::stats_for` does it — every
/// container's first counter, one sleep, every second counter — so the
/// window is ~500 ms in total, not per container. Shared by the host-wide
/// `list_container_stats` and a compose app's own `list_app_services`. A
/// container that stops or disappears between the readings is left out.
fn sample_container_stats(
    cfg: &crate::daemon::config::DockerConfig,
    targets: Vec<String>,
) -> Vec<ContainerStatsRow> {
    if targets.is_empty() {
        return Vec::new();
    }
    let first: Vec<Option<docker::ContainerUsage>> =
        targets.iter().map(|id| usage_or_warn(cfg, id)).collect();
    let started = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(STATS_SAMPLE_MILLIS));
    let elapsed_micros = started.elapsed().as_micros() as u64;

    let mut rows = Vec::with_capacity(targets.len());
    for (id, first) in targets.into_iter().zip(first) {
        let (Some(first), Some(second)) = (first, usage_or_warn(cfg, &id)) else {
            // The container stopped or was removed between the two
            // readings — an ordinary race, not a failed call. Leave it out
            // rather than reporting zeroes.
            continue;
        };
        rows.push(ContainerStatsRow {
            id,
            cpu_percent: cpu_percent_between(&first, &second, elapsed_micros),
            memory_bytes: second.memory_bytes,
            memory_limit_bytes: second.memory_limit_bytes,
            net_rx_bytes: second.net_rx_bytes,
            net_tx_bytes: second.net_tx_bytes,
            block_read_bytes: second.disk_read_bytes,
            block_write_bytes: second.disk_write_bytes,
        });
    }
    rows
}

/// CPU percentage from two cumulative readings over a wall-clock interval —
/// the same arithmetic `apps::cpu_percent` does for apps.
fn cpu_percent_between(
    first: &docker::ContainerUsage,
    second: &docker::ContainerUsage,
    elapsed_micros: u64,
) -> f64 {
    if elapsed_micros == 0 {
        return 0.0;
    }
    let delta = second.cpu_time_micros.saturating_sub(first.cpu_time_micros);
    delta as f64 / elapsed_micros as f64 * 100.0
}

// ── Host inventory & cleanup ──────────────────────────────

/// One row of [`ApiState::list_images`].
pub struct DockerImageRow {
    pub id: String,
    pub tags: Vec<String>,
    pub size_bytes: u64,
    pub created: i64,
    pub labels: std::collections::HashMap<String, String>,
    pub dangling: bool,
    /// An installed app (running or not) still runs this image.
    pub asc_protected: bool,
    /// Set together with `asc_protected`: which app, for the UI to explain
    /// the lock without a separate lookup.
    pub protected_reason: Option<String>,
}

/// One row of [`ApiState::list_volumes`].
pub struct DockerVolumeRow {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub created_at: Option<i64>,
    pub labels: std::collections::HashMap<String, String>,
    pub ref_count: Option<i32>,
    pub size_bytes: Option<u64>,
    pub asc_protected: bool,
    pub protected_reason: Option<String>,
}

/// One row of [`ApiState::list_networks`]. Inventory-only — see
/// [`ApiState::prune_docker`] for why networks are never a prune target.
pub struct DockerNetworkRow {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub created: Option<i64>,
    pub labels: std::collections::HashMap<String, String>,
}

/// One `docker system df` category.
#[derive(Default)]
pub struct DiskUsageGroupRow {
    pub active_count: i64,
    pub total_count: i64,
    pub size_bytes: u64,
    pub reclaimable_bytes: u64,
}

impl From<docker::DiskUsageGroup> for DiskUsageGroupRow {
    fn from(group: docker::DiskUsageGroup) -> Self {
        Self {
            active_count: group.active_count,
            total_count: group.total_count,
            size_bytes: group.size_bytes,
            reclaimable_bytes: group.reclaimable_bytes,
        }
    }
}

/// Result of [`ApiState::docker_disk_usage`].
pub struct DockerDiskUsageRow {
    pub images: DiskUsageGroupRow,
    pub containers: DiskUsageGroupRow,
    pub volumes: DiskUsageGroupRow,
    pub build_cache: DiskUsageGroupRow,
}

/// A [`ApiState::prune_docker`] target — mirrors the proto enum without the
/// `UNSPECIFIED` variant, which the gRPC/REST layers reject before this ever
/// sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneTarget {
    Images,
    Volumes,
    BuildCache,
}

/// What [`ApiState::control_container`] does — mirrors the proto
/// enum without its `UNSPECIFIED` variant, which the transports reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
    Pause,
    Unpause,
    Remove,
}

impl ContainerAction {
    /// REST spelling: `start`, `stop`, `restart`, `pause`, `unpause`, `remove`.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            "pause" => Some(Self::Pause),
            "unpause" => Some(Self::Unpause),
            "remove" => Some(Self::Remove),
            _ => None,
        }
    }

    /// Whether a container in Engine state `state` is something this action
    /// applies to. Only consulted for a compose-project target: a stack is a
    /// mixed bag (one service exited, the rest running), and "stop the stack"
    /// must not fail on the service that is already stopped. A single named
    /// container always goes to the Engine as asked, so its own answer (e.g.
    /// "container is not paused") reaches the caller unchanged.
    fn applies_to(self, state: &str) -> bool {
        match self {
            Self::Start => !matches!(state, "running" | "paused" | "restarting"),
            Self::Stop => matches!(state, "running" | "paused" | "restarting"),
            Self::Pause => state == "running",
            Self::Unpause => state == "paused",
            Self::Restart | Self::Remove => true,
        }
    }

    /// Start-like actions walk a stack oldest-first (compose created its
    /// dependencies before their dependants), stop-like ones newest-first —
    /// the closest a caller without the compose file gets to `depends_on`.
    fn oldest_first(self) -> bool {
        matches!(self, Self::Start | Self::Unpause | Self::Restart)
    }
}

/// Which containers [`ApiState::control_container`] acts on.
#[derive(Debug, Clone)]
pub enum ContainerTarget {
    /// One container, by full id, unambiguous id prefix, or name.
    Container(String),
    /// Every container carrying `com.docker.compose.project=<name>`.
    ComposeProject(String),
}

/// Refusal of [`ApiState::control_container`]: the container is the runtime
/// of an installed ASC app. Starting or stopping it behind [`AppManager`]'s
/// back would desync the app's desired state — the next daemon restart would
/// "undo" the operator's action, which reads as a bug. The app's own
/// start/stop/restart/remove is the way to act on it.
#[derive(Debug)]
pub struct ContainerOwnedByApp {
    pub container: String,
    pub app_id: String,
}

impl std::fmt::Display for ContainerOwnedByApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "container '{}' belongs to the ASC app '{}': control it through the app instead",
            self.container, self.app_id
        )
    }
}

impl std::error::Error for ContainerOwnedByApp {}

fn display_name(info: &docker::ContainerInfo) -> &str {
    info.names.first().map(String::as_str).unwrap_or(&info.id)
}

/// The containers [`ApiState::control_container`] acts on, in the order it
/// acts on them. A single container is matched by exact id, exact name, or
/// an id prefix that picks exactly one container (`docker`'s own rule); a
/// compose project keeps only the containers `action` applies to (see
/// [`ContainerAction::applies_to`]) and is ordered by creation time.
fn select_control_targets<'a>(
    containers: &'a [docker::ContainerInfo],
    target: &ContainerTarget,
    action: ContainerAction,
) -> Result<Vec<&'a docker::ContainerInfo>> {
    match target {
        ContainerTarget::Container(wanted) => {
            let wanted = wanted.trim().trim_start_matches('/');
            if wanted.is_empty() {
                anyhow::bail!("unsupported container reference: empty");
            }
            if let Some(exact) = containers
                .iter()
                .find(|c| c.id == wanted || c.names.iter().any(|n| n == wanted))
            {
                return Ok(vec![exact]);
            }
            let by_prefix: Vec<_> = containers
                .iter()
                .filter(|c| c.id.starts_with(wanted))
                .collect();
            match by_prefix.len() {
                1 => Ok(by_prefix),
                0 => anyhow::bail!("container '{wanted}' not found"),
                _ => {
                    anyhow::bail!("unsupported container reference '{wanted}': ambiguous id prefix")
                }
            }
        }
        ContainerTarget::ComposeProject(project) => {
            let mut members: Vec<_> = containers
                .iter()
                .filter(|c| c.compose_project.as_deref() == Some(project.as_str()))
                .collect();
            if members.is_empty() {
                anyhow::bail!("compose project '{project}' not found");
            }
            members.retain(|c| action.applies_to(&c.state));
            members.sort_by_key(|c| c.created);
            if !action.oldest_first() {
                members.reverse();
            }
            Ok(members)
        }
    }
}

/// One item [`ApiState::prune_docker`] considered but did not remove.
pub struct PruneSkipRow {
    pub name: String,
    pub reason: String,
}

/// Result of [`ApiState::prune_docker`], real run or dry run alike.
pub struct PruneDockerRow {
    pub removed: Vec<String>,
    pub reclaimed_bytes: u64,
    pub skipped: Vec<PruneSkipRow>,
}

/// Images and named volumes that [`ApiState::list_images`]/
/// [`ApiState::list_volumes`]/[`ApiState::prune_docker`] must never remove:
/// every installed app's currently effective image, and every
/// named volume its settings declare — regardless of whether the app is
/// running. Protection matches on the exact reference string the app's
/// manifest names (what [`docker::create`] actually passed to the Engine),
/// which is why it can never diverge from what was actually run.
struct DockerProtection {
    /// image reference -> reason.
    images: std::collections::HashMap<String, String>,
    /// volume name -> reason.
    volumes: std::collections::HashMap<String, String>,
}

impl DockerProtection {
    fn scan(state: &ApiState, ctx: &UserContext) -> Result<Self> {
        let mut images = std::collections::HashMap::new();
        let mut volumes = std::collections::HashMap::new();
        for meta in state.manager.visible(ctx)? {
            let app_dir = state.manager.store().app_dir(&meta.id)?;
            let footprint = pkg::docker_footprint(&state.config, &meta, &app_dir);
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
        Ok(Self { images, volumes })
    }

    fn image_reason(&self, tags: &[String], id: &str) -> Option<&str> {
        tags.iter()
            .find_map(|tag| self.images.get(tag))
            .or_else(|| self.images.get(id))
            .map(String::as_str)
    }

    fn volume_reason(&self, name: &str) -> Option<&str> {
        self.volumes.get(name).map(String::as_str)
    }
}

/// First 12 characters of an image id, its `sha256:` prefix stripped — the
/// same abbreviation `docker images` shows.
fn short_image_id(id: &str) -> String {
    id.trim_start_matches("sha256:").chars().take(12).collect()
}

/// [`ApiState::prune_docker`]'s `PruneTarget::Images` branch.
fn prune_images(
    state: &ApiState,
    ctx: &UserContext,
    dry_run: bool,
    dangling_only: bool,
) -> Result<PruneDockerRow> {
    let images = docker::list_images(&state.config.docker)?;
    let protection = DockerProtection::scan(state, ctx)?;
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut reclaimed_bytes = 0u64;
    for image in images {
        if dangling_only && !image.dangling {
            continue;
        }
        let label = image
            .tags
            .first()
            .cloned()
            .unwrap_or_else(|| short_image_id(&image.id));
        if let Some(reason) = protection.image_reason(&image.tags, &image.id) {
            skipped.push(PruneSkipRow {
                name: label,
                reason: reason.to_string(),
            });
            continue;
        }
        if dry_run {
            removed.push(label);
            reclaimed_bytes += image.size;
            continue;
        }
        match docker::remove_image(&state.config.docker, &image.id) {
            Ok(()) => {
                removed.push(label);
                reclaimed_bytes += image.size;
            }
            Err(err) => skipped.push(PruneSkipRow {
                name: label,
                reason: format!("{err:#}"),
            }),
        }
    }
    Ok(PruneDockerRow {
        removed,
        reclaimed_bytes,
        skipped,
    })
}

/// [`ApiState::prune_docker`]'s `PruneTarget::Volumes` branch.
fn prune_volumes(state: &ApiState, ctx: &UserContext, dry_run: bool) -> Result<PruneDockerRow> {
    let volumes = docker::list_volumes(&state.config.docker)?;
    let protection = DockerProtection::scan(state, ctx)?;
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut reclaimed_bytes = 0u64;
    for volume in volumes {
        if let Some(reason) = protection.volume_reason(&volume.name) {
            skipped.push(PruneSkipRow {
                name: volume.name,
                reason: reason.to_string(),
            });
            continue;
        }
        let size = volume.size_bytes.unwrap_or(0);
        if dry_run {
            removed.push(volume.name);
            reclaimed_bytes += size;
            continue;
        }
        match docker::remove_volume(&state.config.docker, &volume.name) {
            Ok(()) => {
                removed.push(volume.name);
                reclaimed_bytes += size;
            }
            Err(err) => skipped.push(PruneSkipRow {
                name: volume.name,
                reason: format!("{err:#}"),
            }),
        }
    }
    Ok(PruneDockerRow {
        removed,
        reclaimed_bytes,
        skipped,
    })
}

/// [`ApiState::prune_docker`]'s `PruneTarget::BuildCache` branch. No ASC
/// ownership applies here (see the module doc on [`docker::prune_build_cache`]),
/// so a dry run just reports what is not currently in use, and a real run is
/// the Engine's own bulk prune rather than a per-record loop.
fn prune_build_cache_target(state: &ApiState, dry_run: bool) -> Result<PruneDockerRow> {
    if !dry_run {
        let (removed, reclaimed_bytes) = docker::prune_build_cache(&state.config.docker)?;
        return Ok(PruneDockerRow {
            removed,
            reclaimed_bytes,
            skipped: Vec::new(),
        });
    }
    let entries = docker::build_cache_entries(&state.config.docker)?;
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut reclaimed_bytes = 0u64;
    for entry in entries {
        if entry.in_use {
            skipped.push(PruneSkipRow {
                name: entry.id,
                reason: t(Msg::DockerBuildCacheInUse).to_string(),
            });
            continue;
        }
        reclaimed_bytes += entry.size_bytes;
        removed.push(entry.id);
    }
    Ok(PruneDockerRow {
        removed,
        reclaimed_bytes,
        skipped,
    })
}

/// One row of [`ApiState::list_processes`]: the `/proc` reading
/// plus what only Docker and the app store can say about it.
pub struct ProcessRow {
    pub info: crate::daemon::monitor::processes::ProcessInfo,
    pub container_name: Option<String>,
    pub app_id: Option<String>,
    pub app_uuid: Option<String>,
}

/// [`ApiState::list_processes`]'s result: the rows plus host totals.
pub struct ProcessListRow {
    pub processes: Vec<ProcessRow>,
    pub memory_total_bytes: u64,
    pub cpu_count: u32,
}

/// A container as [`ApiState::list_processes`] attributes it.
struct ProcessContainer {
    name: String,
    app_id: Option<String>,
    app_uuid: Option<String>,
}

/// One row of [`ApiState::listening_ports`]: a real host socket,
/// or a declared-but-unbound port of a stopped app.
pub struct ListeningPortRow {
    pub port: u16,
    /// "tcp" or "udp".
    pub protocol: &'static str,
    pub address: String,
    /// "ipv4" or "ipv6".
    pub family: &'static str,
    pub pid: Option<u32>,
    pub process: Option<String>,
    pub command: Option<String>,
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub app_id: Option<String>,
    pub app_uuid: Option<String>,
    /// Declared by an installed app's settings but nothing is bound right
    /// now — the app is stopped. Never set together with a container or pid.
    pub declared_only: bool,
    /// This daemon's own API listener ([api] listen / acme_http_listen).
    pub is_daemon: bool,
}

/// Port number out of a `"host:port"` or `"[host]:port"` listen address —
/// the shape every `[api]` listen field uses. `None` for a malformed value,
/// which simply means nothing in the response gets flagged `is_daemon`.
fn listen_port(address: &str) -> Option<u16> {
    address.rsplit_once(':')?.1.parse().ok()
}

/// `(container id, first name, owning app id, owning app uuid)`.
type ContainerPortOwner = (String, String, Option<String>, Option<String>);

/// One container's published ports, keyed by `(host_port, transport)` — the
/// same shape docker port cross-referencing needs, built once per
/// [`ApiState::listening_ports`] call rather than per socket.
struct ContainerPortIndex {
    /// (port, "tcp"|"udp") -> (container id, first name, owning app).
    by_port: std::collections::HashMap<(u16, &'static str), ContainerPortOwner>,
}

impl ContainerPortIndex {
    /// `owners` is container name -> (app id, app uuid), the same map
    /// [`ApiState::container_owners`] builds for [`ApiState::list_containers`] —
    /// `docker::ContainerInfo` itself carries no app identity, only names.
    fn build(
        containers: &[docker::ContainerInfo],
        owners: &std::collections::HashMap<String, (String, Option<String>)>,
    ) -> Self {
        let mut by_port = std::collections::HashMap::new();
        for container in containers {
            let name = container
                .names
                .first()
                .cloned()
                .unwrap_or_else(|| container.id.clone());
            let owner = container
                .names
                .iter()
                .find_map(|n| owners.get(n.as_str()))
                .cloned();
            let (app_id, app_uuid) = match owner {
                Some((app_id, app_uuid)) => (Some(app_id), app_uuid),
                None => (None, None),
            };
            for port in &container.ports {
                let Some(public) = port.public else { continue };
                let transport: &'static str = if port.protocol == "udp" { "udp" } else { "tcp" };
                by_port.entry((public, transport)).or_insert_with(|| {
                    (
                        container.id.clone(),
                        name.clone(),
                        app_id.clone(),
                        app_uuid.clone(),
                    )
                });
            }
        }
        Self { by_port }
    }

    fn lookup(&self, port: u16, protocol: &'static str) -> Option<&ContainerPortOwner> {
        self.by_port.get(&(port, protocol))
    }
}

/// One event of [`ApiState::install_stream`]: a progress line, or the
/// terminal result — the same `Result` the unary [`ApiState::install`]
/// returns.
pub enum InstallStreamEvent {
    Line(String),
    Done(Result<pkg::InstallOutcome>),
}

/// One event of [`ApiState::upgrade_stream`]: a progress line, or the
/// terminal result — the same `Result` the unary [`ApiState::upgrade`]
/// returns.
pub enum UpgradeStreamEvent {
    Line(String),
    Done(Result<pkg::UpgradeOutcome>),
}

/// One event of [`ApiState::clone_app_stream`]: a progress line, or the
/// terminal result — the same `Result` the unary [`ApiState::clone_app`]
/// returns (the clone's meta and the bytes copied). Boxed: `AppMeta` is
/// large enough on its own to make `Line(String)` the small variant
/// (clippy::large_enum_variant), and this event is created once per stream.
/// One event of [`ApiState::repull_stream`]: a progress line of the
/// image pull, or the terminal result — the same `Result` the unary
/// [`ApiState::repull_app`] returns (the outcome and whether the app was
/// restarted onto the new image).
pub enum RepullStreamEvent {
    Line(String),
    Done(Result<(pkg::image::RepullOutcome, bool)>),
}

/// One event of [`ApiState::rebuild_stream`]: a progress line, or the
/// terminal result — the same `Result` the unary [`ApiState::rebuild`]
/// returns.
pub enum RebuildStreamEvent {
    Line(String),
    Done(Result<pkg::RebuildOutcome>),
}

pub enum CloneStreamEvent {
    Line(String),
    Done(Box<Result<(AppMeta, u64)>>),
}

/// Send one progress line from the worker that produced it, whichever
/// context that worker happens to be in.
///
/// The install/upgrade worker is a `spawn_blocking` thread, where
/// `blocking_send` is the right call: a stream that outruns its reader
/// waits for it instead of losing progress. Part of that progress, though,
/// is reported from inside [`crate::daemon::docker::block_on`]'s
/// current-thread runtime — an image pull or a BuildKit build reports layer
/// by layer from within the async stream, on this very thread — and
/// `blocking_send` panics outright when called from a runtime thread. That
/// panic took the worker, its sender and the whole stream with it, leaving
/// the platform to report "the daemon closed the install stream without a
/// result" for every install that had to pull an image the node did not
/// have yet. Inside a runtime the send therefore degrades to `try_send`,
/// which drops a line only when the reader is already a full channel
/// behind — exactly what the reporter's best-effort contract allows.
fn send_progress_line<T>(tx: &tokio::sync::mpsc::Sender<T>, line: T) {
    if tokio::runtime::Handle::try_current().is_ok() {
        let _ = tx.try_send(line);
    } else {
        let _ = tx.blocking_send(line);
    }
}

/// Run an install/upgrade worker body, turning a panic into an ordinary
/// failed outcome.
///
/// The terminal event is the stream's contract: the caller waits for a
/// result or an error, and a panicking `spawn_blocking` task delivers
/// neither — it drops its sender and the stream simply ends. The daemon
/// survives such a panic either way (it never reaches the runtime's own
/// threads), so the only thing lost is the reason, which is exactly what
/// the caller needs.
fn catching_panics<T>(operation: &str, body: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(outcome) => outcome,
        Err(panic) => {
            let reason = panic_message(panic);
            // The panic hook has already logged the payload and its
            // location; this records which operation died with it.
            warn!(operation, reason, "worker panicked");
            Err(anyhow::anyhow!("{operation} panicked: {reason}"))
        }
    }
}

/// The message carried by a caught panic (`panic!("…")`, `expect`, a failed
/// assertion), or a placeholder for a payload that is not a string.
fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Context of bearer-token (TCP) calls: full visibility — the platform
/// performs its own per-user permission checks before reaching the daemon.
/// Per-user API tokens are a follow-up (see docs/api.md). The unix-socket
/// listener builds a real per-user context from SO_PEERCRED instead
/// (see [`uds`]).
fn api_context() -> UserContext {
    UserContext {
        uid: 0,
        name: "api".into(),
        is_root: true,
    }
}

impl ApiState {
    pub fn new(config: Config, token: String) -> Arc<Self> {
        let monitor = Monitor::new(&config.monitor);
        let webserver = Arc::new(crate::daemon::webserver::WebServer::new(&config));
        Arc::new(Self {
            manager: AppManager::new(&config),
            config,
            console_tokens: ConsoleTokens::default(),
            attach_hub: Default::default(),
            monitor,
            tokens: TokenStore::new(token),
            webserver,
            firewall: Arc::new(crate::daemon::firewall::Firewall::new()),
            fail2ban: Arc::new(crate::daemon::fail2ban::Fail2ban::new()),
            wireguard: Arc::new(crate::daemon::wireguard::Wireguard::new()),
            api_tls: tls::Live::default(),
        })
    }

    // ── Service layer: blocking app operations moved off the async runtime ──

    async fn blocking<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&ApiState) -> Result<T> + Send + 'static,
    {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || f(&state))
            .await
            .context("api worker task panicked")?
    }

    /// Map of container name -> (app id, app uuid) for every installed
    /// docker app the caller can see.
    ///
    /// Built from each app's own `AppMeta.runtime`, never by looking for an
    /// `asc-` prefix on the container name: that prefix is a naming
    /// convention the daemon happens to use, not a claim of ownership, and
    /// an operator is free to name a hand-made container the same way.
    fn container_owners(
        &self,
        ctx: &UserContext,
    ) -> Result<std::collections::HashMap<String, (String, Option<String>)>> {
        let mut owners = std::collections::HashMap::new();
        for meta in self.manager.visible(ctx)? {
            if let crate::daemon::apps::meta::Runtime::Docker { container, .. } = &meta.runtime {
                owners.insert(container.clone(), (meta.id.clone(), meta.uuid.clone()));
            }
        }
        Ok(owners)
    }

    /// Map of compose project name -> (app id, app uuid) for every installed
    /// compose app the caller can see — the counterpart of
    /// [`Self::container_owners`] for apps that have no single container.
    fn compose_owners(
        &self,
        ctx: &UserContext,
    ) -> Result<std::collections::HashMap<String, (String, Option<String>)>> {
        let mut owners = std::collections::HashMap::new();
        for meta in self.manager.visible(ctx)? {
            if let crate::daemon::apps::meta::Runtime::Compose { project, .. } = &meta.runtime {
                owners.insert(project.clone(), (meta.id.clone(), meta.uuid.clone()));
            }
        }
        Ok(owners)
    }

    pub async fn status(self: &Arc<Self>, ctx: UserContext) -> Result<(usize, usize)> {
        self.blocking(move |s| {
            let apps = s.manager.list(&ctx)?;
            let running = apps
                .iter()
                .filter(|a| a.state == crate::daemon::apps::RuntimeState::Running)
                .count();
            Ok((running, apps.len()))
        })
        .await
    }

    // ── Local database (see docs/english/app-management.md) ──

    /// The app index this daemon keeps, for root only: it covers every app
    /// on the node, whoever owns them.
    fn db_index(&self, ctx: &UserContext) -> Result<Arc<crate::daemon::apps::index::AppIndex>> {
        use crate::daemon::apps::index::DbError;
        if !ctx.is_root {
            return Err(anyhow::Error::new(DbError::RootOnly));
        }
        self.manager
            .store()
            .index()
            .ok_or_else(|| anyhow::Error::new(DbError::Disabled))
    }

    pub async fn db_status(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<crate::daemon::apps::index::IndexStatus> {
        self.blocking(move |s| s.db_index(&ctx)?.status()).await
    }

    pub async fn db_verify(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<crate::daemon::apps::index::VerifyReport> {
        self.blocking(move |s| s.db_index(&ctx)?.verify()).await
    }

    pub async fn db_rebuild(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<crate::daemon::apps::index::RebuildReport> {
        self.blocking(move |s| s.db_index(&ctx)?.rebuild()).await
    }

    pub async fn list_apps(self: &Arc<Self>, ctx: UserContext) -> Result<Vec<AppStatus>> {
        self.blocking(move |s| s.manager.list(&ctx)).await
    }

    pub async fn get_app(self: &Arc<Self>, ctx: UserContext, id: String) -> Result<AppStatus> {
        self.blocking(move |s| s.manager.status(&ctx, &id)).await
    }

    pub async fn app_disk(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<(AppMeta, crate::daemon::apps::disk::DiskUsage)> {
        self.blocking(move |s| {
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let usage = crate::daemon::apps::disk::usage(&s.config, s.manager.store(), &meta)?;
            Ok((meta, usage))
        })
        .await
    }

    /// Image freshness of a Docker app: reference, version, local
    /// vs registry digest, and whether the container runs the local image.
    /// `Ok(None)` for other runtimes.
    pub async fn app_image(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        check_remote: bool,
    ) -> Result<Option<pkg::image::ImageStatus>> {
        self.blocking(move |s| {
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let dir = s.manager.store().app_dir(&meta.id)?;
            pkg::image::status(&s.config, &meta, &dir, check_remote)
        })
        .await
    }

    /// Re-pull a Docker app's `latest` image and, when the pull
    /// brought a new image and the app is running, restart it — the restart
    /// recreates the container onto the new image through the settings-drift
    /// check. A stopped app picks the image up on its next start. Returns
    /// the pull outcome and whether the app was restarted.
    pub async fn repull_app(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<(pkg::image::RepullOutcome, bool)> {
        self.blocking(move |s| s.repull_one(&ctx, &id, None)).await
    }

    /// Shared by [`Self::repull_app`] and [`Self::repull_stream`].
    fn repull_one(
        &self,
        ctx: &UserContext,
        id: &str,
        report: Option<&dyn progress::InstallReporter>,
    ) -> Result<(pkg::image::RepullOutcome, bool)> {
        let meta = self.manager.get_authorized(ctx, id)?;
        let dir = self.manager.store().app_dir(&meta.id)?;
        let outcome = pkg::image::repull(&self.config, &meta, &dir, report)?;
        let running = self.manager.status(ctx, &meta.id)?.state == RuntimeState::Running;
        let restarted = outcome.changed && running;
        if restarted {
            if let Some(report) = report {
                report.line(&format!("restarting '{}' onto the new image", meta.id));
            }
            self.manager.restart(ctx, &meta.id, false)?;
        }
        info!(app = %meta.id, image = %outcome.image, changed = outcome.changed, restarted, "app image re-pulled");
        Ok((outcome, restarted))
    }

    /// Streamed sibling of [`Self::repull_app`], built exactly like
    /// [`Self::upgrade_stream`]: the pull's progress lines, then the result.
    /// A disconnect cancels the pull, like an install's.
    pub fn repull_stream(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> tokio::sync::mpsc::Receiver<RepullStreamEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        struct ChannelReporter(tokio::sync::mpsc::Sender<RepullStreamEvent>);
        impl progress::InstallReporter for ChannelReporter {
            fn line(&self, text: &str) {
                send_progress_line(&self.0, RepullStreamEvent::Line(text.to_string()));
            }

            // the gRPC stream holding the receiver was dropped —
            // the caller cancelled (or went away); stop at the next checkpoint.
            fn cancelled(&self) -> bool {
                self.0.is_closed()
            }
        }

        let state = Arc::clone(self);
        let result_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let reporter = ChannelReporter(tx);
            let outcome =
                catching_panics("repull", || state.repull_one(&ctx, &id, Some(&reporter)));
            let _ = result_tx.blocking_send(RepullStreamEvent::Done(outcome));
        });
        rx
    }

    /// Space taken by every app the caller may see, largest first, with the
    /// capacity of the filesystem holding the app store. The sizes
    /// are the cheap directory walk `asc stats` uses — no image or volume
    /// breakdown, no Docker queries.
    pub async fn disk_summary(self: &Arc<Self>, ctx: UserContext) -> Result<DiskSummary> {
        use crate::daemon::apps::disk;
        use crate::daemon::monitor::system;

        self.blocking(move |s| {
            let mut apps: Vec<AppDiskRow> = s
                .manager
                .list(&ctx)?
                .into_iter()
                .map(|app| AppDiskRow {
                    bytes: s
                        .manager
                        .store()
                        .app_dir(&app.meta.id)
                        .map(|dir| disk::cached_dir_size(&dir))
                        .unwrap_or(0),
                    id: app.meta.id,
                    name: app.meta.custom_name.unwrap_or(app.meta.name),
                    owner: app.meta.owner.name,
                })
                .collect();
            apps.sort_by_key(|row| std::cmp::Reverse(row.bytes));
            Ok(DiskSummary {
                fs_total: system::filesystem_total(s.manager.store().root()),
                apps,
            })
        })
        .await
    }

    /// The ports one app publishes, resolved from its settings —
    /// so a stopped app reports what it will bind on the next start.
    pub async fn app_ports(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<(AppMeta, Vec<crate::daemon::docker::PublishedPort>)> {
        self.blocking(move |s| {
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let ports = crate::daemon::apps::ports::published(&s.config, s.manager.store(), &meta)?;
            Ok((meta, ports))
        })
        .await
    }

    /// The same, for every app the caller may see. An app whose manifest
    /// cannot be read reports no ports rather than failing the report.
    pub async fn ports_summary(self: &Arc<Self>, ctx: UserContext) -> Result<Vec<AppPortsRow>> {
        self.blocking(move |s| {
            Ok(s.manager
                .list(&ctx)?
                .into_iter()
                .map(|app| AppPortsRow {
                    ports: crate::daemon::apps::ports::published(
                        &s.config,
                        s.manager.store(),
                        &app.meta,
                    )
                    .unwrap_or_default(),
                    id: app.meta.id,
                    name: app.meta.custom_name.unwrap_or(app.meta.name),
                    owner: app.meta.owner.name,
                })
                .collect())
        })
        .await
    }

    /// Resource consumption of the caller's apps. Blocks for the sampling
    /// interval (~500 ms, two readings apart) on a worker thread.
    pub async fn stats(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<Vec<crate::daemon::apps::AppStats>> {
        self.blocking(move |s| s.manager.stats(&ctx)).await
    }

    /// Resource consumption of `ids` only; empty means every app
    /// the caller can see. See `AppManager::stats_for` for why the filter
    /// happens before sampling.
    pub async fn stats_for(
        self: &Arc<Self>,
        ctx: UserContext,
        ids: Vec<String>,
    ) -> Result<Vec<crate::daemon::apps::AppStats>> {
        self.blocking(move |s| s.manager.stats_for(&ctx, &ids))
            .await
    }

    /// Upgrade an app the caller owns: `spec` is its id or custom
    /// name, optionally `@version`. Cloning happens with the daemon's own git
    /// credentials, like an install over this API.
    pub async fn upgrade(
        self: &Arc<Self>,
        ctx: UserContext,
        spec: String,
        target: pkg::UpgradeRef,
    ) -> Result<pkg::UpgradeOutcome> {
        self.upgrade_scoped(ctx, spec, target, pkg::UpgradeMode::Full)
            .await
    }

    /// Keep the requested scope across the blocking worker boundary.
    pub async fn upgrade_scoped(
        self: &Arc<Self>,
        ctx: UserContext,
        spec: String,
        target: pkg::UpgradeRef,
        mode: pkg::UpgradeMode,
    ) -> Result<pkg::UpgradeOutcome> {
        self.blocking(move |s| pkg::upgrade_scoped(&s.config, &ctx, &spec, &target, &mode, None))
            .await
    }

    /// Streamed sibling of [`Self::upgrade`]: progress lines arrive as
    /// [`UpgradeStreamEvent::Line`] as they happen, ending in one
    /// [`UpgradeStreamEvent::Done`] with the same result `upgrade` would
    /// have returned. Mirrors [`Self::install_stream`] exactly — dropping
    /// the receiver cancels the upgrade at its next checkpoint.
    pub fn upgrade_stream(
        self: &Arc<Self>,
        ctx: UserContext,
        spec: String,
        target: pkg::UpgradeRef,
    ) -> tokio::sync::mpsc::Receiver<UpgradeStreamEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        struct ChannelReporter(tokio::sync::mpsc::Sender<UpgradeStreamEvent>);
        impl progress::InstallReporter for ChannelReporter {
            fn line(&self, text: &str) {
                send_progress_line(&self.0, UpgradeStreamEvent::Line(text.to_string()));
            }

            // the gRPC stream holding the receiver was dropped —
            // the caller cancelled (or went away); stop at the next checkpoint.
            fn cancelled(&self) -> bool {
                self.0.is_closed()
            }
        }

        let state = Arc::clone(self);
        let result_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let reporter = ChannelReporter(tx);
            let outcome = catching_panics("upgrade", || {
                pkg::upgrade_to(&state.config, &ctx, &spec, &target, Some(&reporter))
            });
            // The terminal event, unlike a progress line, is never sent
            // from inside a runtime and must never be dropped: a full
            // channel means a slow reader, not a lost result.
            let _ = result_tx.blocking_send(UpgradeStreamEvent::Done(outcome));
        });
        rx
    }

    /// Rebuild an app the caller owns without changing its version — see
    /// [`pkg::rebuild`]. Fetching uses the daemon's git credentials, like an
    /// upgrade over this API.
    pub async fn rebuild(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        service: Option<String>,
        pull_source: bool,
    ) -> Result<pkg::RebuildOutcome> {
        self.blocking(move |s| {
            pkg::rebuild(&s.config, &ctx, &id, service.as_deref(), pull_source, None)
        })
        .await
    }

    /// Streamed sibling of [`Self::rebuild`], built exactly like
    /// [`Self::upgrade_stream`]: git, pull and build output as
    /// [`RebuildStreamEvent::Line`], ending in one [`RebuildStreamEvent::Done`].
    /// Dropping the receiver cancels the rebuild at its next checkpoint.
    pub fn rebuild_stream(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        service: Option<String>,
        pull_source: bool,
    ) -> tokio::sync::mpsc::Receiver<RebuildStreamEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        struct ChannelReporter(tokio::sync::mpsc::Sender<RebuildStreamEvent>);
        impl progress::InstallReporter for ChannelReporter {
            fn line(&self, text: &str) {
                send_progress_line(&self.0, RebuildStreamEvent::Line(text.to_string()));
            }

            // the stream holding the receiver was dropped — the caller
            // cancelled (or went away); stop at the next checkpoint.
            fn cancelled(&self) -> bool {
                self.0.is_closed()
            }
        }

        let state = Arc::clone(self);
        let result_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let reporter = ChannelReporter(tx);
            let outcome = catching_panics("rebuild", || {
                pkg::rebuild(
                    &state.config,
                    &ctx,
                    &id,
                    service.as_deref(),
                    pull_source,
                    Some(&reporter),
                )
            });
            // See upgrade_stream: the terminal event is never dropped.
            let _ = result_tx.blocking_send(RebuildStreamEvent::Done(outcome));
        });
        rx
    }

    /// Shared by [`Self::clone_app`]/[`Self::clone_app_stream`]: resolves
    /// `reference` the caller owns and clones it under the next free
    /// `<id>-N`, reporting the same `(copied, total)`
    /// progress `pkg::clone_app` does. Returns the clone's meta and the
    /// final bytes copied.
    fn clone_one(
        &self,
        ctx: &UserContext,
        reference: &str,
        name: Option<&str>,
        mut on_progress: impl FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(AppMeta, u64)> {
        let source = self.manager.get_authorized(ctx, reference)?;
        let mut copied_bytes = 0u64;
        let meta = pkg::clone_app_cancellable(
            &self.config,
            ctx,
            self.manager.store(),
            &source,
            name,
            |copied, total| {
                copied_bytes = copied;
                on_progress(copied, total);
            },
            cancelled,
        )?;
        Ok((meta, copied_bytes))
    }

    /// Clone an app the caller owns into a new instance
    /// under the next free `<id>-N`, always stopped regardless of the
    /// source's state. `reference` is the source's id or custom name.
    pub async fn clone_app(
        self: &Arc<Self>,
        ctx: UserContext,
        reference: String,
        name: Option<String>,
    ) -> Result<(AppMeta, u64)> {
        self.blocking(move |s| s.clone_one(&ctx, &reference, name.as_deref(), |_, _| {}, &|| false))
            .await
    }

    /// Streamed sibling of [`Self::clone_app`]: progress lines arrive as
    /// [`CloneStreamEvent::Line`] (one per whole percentage point of the
    /// directory copy, so a source with many small files does not flood the
    /// stream), ending in one [`CloneStreamEvent::Done`] with the same
    /// result `clone_app` would have returned. Mirrors
    /// [`Self::install_stream`]/[`Self::upgrade_stream`] exactly — dropping
    /// the receiver cancels the clone between copied files.
    pub fn clone_app_stream(
        self: &Arc<Self>,
        ctx: UserContext,
        reference: String,
        name: Option<String>,
    ) -> tokio::sync::mpsc::Receiver<CloneStreamEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let state = Arc::clone(self);
        let result_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut last_percent: i64 = -1;
            let outcome = catching_panics("clone", || {
                state.clone_one(
                    &ctx,
                    &reference,
                    name.as_deref(),
                    |copied, total| {
                        let percent: i64 = if total == 0 {
                            100
                        } else {
                            ((copied as u128 * 100 / total as u128) as i64).min(100)
                        };
                        if percent != last_percent {
                            last_percent = percent;
                            send_progress_line(
                                &tx,
                                CloneStreamEvent::Line(format!(
                                    "Copying {} / {}",
                                    indicatif::HumanBytes(copied),
                                    indicatif::HumanBytes(total)
                                )),
                            );
                        }
                    },
                    &|| result_tx.is_closed(),
                )
            });
            // The terminal event, unlike a progress line, is never sent from
            // inside a runtime and must never be dropped: a full channel
            // means a slow reader, not a lost result.
            let _ = result_tx.blocking_send(CloneStreamEvent::Done(Box::new(outcome)));
        });
        rx
    }

    /// A repository's tags, newest first, and which one `InstallApp`/
    /// `UpgradeApp` would pick with no version given — one `git ls-remote`
    /// round trip, no clone (DMN-0XX). Feeds a version picker for both the
    /// install wizard (before the app exists) and the upgrade dropdown (an
    /// already-installed app, resolved to a git URL by the caller).
    pub async fn list_app_versions(
        self: &Arc<Self>,
        ctx: UserContext,
        git_url: String,
    ) -> Result<pkg::gitref::RemoteRefs> {
        self.blocking(move |_s| pkg::gitref::ls_remote(&git_url, &ctx))
            .await
    }

    /// What a package repository ships — one app or a stack of them, with
    /// the stack's apps and their declared requirements, the
    /// license an install would ask consent for and whether this host can
    /// cover the requirements right now. A sparse, blobless
    /// snapshot into a temporary directory that is thrown away again: only
    /// the manifests and the license are downloaded, nothing is installed.
    /// The install dialog calls it before the one real install.
    pub async fn inspect_package(
        self: &Arc<Self>,
        ctx: UserContext,
        git_url: String,
        branch: Option<String>,
        tag: Option<String>,
        path: Option<String>,
    ) -> Result<pkg::PackageInfo> {
        self.blocking(move |s| {
            let git_ref = match (branch.as_deref(), tag.as_deref()) {
                (Some(b), None) => Some(pkg::GitRef::Branch(b)),
                (None, Some(t)) => Some(pkg::GitRef::Tag(t)),
                (None, None) => None,
                (Some(_), Some(_)) => anyhow::bail!("pass either branch or tag, not both"),
            };
            pkg::inspect_git(
                &git_url,
                git_ref,
                path.as_deref(),
                &ctx,
                &s.config.daemon.apps_dir,
            )
        })
        .await
    }

    /// Install from a registry spec or directly from a git URL (mirrors the
    /// CLI's dispatch). Without `license_ack` a repository shipping a
    /// LICENSE returns the typed [`pkg::LicenseRequired`] error — REST
    /// serializes it structurally (`license_required`) so the CLI over the
    /// unix socket can render its own consent prompt and retry; the gRPC
    /// layer (`api::grpc::install_app`/`install_app_stream`) catches
    /// the same error and turns it into a normal `InstallAppResponse` with
    /// `license_required` set, so the platform UI gets the same fields
    /// without it ever reaching a gRPC error status. Without `force`, a host
    /// that cannot currently cover the package's requirements or runtime
    /// quota is caught the same way — [`pkg::RequirementsNotMet`],
    /// surfaced as `requirements_not_met` rather than `license_required`.
    #[allow(clippy::too_many_arguments)]
    pub async fn install(
        self: &Arc<Self>,
        ctx: UserContext,
        spec: String,
        source: Option<String>,
        name: Option<String>,
        branch: Option<String>,
        tag: Option<String>,
        path: Option<String>,
        stack_app: Option<String>,
        license_ack: bool,
        image_choice: Option<crate::daemon::apps::ImageSource>,
        force: bool,
        install_method: Option<pkg::InstallMethod>,
    ) -> Result<pkg::InstallOutcome> {
        self.blocking(move |s| {
            if pkg::is_git_url(&spec) {
                if source.is_some() {
                    anyhow::bail!("--source has no effect on a direct repository install");
                }
                let git_ref = match (branch.as_deref(), tag.as_deref()) {
                    (Some(b), None) => Some(pkg::GitRef::Branch(b)),
                    (None, Some(t)) => Some(pkg::GitRef::Tag(t)),
                    (None, None) => None,
                    (Some(_), Some(_)) => anyhow::bail!("pass either branch or tag, not both"),
                };
                return pkg::install_from_git(
                    &s.config,
                    &ctx,
                    &spec,
                    git_ref,
                    path.as_deref(),
                    stack_app.as_deref(),
                    name.as_deref(),
                    license_ack,
                    image_choice,
                    force,
                    install_method,
                    None,
                );
            }
            if branch.is_some() || tag.is_some() || path.is_some() || stack_app.is_some() {
                anyhow::bail!(
                    "branch, tag, path and stack_app are only used for a direct repository install (a registry spec carries the version as '@version' and a stack app as '<stack>/<app>')"
                );
            }
            if install_method.is_some() {
                anyhow::bail!(
                    "install_method is only used for a direct repository install — a registry package is always its own asc.yaml/asc.stack.yaml"
                );
            }
            pkg::install(
                &s.config,
                &ctx,
                &spec,
                source.as_deref(),
                name.as_deref(),
                license_ack,
                image_choice,
                force,
                None,
            )
        })
        .await
    }

    /// Streamed sibling of [`Self::install`]: the same install,
    /// but progress lines arrive as [`InstallStreamEvent::Line`] as they
    /// happen, ending in one [`InstallStreamEvent::Done`] with the same
    /// result `install` would have returned. Dropping the receiver cancels
    /// the install: the platform's "cancel task" closes this
    /// stream, and the work stops at its next checkpoint — the clone is
    /// killed, a pull or build abandoned, and the half-made app directory
    /// removed. Once the container exists the install finishes regardless.
    #[allow(clippy::too_many_arguments)]
    pub fn install_stream(
        self: &Arc<Self>,
        ctx: UserContext,
        spec: String,
        source: Option<String>,
        name: Option<String>,
        branch: Option<String>,
        tag: Option<String>,
        path: Option<String>,
        stack_app: Option<String>,
        license_ack: bool,
        image_choice: Option<crate::daemon::apps::ImageSource>,
        force: bool,
        install_method: Option<pkg::InstallMethod>,
    ) -> tokio::sync::mpsc::Receiver<InstallStreamEvent> {
        // A line per subscriber's outstanding capacity: git/docker can emit
        // many lines quickly, and blocking the install itself on a slow
        // reader would defeat the point of streaming rather than waiting.
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        struct ChannelReporter(tokio::sync::mpsc::Sender<InstallStreamEvent>);
        impl progress::InstallReporter for ChannelReporter {
            fn line(&self, text: &str) {
                // Best effort: a full or closed channel (a caller that
                // stopped reading) must not slow down or panic the install
                // that is still running.
                send_progress_line(&self.0, InstallStreamEvent::Line(text.to_string()));
            }

            // the gRPC stream holding the receiver was dropped —
            // the caller cancelled (or went away); stop at the next checkpoint.
            fn cancelled(&self) -> bool {
                self.0.is_closed()
            }
        }

        let state = Arc::clone(self);
        let result_tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let reporter = ChannelReporter(tx);
            let outcome = catching_panics("install", move || {
                if pkg::is_git_url(&spec) {
                    if source.is_some() {
                        anyhow::bail!("--source has no effect on a direct repository install");
                    }
                    let git_ref = match (branch.as_deref(), tag.as_deref()) {
                        (Some(b), None) => Some(pkg::GitRef::Branch(b)),
                        (None, Some(t)) => Some(pkg::GitRef::Tag(t)),
                        (None, None) => None,
                        (Some(_), Some(_)) => anyhow::bail!("pass either branch or tag, not both"),
                    };
                    return pkg::install_from_git(
                        &state.config,
                        &ctx,
                        &spec,
                        git_ref,
                        path.as_deref(),
                        stack_app.as_deref(),
                        name.as_deref(),
                        license_ack,
                        image_choice,
                        force,
                        install_method,
                        Some(&reporter),
                    );
                }
                if branch.is_some() || tag.is_some() || path.is_some() || stack_app.is_some() {
                    anyhow::bail!(
                        "branch, tag, path and stack_app are only used for a direct repository install (a registry spec carries the version as '@version' and a stack app as '<stack>/<app>')"
                    );
                }
                if install_method.is_some() {
                    anyhow::bail!(
                        "install_method is only used for a direct repository install — a registry package is always its own asc.yaml/asc.stack.yaml"
                    );
                }
                pkg::install(
                    &state.config,
                    &ctx,
                    &spec,
                    source.as_deref(),
                    name.as_deref(),
                    license_ack,
                    image_choice,
                    force,
                    Some(&reporter),
                )
            });
            // See upgrade_stream: the terminal event is always sent from
            // the blocking worker itself and always waits for the reader.
            let _ = result_tx.blocking_send(InstallStreamEvent::Done(outcome));
        });
        rx
    }

    pub async fn rename(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        name: String,
    ) -> Result<AppStatus> {
        self.blocking(move |s| s.manager.rename(&ctx, &id, &name))
            .await
    }

    pub async fn start(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        force: bool,
    ) -> Result<Outcome> {
        self.blocking(move |s| s.manager.start(&ctx, &id, force))
            .await
    }

    pub async fn stop(self: &Arc<Self>, ctx: UserContext, id: String) -> Result<Outcome> {
        self.blocking(move |s| s.manager.stop(&ctx, &id)).await
    }

    pub async fn kill(self: &Arc<Self>, ctx: UserContext, id: String) -> Result<Outcome> {
        self.blocking(move |s| s.manager.kill(&ctx, &id)).await
    }

    pub async fn restart(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        force: bool,
    ) -> Result<()> {
        self.blocking(move |s| s.manager.restart(&ctx, &id, force))
            .await
    }

    /// The app's log tail — or, with `service`, one service of a docker
    /// compose app (`INVALID_ARGUMENT` for any other kind).
    pub async fn logs(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        tail: usize,
        timestamps: bool,
        service: Option<String>,
    ) -> Result<String> {
        self.blocking(move |s| match &service {
            Some(service) => s.manager.service_logs(&ctx, &id, service, tail, timestamps),
            None => s.manager.logs(&ctx, &id, tail, timestamps),
        })
        .await
    }

    /// Every service of a docker compose app (or just `only`), each with
    /// its first replica's live usage when `with_stats` — one shared
    /// sampling window over this app's running containers only. No root
    /// requirement: the caller owns the app (unlike `list_container_stats`,
    /// which covers the whole host).
    pub async fn list_app_services(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        only: Option<String>,
        with_stats: bool,
    ) -> Result<Vec<(apps_services::ServiceInfo, Option<ContainerStatsRow>)>> {
        self.blocking(move |s| {
            let (_, services) = s.manager.services(&ctx, &id, only.as_deref())?;
            let mut stats = if with_stats {
                let targets: Vec<String> = services
                    .iter()
                    .filter(|svc| svc.state == "running" && !svc.container_id.is_empty())
                    .map(|svc| svc.container_id.clone())
                    .collect();
                sample_container_stats(&s.config.docker, targets)
            } else {
                Vec::new()
            };
            Ok(services
                .into_iter()
                .map(|svc| {
                    let row = stats
                        .iter()
                        .position(|row| row.id == svc.container_id)
                        .map(|at| stats.swap_remove(at));
                    (svc, row)
                })
                .collect())
        })
        .await
    }

    /// Start, stop, restart or kill one service of a docker compose app.
    pub async fn control_app_service(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        service: String,
        action: apps_services::ServiceAction,
    ) -> Result<apps_services::ServiceInfo> {
        self.blocking(move |s| s.manager.control_service(&ctx, &id, &service, action))
            .await
    }

    /// One service's overrides and effective settings.
    pub async fn app_service_settings(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        service: String,
    ) -> Result<apps_services::ServiceSettings> {
        self.blocking(move |s| s.manager.service_settings(&ctx, &id, &service))
            .await
    }

    /// Replace one service's overrides; `apply` recreates a running service.
    pub async fn set_app_service_settings(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        service: String,
        overrides: crate::daemon::apps::compose_override::ServiceOverride,
        apply: bool,
    ) -> Result<apps_services::SettingsWrite> {
        self.blocking(move |s| {
            s.manager
                .set_service_settings(&ctx, &id, &service, overrides, apply)
        })
        .await
    }

    pub async fn remove(self: &Arc<Self>, ctx: UserContext, id: String) -> Result<()> {
        self.blocking(move |s| s.manager.remove(&ctx, &id)).await
    }

    /// Create a backup through the daemon's local, peer-authenticated API.
    /// The local MCP transport deliberately uses only the built-in storage:
    /// user-specific storage credentials belong to the caller's home and are
    /// not available to a system daemon without weakening that boundary.
    pub async fn create_backup(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<crate::daemon::backup::BackupInfo> {
        self.blocking(move |s| {
            use crate::daemon::backup::{self, storage};
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let storages =
                storage::StorageList::load_with(crate::daemon::pkg::sources::Scope::System)?;
            backup::create_backup(
                &s.config,
                s.manager.store(),
                &meta,
                &storages,
                storage::LOCAL_NAME,
                None,
            )
        })
        .await
    }

    pub async fn list_backups(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<Vec<String>> {
        self.blocking(move |s| {
            use crate::daemon::backup::{self, storage};
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let storages =
                storage::StorageList::load_with(crate::daemon::pkg::sources::Scope::System)?;
            Ok(
                backup::list_backups(&s.config, &storages, storage::LOCAL_NAME, &meta.id)?
                    .into_iter()
                    .map(|o| o.name)
                    .collect(),
            )
        })
        .await
    }

    pub async fn restore_backup(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        backup_name: String,
    ) -> Result<()> {
        self.blocking(move |s| {
            use crate::daemon::backup::{self, storage};
            let status = s.manager.status(&ctx, &id)?;
            if status.state == crate::daemon::apps::RuntimeState::Running {
                anyhow::bail!(
                    "app '{}' must be stopped before restoring a backup",
                    status.meta.id
                );
            }
            let storages =
                storage::StorageList::load_with(crate::daemon::pkg::sources::Scope::System)?;
            backup::restore_backup(
                &s.config,
                s.manager.store(),
                &status.meta,
                &storages,
                storage::LOCAL_NAME,
                &backup_name,
            )
        })
        .await
    }

    pub async fn prune_backups(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        keep: u32,
    ) -> Result<Vec<String>> {
        self.blocking(move |s| {
            use crate::daemon::backup::{self, storage};
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let storages =
                storage::StorageList::load_with(crate::daemon::pkg::sources::Scope::System)?;
            let store = backup::resolve_storage(&s.config, &storages, storage::LOCAL_NAME)?;
            backup::prune(store.as_ref(), &meta.id, keep)
        })
        .await
    }

    /// An app's settings schema and the values chosen so far: what
    /// an editor running outside the daemon — the CLI of a user who cannot
    /// read the system app tree — needs to render the same menu it renders
    /// in-process. `None` for an app whose package defines no settings.
    pub async fn app_settings(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
    ) -> Result<(
        Option<pkg::settings::SettingsFile>,
        pkg::settings::SettingValues,
    )> {
        self.blocking(move |s| {
            let (file, mut values, _) = s.settings_of(&ctx, &id)?;
            if let Some(file) = &file {
                values.merge_defaults(&file.settings);
            }
            Ok((file, values))
        })
        .await
    }

    /// Replace an app's chosen values, validated against its own schema.
    /// The runtime picks them up on the next (re)start, exactly as it does
    /// after an in-process edit. Returns whether the app is currently
    /// running with a live configuration that would now drift from these
    /// values — the caller (`SetAppSettings`) surfaces this as
    /// "restart required"; a stopped app always answers `false`, since its
    /// values simply apply cleanly on the next start.
    pub async fn set_app_settings(
        self: &Arc<Self>,
        ctx: UserContext,
        id: String,
        values: pkg::settings::SettingValues,
    ) -> Result<bool> {
        self.blocking(move |s| {
            let (file, _, config_dir) = s.settings_of(&ctx, &id)?;
            let defs = file.as_ref().map(|f| f.settings.as_slice()).unwrap_or(&[]);
            values.validate_against(defs)?;
            // GPUs: only a Docker container can be handed a card,
            // and every address must resolve to a card this host can attach
            // — refuse here, while the caller is still looking at the form,
            // rather than at the next start.
            let gpus = values.gpus()?;
            if !gpus.is_empty() {
                let meta = s.manager.get_authorized(&ctx, &id)?;
                if !matches!(
                    meta.runtime,
                    crate::daemon::apps::meta::Runtime::Docker { .. }
                ) {
                    anyhow::bail!("GPUs can only be attached to Docker apps");
                }
                pkg::gpus::grant_for(&gpus)?;
            }
            std::fs::create_dir_all(&config_dir)
                .with_context(|| format!("cannot create directory {}", config_dir.display()))?;
            values.save(&config_dir)?;
            let status = s.manager.status(&ctx, &id)?;
            if status.state != RuntimeState::Running {
                return Ok(false);
            }
            let app_dir = s.manager.store().app_dir(&status.meta.id)?;
            crate::daemon::pkg::refresh::would_require_restart(&s.config, &status.meta, &app_dir)
        })
        .await
    }

    /// `(schema, current values, config dir)` of an app the caller may
    /// manage — the shared half of the two settings operations.
    fn settings_of(
        &self,
        ctx: &UserContext,
        id: &str,
    ) -> Result<(
        Option<pkg::settings::SettingsFile>,
        pkg::settings::SettingValues,
        std::path::PathBuf,
    )> {
        use pkg::settings::{SettingValues, locate_installed};
        let meta = self.manager.get_authorized(ctx, id)?;
        let app_dir = self.manager.store().app_dir(&meta.id)?;
        let config_dir = crate::daemon::apps::layout::settings_dir(&app_dir);
        let values = SettingValues::load(&config_dir)?;
        // A compose app declares no settings at all — an empty
        // schema, not an error, same as a manifest with no `settings:`.
        if matches!(
            meta.runtime,
            crate::daemon::apps::meta::Runtime::Compose { .. }
        ) {
            return Ok((None, values, config_dir));
        }
        let (manifest_dir, _) = locate_installed(&self.config, &meta, &app_dir)?;
        let (_, file) = pkg::dockerfile::resolve_installed(&meta, &manifest_dir)?;
        Ok((file, values, config_dir))
    }

    /// Issue a one-time console token after verifying the app exists — and,
    /// with `service`, that it is a docker compose app with that service.
    /// A service session can be a log stream or a shell, never an attach;
    /// a shell on a compose app needs a service, since the project has no
    /// single container.
    pub async fn issue_console_token(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: String,
        session: console::SessionType,
        command: Vec<String>,
        service: Option<String>,
    ) -> Result<(String, i64)> {
        let (id, wanted) = (app_id.clone(), service.clone());
        // Existence + authorization check first: no tokens for unknown apps.
        self.blocking(move |s| {
            let meta = s.manager.get_authorized(&ctx, &id)?;
            let dir = s.manager.store().app_dir(&meta.id)?;
            let compose = matches!(
                meta.runtime,
                crate::daemon::apps::meta::Runtime::Compose { .. }
            );
            match (&wanted, session) {
                (Some(service), console::SessionType::Attach) => {
                    apps_services::require(&meta, &dir, service)?;
                    Err(crate::daemon::exec::precondition(t(
                        Msg::ConsoleAttachService,
                    )))
                }
                (Some(service), _) => apps_services::require(&meta, &dir, service),
                (None, console::SessionType::Exec) if compose => Err(
                    crate::daemon::exec::precondition(t(Msg::ConsoleExecNeedsService)),
                ),
                (None, _) => Ok(()),
            }
        })
        .await?;
        Ok(self
            .console_tokens
            .issue(&app_id, session, command, service))
    }

    // ── Registry sources & credentials — pushed by the
    // platform, see docs/custom-registry.md and docs/package-manager.md.
    // Every call below acts on Scope::System: the daemon process itself is
    // always root, so unlike AppManager there is no per-caller-uid
    // branching to do here.

    pub async fn list_sources(self: &Arc<Self>) -> Result<Vec<pkg::sources::Source>> {
        self.blocking(|_s| {
            let list = pkg::sources::SourceList::load_with(pkg::sources::Scope::System)?;
            Ok(list.list().into_iter().map(|(s, _)| s.clone()).collect())
        })
        .await
    }

    pub async fn replace_sources(
        self: &Arc<Self>,
        sources: Vec<pkg::sources::Source>,
    ) -> Result<Vec<pkg::sources::Source>> {
        self.blocking(move |_s| {
            let mut list = pkg::sources::SourceList::load_with(pkg::sources::Scope::System)?;
            list.replace_all(sources)?;
            list.save()?;
            Ok(list.list().into_iter().map(|(s, _)| s.clone()).collect())
        })
        .await
    }

    pub async fn list_credentials(self: &Arc<Self>) -> Result<Vec<pkg::auth::Credential>> {
        self.blocking(|_s| {
            let auth = pkg::auth::GitAuth::load_with(pkg::sources::Scope::System)?;
            Ok(auth.list().into_iter().map(|(c, _)| c.clone()).collect())
        })
        .await
    }

    pub async fn upsert_credential(
        self: &Arc<Self>,
        kind: pkg::auth::Kind,
        target: String,
        secret: pkg::auth::CredentialSecret,
        username: Option<String>,
        app: Option<String>,
        managed_by: Option<String>,
    ) -> Result<pkg::auth::Credential> {
        self.blocking(move |_s| {
            let mut auth = pkg::auth::GitAuth::load_with(pkg::sources::Scope::System)?;
            let credential = match secret {
                pkg::auth::CredentialSecret::Token(token) => auth
                    .add(
                        kind,
                        &target,
                        pkg::auth::Method::Token { token },
                        username,
                        app,
                        managed_by,
                    )?
                    .clone(),
                pkg::auth::CredentialSecret::SshKeyPem(pem) => auth
                    .add_ssh_key(kind, &target, &pem, username, app, managed_by)?
                    .clone(),
            };
            auth.save()?;
            Ok(credential)
        })
        .await
    }

    pub async fn remove_credential(
        self: &Arc<Self>,
        kind: Option<pkg::auth::Kind>,
        target: String,
        managed_by: Option<String>,
    ) -> Result<()> {
        self.blocking(move |_s| {
            let mut auth = pkg::auth::GitAuth::load_with(pkg::sources::Scope::System)?;
            auth.remove(kind, &target, managed_by.as_deref())?;
            auth.save()
        })
        .await
    }

    /// Request a whole-host reboot after the API response has left the
    /// machine. The fixed `systemctl` invocation deliberately exposes no
    /// caller-supplied command surface.
    pub async fn reboot_system(self: &Arc<Self>) -> Result<()> {
        let _ = self;
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if cfg!(test) {
                return;
            }
            match tokio::process::Command::new("systemctl")
                .args(["reboot", "--no-wall"])
                .status()
                .await
            {
                Ok(status) if status.success() => {}
                Ok(status) => warn!(%status, "system reboot request was rejected"),
                Err(error) => warn!(%error, "could not start system reboot request"),
            }
        });
        Ok(())
    }

    // ── Files: node filesystem access from "/", see docs/files.md.
    // Every entry point starts with `files::require_root` — the unix socket
    // is otherwise world-connectable and authorizes purely by peer uid, a
    // rule this service must not inherit. The TCP transport (platform) is
    // unaffected: `api_context()` above already carries `is_root: true`.
    //
    // With `app_id` set, a call is app-scoped instead: the caller
    // only needs to own the app (`AppManager::get_authorized`, the same
    // ownership check every other per-app method uses — root included), and
    // every path is confined to that app's directory and private volumes by
    // `files::AppScope`, resolved and enforced daemon-side regardless of
    // what rights the transport itself carries. That confinement is the
    // whole point: the TCP transport is always full-rights, so a platform
    // user with `apps.edit` but not `files.edit` must still be unable to
    // reach anything outside their own app through this path..

    /// Root confinement for one call: `None` (unscoped) requires a root
    /// context, same as always; `Some(app_id)` requires only that the
    /// caller owns that app and confines every path the call touches to it.
    fn app_file_scope(
        &self,
        ctx: &UserContext,
        app_id: &Option<String>,
    ) -> Result<Option<files::AppScope>> {
        match app_id {
            Some(id) => {
                let meta = self.manager.get_authorized(ctx, id)?;
                Ok(Some(files::AppScope::for_app(
                    &self.config,
                    self.manager.store(),
                    &meta,
                )?))
            }
            None => {
                files::require_root(ctx)?;
                Ok(None)
            }
        }
    }

    pub async fn list_directory(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
        include_hidden: bool,
    ) -> Result<files::Listing> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::list_directory(
                &path,
                include_hidden,
                scope.as_ref(),
            )?)
        })
        .await
    }

    pub async fn stat_path(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
    ) -> Result<(files::FileEntry, String)> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::stat(&path, scope.as_ref())?)
        })
        .await
    }

    pub async fn create_directory(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
        parents: bool,
    ) -> Result<files::FileEntry> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::create_directory(&path, parents, scope.as_ref())?)
        })
        .await
    }

    pub async fn create_link(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
        target: String,
        kind: files::LinkKind,
    ) -> Result<files::FileEntry> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::create_link(&path, &target, kind, scope.as_ref())?)
        })
        .await
    }

    pub async fn move_path(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        source: String,
        destination: String,
        overwrite: bool,
    ) -> Result<files::FileEntry> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::move_path(
                &source,
                &destination,
                overwrite,
                scope.as_ref(),
            )?)
        })
        .await
    }

    pub async fn copy_path(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        source: String,
        destination: String,
        overwrite: bool,
    ) -> Result<(files::FileEntry, u64, u32)> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::copy_path(
                &source,
                &destination,
                overwrite,
                scope.as_ref(),
            )?)
        })
        .await
    }

    pub async fn delete_paths(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        paths: Vec<String>,
        recursive: bool,
    ) -> Result<(u32, Vec<(String, String)>)> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::delete_paths(&paths, recursive, scope.as_ref()))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_archive(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        directory: String,
        names: Vec<String>,
        archive_path: String,
        format: files::ArchiveFormat,
    ) -> Result<(files::FileEntry, u64, u32)> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::create_archive(
                &directory,
                &names,
                &archive_path,
                format,
                scope.as_ref(),
            )?)
        })
        .await
    }

    pub async fn extract_archive(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        archive_path: String,
        destination_directory: String,
    ) -> Result<(files::FileEntry, u64, u32)> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::extract_archive(
                &archive_path,
                &destination_directory,
                scope.as_ref(),
            )?)
        })
        .await
    }

    /// Open a file for streaming download on a worker thread. Byte transfer
    /// does not fit [`Self::blocking`] (which hands back a single result):
    /// the read loop runs on its own `spawn_blocking` task, feeding chunks
    /// through a 4-deep bounded channel — back-pressure is the channel
    /// depth, and the async runtime never blocks on a disk read.
    pub async fn open_file_read(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
        offset: u64,
    ) -> Result<(u64, tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>)> {
        let scope = self
            .blocking(move |s| s.app_file_scope(&ctx, &app_id))
            .await?;
        let mut handle = tokio::task::spawn_blocking(move || {
            files::ReadHandle::open(&path, offset, scope.as_ref())
        })
        .await
        .context("file read worker panicked")??;
        let size = handle.size;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; files::CHUNK_BYTES];
            loop {
                match handle.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                            break; // the caller went away; stop reading
                        }
                    }
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err));
                        break;
                    }
                }
            }
        });
        Ok((size, rx))
    }

    pub async fn set_file_attributes(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        path: String,
        mode: Option<u32>,
        owner: Option<String>,
        group: Option<String>,
    ) -> Result<files::FileEntry> {
        self.blocking(move |s| {
            let scope = s.app_file_scope(&ctx, &app_id)?;
            Ok(files::set_attributes(
                &path,
                mode,
                owner.as_deref(),
                group.as_deref(),
                scope.as_ref(),
            )?)
        })
        .await
    }

    pub async fn list_system_identities(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<(Vec<files::SystemUser>, Vec<files::SystemGroup>)> {
        self.blocking(move |_| {
            files::require_root(&ctx)?;
            Ok(files::list_system_identities()?)
        })
        .await
    }

    // ── Docker host inventory (see docs/app-management.md) ──

    /// Every container on the node's Docker Engine, with the ones belonging
    /// to installed ASC apps identified.
    ///
    /// Root-only: a container ASC did not create has no owner for
    /// [`AppManager::get_authorized`] to check against, so there is nothing
    /// to scope a non-root caller to. TCP callers always present
    /// [`api_context`], so in practice this only bites the unix socket.
    pub async fn list_containers(
        self: &Arc<Self>,
        ctx: UserContext,
        all: bool,
        with_size: bool,
    ) -> Result<Vec<ContainerRow>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let containers = docker::list_containers(&s.config.docker, all, with_size)?;
            let owners = s.container_owners(&ctx)?;
            let compose_owners = s.compose_owners(&ctx)?;
            Ok(containers
                .into_iter()
                .map(|info| {
                    let owner = info
                        .names
                        .iter()
                        .find_map(|name| owners.get(name.as_str()))
                        .or_else(|| {
                            info.compose_project
                                .as_deref()
                                .and_then(|project| compose_owners.get(project))
                        })
                        .cloned();
                    ContainerRow {
                        app_id: owner.as_ref().map(|(id, _)| id.clone()),
                        app_uuid: owner.and_then(|(_, uuid)| uuid),
                        info,
                    }
                })
                .collect())
        })
        .await
    }

    /// Live resource usage of `ids` (empty = every running container), like
    /// `docker stats --no-stream`.
    ///
    /// Two readings around one shared sleep, exactly as
    /// [`AppManager::stats_for`] does it: every container's first counter is
    /// taken, the thread sleeps once, then every second counter is taken. The
    /// sampling window is therefore ~500 ms in total rather than 500 ms per
    /// container, and the filter is applied *before* it — asking about one
    /// container must not cost the sampling time of all of them.
    pub async fn list_container_stats(
        self: &Arc<Self>,
        ctx: UserContext,
        ids: Vec<String>,
    ) -> Result<Vec<ContainerStatsRow>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let cfg = &s.config.docker;
            // Resolve the id set from the live container list so that a name
            // works as well as an id, and so that "empty means all running"
            // needs no special case further down.
            let targets: Vec<String> = if ids.is_empty() {
                docker::list_containers(cfg, false, false)?
                    .into_iter()
                    .map(|info| info.id)
                    .collect()
            } else {
                ids
            };
            Ok(sample_container_stats(cfg, targets))
        })
        .await
    }

    /// Lifecycle control over containers ASC does not own: start,
    /// stop, restart, pause, unpause or remove one container, or every
    /// container of one compose project. Returns the names acted on.
    ///
    /// A container that is the runtime of an installed ASC app — its own
    /// container, or any container of its compose project — is refused with
    /// [`ContainerOwnedByApp`] before anything is touched, for a stack as a
    /// whole: half-stopping a stack and then failing leaves the operator
    /// worse off than a clean refusal. Root context only, like the rest of
    /// the Docker inventory.
    pub async fn control_container(
        self: &Arc<Self>,
        ctx: UserContext,
        target: ContainerTarget,
        action: ContainerAction,
    ) -> Result<Vec<String>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let cfg = &s.config.docker;
            let containers = docker::list_containers(cfg, true, false)?;
            let owners = s.container_owners(&ctx)?;
            let compose_owners = s.compose_owners(&ctx)?;
            let selected = select_control_targets(&containers, &target, action)?;
            for info in &selected {
                let owner = info
                    .names
                    .iter()
                    .find_map(|name| owners.get(name.as_str()))
                    .or_else(|| {
                        info.compose_project
                            .as_deref()
                            .and_then(|project| compose_owners.get(project))
                    });
                if let Some((app_id, _)) = owner {
                    return Err(ContainerOwnedByApp {
                        container: display_name(info).to_string(),
                        app_id: app_id.clone(),
                    }
                    .into());
                }
            }

            let mut affected = Vec::with_capacity(selected.len());
            for info in selected {
                let name = display_name(info).to_string();
                match action {
                    ContainerAction::Start => docker::start(cfg, &info.id)?,
                    ContainerAction::Stop => docker::stop(cfg, &info.id)?,
                    ContainerAction::Restart => docker::restart(cfg, &info.id)?,
                    ContainerAction::Pause => docker::pause(cfg, &info.id)?,
                    ContainerAction::Unpause => docker::unpause(cfg, &info.id)?,
                    ContainerAction::Remove => docker::remove(cfg, &info.id)?,
                }
                info!(container = %name, action = ?action, "container controlled");
                affected.push(name);
            }
            Ok(affected)
        })
        .await
    }

    /// Resolve one container reference (full id, unambiguous id prefix or
    /// name) against the Engine's full list, the same rules
    /// [`Self::control_container`] uses. NOT_FOUND / INVALID_ARGUMENT as
    /// typed module errors so gRPC maps them precisely.
    fn resolve_container(&self, wanted: &str) -> Result<docker::ContainerInfo> {
        let wanted = wanted.trim().trim_start_matches('/');
        if wanted.is_empty() {
            return Err(crate::daemon::exec::invalid("container must be set"));
        }
        let mut containers = docker::list_containers(&self.config.docker, true, false)?;
        if let Some(at) = containers
            .iter()
            .position(|c| c.id == wanted || c.names.iter().any(|n| n == wanted))
        {
            return Ok(containers.swap_remove(at));
        }
        let mut by_prefix = containers.into_iter().filter(|c| c.id.starts_with(wanted));
        match (by_prefix.next(), by_prefix.next()) {
            (Some(only), None) => Ok(only),
            (None, _) => Err(crate::daemon::exec::not_found(format!(
                "container '{wanted}' not found"
            ))),
            (Some(_), Some(_)) => Err(crate::daemon::exec::invalid(format!(
                "ambiguous container id prefix '{wanted}'"
            ))),
        }
    }

    /// Last `tail` lines of one container's logs (DMN-166): any container on
    /// the host, ASC-owned or not. Root context only, like the rest of the
    /// Docker inventory.
    pub async fn container_logs(
        self: &Arc<Self>,
        ctx: UserContext,
        container: String,
        tail: usize,
        timestamps: bool,
    ) -> Result<String> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let info = s.resolve_container(&container)?;
            docker::logs_tail(&s.config.docker, &info.id, tail, timestamps)
        })
        .await
    }

    /// One-time console token bound to one container (DMN-166): LOGS
    /// follows its log, EXEC opens a shell in it. ATTACH is refused — a
    /// foreign container's stdin is not shared through the attach hub, which
    /// is keyed by app. Root context only.
    pub async fn issue_container_console_token(
        self: &Arc<Self>,
        ctx: UserContext,
        container: String,
        session: console::SessionType,
        command: Vec<String>,
    ) -> Result<(String, i64)> {
        if session == console::SessionType::Attach {
            return Err(crate::daemon::exec::invalid(
                "session must be LOGS or EXEC for a container",
            ));
        }
        let info = self
            .blocking(move |s| {
                users::require_root(&ctx)?;
                s.resolve_container(&container)
            })
            .await?;
        if session == console::SessionType::Exec && info.state != "running" {
            return Err(crate::daemon::exec::precondition(format!(
                "container '{}' is not running",
                display_name(&info)
            )));
        }
        Ok(self
            .console_tokens
            .issue_container(&info.id, session, command))
    }

    /// Every image on the host, ASC-owned or not, with the
    /// protected ones (still run by an installed app) marked.
    pub async fn list_images(self: &Arc<Self>, ctx: UserContext) -> Result<Vec<DockerImageRow>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let images = docker::list_images(&s.config.docker)?;
            let protection = DockerProtection::scan(s, &ctx)?;
            Ok(images
                .into_iter()
                .map(|image| {
                    let row = DockerImageRow {
                        id: image.id,
                        tags: image.tags,
                        size_bytes: image.size,
                        created: image.created,
                        labels: image.labels,
                        dangling: image.dangling,
                        asc_protected: false,
                        protected_reason: None,
                    };
                    let reason = protection
                        .image_reason(&row.tags, &row.id)
                        .map(str::to_string);
                    DockerImageRow {
                        asc_protected: reason.is_some(),
                        protected_reason: reason,
                        ..row
                    }
                })
                .collect())
        })
        .await
    }

    /// Every named volume on the host, with the protected ones
    /// (still declared by an installed app's settings) marked.
    pub async fn list_volumes(self: &Arc<Self>, ctx: UserContext) -> Result<Vec<DockerVolumeRow>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let volumes = docker::list_volumes(&s.config.docker)?;
            let protection = DockerProtection::scan(s, &ctx)?;
            Ok(volumes
                .into_iter()
                .map(|volume| {
                    let reason = protection.volume_reason(&volume.name).map(str::to_string);
                    DockerVolumeRow {
                        asc_protected: reason.is_some(),
                        protected_reason: reason,
                        name: volume.name,
                        driver: volume.driver,
                        mountpoint: volume.mountpoint,
                        created_at: volume.created_at,
                        labels: volume.labels,
                        ref_count: volume.ref_count.and_then(|c| i32::try_from(c).ok()),
                        size_bytes: volume.size_bytes,
                    }
                })
                .collect())
        })
        .await
    }

    /// Every network on the host, inventory-only — see
    /// [`Self::prune_docker`] for why networks are never a prune target.
    pub async fn list_networks(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<Vec<DockerNetworkRow>> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            Ok(docker::list_networks(&s.config.docker)?
                .into_iter()
                .map(|network| DockerNetworkRow {
                    id: network.id,
                    name: network.name,
                    driver: network.driver,
                    scope: network.scope,
                    internal: network.internal,
                    created: network.created,
                    labels: network.labels,
                })
                .collect())
        })
        .await
    }

    /// Change the metrics sampler's cadences: validated, applied
    /// to the running sampler, then saved to `[monitor]` in config.toml.
    /// `None` keeps a value as it is. Root context only — the cadence is a
    /// host-wide setting, not a per-user one.
    pub async fn set_monitor_settings(
        self: &Arc<Self>,
        ctx: UserContext,
        interval_ms: Option<u64>,
        idle_interval_ms: Option<u64>,
    ) -> Result<crate::daemon::monitor::MonitorSettings> {
        use crate::daemon::monitor::{self, MonitorSettings};
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let current = s.monitor.settings();
            let next = MonitorSettings {
                interval_ms: interval_ms.unwrap_or(current.interval_ms),
                idle_interval_ms: idle_interval_ms.unwrap_or(current.idle_interval_ms),
            };
            // UserError::InvalidInput is the one invalid-argument error both
            // transports already map (INVALID_ARGUMENT / 400).
            next.validate()
                .map_err(|err| users::UserError::InvalidInput(format!("{err:#}")))?;
            monitor::save_settings(next)?;
            s.monitor.apply(next);
            Ok(next)
        })
        .await
    }

    /// `docker system df`'s four categories. Expensive — the
    /// Engine walks every layer and volume to answer — so callers ask for it
    /// only when a user opens the Docker settings section, never on a poll.
    pub async fn docker_disk_usage(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<DockerDiskUsageRow> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            let usage = docker::disk_usage(&s.config.docker)?;
            Ok(DockerDiskUsageRow {
                images: usage.images.into(),
                containers: usage.containers.into(),
                volumes: usage.volumes.into(),
                build_cache: usage.build_cache.into(),
            })
        })
        .await
    }

    /// Remove unused images/volumes/build cache, one item at a time rather
    /// than the Engine's own bulk prune endpoints: an item an
    /// installed app still needs — running or stopped — is protected and
    /// reported in `skipped` with why, never silently removed. `dry_run`
    /// computes the exact same plan without deleting anything.
    ///
    /// Networks are deliberately not a target here: unlike images and
    /// volumes there is no ASC ownership signal to check a network against,
    /// and the Engine's own network prune removes any network with no
    /// *running* container attached — including a stopped compose stack's
    /// network, which would silently break its next `up`.
    pub async fn prune_docker(
        self: &Arc<Self>,
        ctx: UserContext,
        target: PruneTarget,
        dry_run: bool,
        dangling_only: bool,
    ) -> Result<PruneDockerRow> {
        self.blocking(move |s| {
            users::require_root(&ctx)?;
            match target {
                PruneTarget::Images => prune_images(s, &ctx, dry_run, dangling_only),
                PruneTarget::Volumes => prune_volumes(s, &ctx, dry_run),
                PruneTarget::BuildCache => prune_build_cache_target(s, dry_run),
            }
        })
        .await
    }

    /// Every real listening port on the host, merged with the two things
    /// `/proc` cannot say: which Docker container owns a
    /// `docker-proxy`/`dockerd` listener, and which ports a stopped app
    /// would bind on its next start.
    ///
    /// The Docker cross-reference is non-fatal: an unreachable Engine
    /// leaves every socket unattributed rather than failing the call — the
    /// `/proc` inventory is still useful on its own.
    pub async fn listening_ports(
        self: &Arc<Self>,
        ctx: UserContext,
    ) -> Result<Vec<ListeningPortRow>> {
        self.blocking(move |s| {
            let sockets = crate::daemon::monitor::sockets::listening();

            let containers = match docker::list_containers(&s.config.docker, false, false) {
                Ok(containers) => containers,
                Err(err) => {
                    warn!(error = %format!("{err:#}"), "cannot query docker for port attribution");
                    Vec::new()
                }
            };
            let owners = s.container_owners(&ctx)?;
            let container_ports = ContainerPortIndex::build(&containers, &owners);

            let daemon_ports: Vec<u16> = [
                listen_port(&s.config.api.listen),
                s.config
                    .api
                    .acme_http_listen
                    .as_deref()
                    .and_then(listen_port),
            ]
            .into_iter()
            .flatten()
            .collect();

            // (port, transport) already covered by a live socket — the
            // declared-ports pass below must not duplicate these.
            let mut live: std::collections::HashSet<(u16, &'static str)> =
                std::collections::HashSet::new();

            let mut rows: Vec<ListeningPortRow> = sockets
                .into_iter()
                .map(|socket| {
                    live.insert((socket.port, socket.protocol));
                    let attributed = container_ports.lookup(socket.port, socket.protocol);
                    let (container_id, container_name, app_id, app_uuid) = match attributed {
                        Some((id, name, app_id, app_uuid)) => {
                            (Some(id.clone()), Some(name.clone()), app_id.clone(), app_uuid.clone())
                        }
                        None => (None, None, None, None),
                    };
                    ListeningPortRow {
                        is_daemon: socket.protocol == "tcp" && daemon_ports.contains(&socket.port),
                        port: socket.port,
                        protocol: socket.protocol,
                        address: socket.address,
                        family: socket.family,
                        pid: socket.pid,
                        process: socket.process,
                        command: socket.command,
                        container_id,
                        container_name,
                        app_id,
                        app_uuid,
                        declared_only: false,
                    }
                })
                .collect();

            // Declared-but-unbound ports of stopped docker apps: a reserved
            // port must still show up, or it silently looks free.
            for meta in s.manager.visible(&ctx)? {
                if !matches!(
                    meta.runtime,
                    crate::daemon::apps::meta::Runtime::Docker { .. }
                ) {
                    continue;
                }
                let declared = match crate::daemon::apps::ports::published(
                    &s.config,
                    s.manager.store(),
                    &meta,
                ) {
                    Ok(ports) => ports,
                    Err(err) => {
                        warn!(app = %meta.id, error = %format!("{err:#}"), "cannot resolve declared ports");
                        continue;
                    }
                };
                for declared_port in declared {
                    for transport in declared_port.protocol.transports() {
                        if live.contains(&(declared_port.host, *transport)) {
                            continue;
                        }
                        rows.push(ListeningPortRow {
                            port: declared_port.host,
                            protocol: transport,
                            address: String::new(),
                            family: "",
                            pid: None,
                            process: None,
                            command: None,
                            container_id: None,
                            container_name: None,
                            app_id: Some(meta.id.clone()),
                            app_uuid: meta.uuid.clone(),
                            declared_only: true,
                            is_daemon: false,
                        });
                    }
                }
            }

            Ok(rows)
        })
        .await
    }

    // ── Host processes (see docs/english/monitoring.md) ──

    /// Every process on the host (`ps`/`top`), with the Docker container a
    /// process runs in resolved to its name and, when that container is the
    /// runtime of an installed app (its own container or one of its compose
    /// project), to the app. The Docker cross-reference is non-fatal, same
    /// as [`Self::listening_ports`]: an unreachable Engine leaves the
    /// container id without a name rather than failing the list.
    ///
    /// Open to any caller: the same data `ps` shows every local user.
    pub async fn list_processes(
        self: &Arc<Self>,
        ctx: UserContext,
        include_kernel_threads: bool,
    ) -> Result<ProcessListRow> {
        self.blocking(move |s| {
            let list = crate::daemon::monitor::processes::list(include_kernel_threads);
            let mut containers: std::collections::HashMap<String, ProcessContainer> =
                std::collections::HashMap::new();
            if list.processes.iter().any(|p| p.container_id.is_some()) {
                match docker::list_containers(&s.config.docker, false, false) {
                    Ok(infos) => {
                        let owners = s.container_owners(&ctx)?;
                        let compose_owners = s.compose_owners(&ctx)?;
                        for info in &infos {
                            let owner = info
                                .names
                                .iter()
                                .find_map(|name| owners.get(name.as_str()))
                                .or_else(|| {
                                    info.compose_project
                                        .as_deref()
                                        .and_then(|project| compose_owners.get(project))
                                });
                            containers.insert(
                                info.id.clone(),
                                ProcessContainer {
                                    name: display_name(info).to_string(),
                                    app_id: owner.map(|(id, _)| id.clone()),
                                    app_uuid: owner.and_then(|(_, uuid)| uuid.clone()),
                                },
                            );
                        }
                    }
                    Err(err) => {
                        warn!(error = %format!("{err:#}"), "cannot query docker for process attribution");
                    }
                }
            }
            let processes = list
                .processes
                .into_iter()
                .map(|info| {
                    let container = info
                        .container_id
                        .as_deref()
                        .and_then(|id| containers.get(id));
                    ProcessRow {
                        container_name: container.map(|c| c.name.clone()),
                        app_id: container.and_then(|c| c.app_id.clone()),
                        app_uuid: container.and_then(|c| c.app_uuid.clone()),
                        info,
                    }
                })
                .collect();
            Ok(ProcessListRow {
                processes,
                memory_total_bytes: list.memory_total_bytes,
                cpu_count: list.cpu_count,
            })
        })
        .await
    }

    /// Send `signal` to one host process. Root context only: the
    /// daemon itself runs as root, and a regular user on the unix socket
    /// must not borrow that to signal someone else's process. pid 1, the
    /// daemon itself and kernel threads are refused; `expected_start_ticks`
    /// guards against a pid reused since the caller listed it (see
    /// [`crate::daemon::monitor::processes::signal`]).
    pub async fn signal_process(
        self: &Arc<Self>,
        ctx: UserContext,
        pid: u32,
        signal: crate::daemon::monitor::processes::Signal,
        expected_start_ticks: Option<u64>,
    ) -> Result<()> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            crate::daemon::monitor::processes::signal(pid, signal, expected_start_ticks)?;
            info!(pid, signal = signal.name(), "process signalled");
            Ok(())
        })
        .await
    }

    // ── Local account management (see docs/user-management.md) ──

    pub async fn list_users(self: &Arc<Self>, ctx: UserContext) -> Result<Vec<users::ManagedUser>> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::list_users()?)
        })
        .await
    }

    pub async fn create_user(
        self: &Arc<Self>,
        ctx: UserContext,
        name: String,
        home: Option<String>,
        shell: Option<String>,
        create_home: Option<bool>,
        groups: Vec<String>,
    ) -> Result<users::ManagedUser> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::create_user(
                &name,
                home.as_deref(),
                shell.as_deref(),
                create_home,
                &groups,
            )?)
        })
        .await
    }

    pub async fn delete_user(
        self: &Arc<Self>,
        ctx: UserContext,
        name: String,
        remove_home: bool,
    ) -> Result<()> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::delete_user(&name, remove_home)?)
        })
        .await
    }

    pub async fn set_user_locked(
        self: &Arc<Self>,
        ctx: UserContext,
        name: String,
        locked: bool,
    ) -> Result<users::ManagedUser> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::set_user_locked(&name, locked)?)
        })
        .await
    }

    pub async fn set_user_shell(
        self: &Arc<Self>,
        ctx: UserContext,
        name: String,
        shell: String,
    ) -> Result<users::ManagedUser> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::set_user_shell(&name, &shell)?)
        })
        .await
    }

    pub async fn set_user_groups(
        self: &Arc<Self>,
        ctx: UserContext,
        name: String,
        groups: Vec<String>,
    ) -> Result<users::ManagedUser> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::set_user_groups(&name, &groups)?)
        })
        .await
    }

    pub async fn list_authorized_keys(
        self: &Arc<Self>,
        ctx: UserContext,
        user: String,
    ) -> Result<Vec<users::AuthorizedKey>> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::list_authorized_keys(&user)?)
        })
        .await
    }

    pub async fn add_authorized_key(
        self: &Arc<Self>,
        ctx: UserContext,
        user: String,
        public_key: String,
    ) -> Result<users::AuthorizedKey> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::add_authorized_key(&user, &public_key)?)
        })
        .await
    }

    pub async fn remove_authorized_key(
        self: &Arc<Self>,
        ctx: UserContext,
        user: String,
        fingerprint: String,
    ) -> Result<()> {
        self.blocking(move |_| {
            users::require_root(&ctx)?;
            Ok(users::remove_authorized_key(&user, &fingerprint)?)
        })
        .await
    }

    /// Open an upload sink on a worker thread; the mirror of
    /// [`Self::open_file_read`]. The returned sender feeds chunks in; the
    /// join handle resolves once the header, every chunk and the final
    /// atomic commit have all landed, or reports why they did not.
    pub async fn open_file_write(
        self: &Arc<Self>,
        ctx: UserContext,
        app_id: Option<String>,
        header: files::WriteHeader,
    ) -> Result<(
        tokio::sync::mpsc::Sender<Vec<u8>>,
        tokio::task::JoinHandle<Result<files::FileEntry>>,
    )> {
        let scope = self
            .blocking(move |s| s.app_file_scope(&ctx, &app_id))
            .await?;
        let mut handle =
            tokio::task::spawn_blocking(move || files::WriteHandle::open(&header, scope.as_ref()))
                .await
                .context("file write worker panicked")??;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let join = tokio::task::spawn_blocking(move || -> Result<files::FileEntry> {
            while let Some(chunk) = rx.blocking_recv() {
                handle.write_all(&chunk)?;
            }
            Ok(handle.commit()?)
        });
        Ok((tx, join))
    }
}

/// The API bearer token file, next to config.toml (`/etc/asc/api.token`).
///
/// Kept out of config.toml on purpose: the config is world-readable (users
/// need the language and [policy] settings), the token is root-only (0600).
pub fn api_token_path() -> std::path::PathBuf {
    Config::path().with_file_name("api.token")
}

/// Ensure the API token exists, generating and persisting one on first run.
/// A legacy token found inside config.toml (pre-split installs) is migrated
/// into the token file and removed from the config.
pub fn ensure_api_token(config: &mut Config) -> Result<String> {
    let path = api_token_path();
    if let Some(token) = config.api.token.take() {
        write_token(&path, &token)?;
        config
            .save()
            .context("cannot rewrite config.toml after token migration")?;
        info!("migrated API token from config.toml to api.token");
        return Ok(token);
    }
    match std::fs::read_to_string(&path) {
        Ok(raw) => Ok(raw.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let token = console::random_hex(32);
            write_token(&path, &token)?;
            info!(file = %path.display(), "generated API token");
            Ok(token)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read token file {}", path.display())),
    }
}

/// Write the token file with root-only permissions, atomically.
///
/// A plain truncate-then-write here is a lockout waiting to happen: a crash
/// or a full disk in the middle of it leaves an empty `api.token`, and the
/// platform can never authenticate again. So the token goes to a temporary
/// file beside the target — created 0600 *before* it holds anything — is
/// fsynced, and only then renamed over the target. The directory is fsynced
/// too, so the new name survives a power loss.
pub fn write_token(path: &std::path::Path, token: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create directory {}", dir.display()))?;
    }

    let temp = path.with_extension("token.tmp");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .with_context(|| format!("cannot create token file {}", temp.display()))?;
        file.write_all(token.as_bytes())
            .with_context(|| format!("cannot write token file {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("cannot flush token file {}", temp.display()))?;
    }
    std::fs::rename(&temp, path)
        .with_context(|| format!("cannot install token file {}", path.display()))?;
    if let Some(dir) = dir {
        // Best-effort: a filesystem that refuses to open a directory still
        // has the renamed file, it is only the crash guarantee that is lost.
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    Ok(())
}

/// The full API router: REST + gRPC behind one auth middleware, plus the
/// WebSocket console, which sits outside bearer auth on purpose — browsers
/// cannot set headers on WS handshakes, so it is guarded by one-time
/// console tokens instead (issued via `IssueConsoleToken`).
pub fn router(state: Arc<ApiState>) -> Router {
    let grpc = grpc::routes(Arc::clone(&state));
    let auth_state = Arc::clone(&state);
    rest::router(Arc::clone(&state))
        .merge(grpc)
        .layer(middleware::from_fn(move |req, next| {
            let state = Arc::clone(&auth_state);
            auth(state, req, next)
        }))
        .merge(ws::router(state))
}

/// Serve the API until `shutdown` resolves.
pub async fn serve(
    state: Arc<ApiState>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    // Refuse a [api] section that cannot work before the port is bound: a
    // listener that comes up and then fails every handshake is worse than one
    // that never came up with a clear reason.
    state.config.api.validate()?;
    let listen = state.config.api.listen.clone();
    let materials = tls::prepare(&state.config)?;
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("cannot bind API listener on {listen}"))?;

    let Some(materials) = materials else {
        if !listen.starts_with("127.") && !listen.starts_with("localhost") {
            warn!(
                addr = %listen,
                "the API listens beyond loopback without TLS; the bearer token                  travels unencrypted. Set [api] tls = \"self_signed\""
            );
        }
        info!(addr = %listen, "API listening (gRPC + REST)");
        return axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown)
            .await
            .context("API server failed");
    };

    info!(
        addr = %listen,
        fingerprint = %materials.fingerprint,
        "API listening over TLS (gRPC + REST)"
    );
    state.api_tls.set(materials.config);
    let live = state.api_tls.clone();
    serve_tls(listener, router(state), live, shutdown).await
}

/// TLS accept loop. axum::serve has no TLS support, and the API has to keep
/// speaking both protocols: h2 for gRPC, HTTP/1.1 for REST and the console
/// WebSocket. hyper's auto builder picks per connection from the ALPN result.
async fn serve_tls(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    live: tls::Live,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => accepted.context("cannot accept a connection")?,
            () = &mut shutdown => return Ok(()),
        };
        // Read per connection: a certificate installed at runtime
        // (SetApiCertificate) applies to the next handshake.
        let Some(config) = live.get() else {
            continue;
        };
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let service = hyper_util::service::TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let stream = match acceptor.accept(stream).await {
                Ok(stream) => stream,
                // A failed handshake is routine on a public port: scanners,
                // health checks and clients that reject the certificate.
                Err(err) => {
                    debug!(%peer, error = %err, "TLS handshake failed");
                    return;
                }
            };
            let io = hyper_util::rt::TokioIo::new(stream);
            if let Err(err) =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection_with_upgrades(io, service)
                    .await
            {
                debug!(%peer, error = %err, "connection ended");
            }
        });
    }
}

/// Bearer-token check for both transports. gRPC callers get a proper
/// `grpc-status: UNAUTHENTICATED` trailer-only response, REST callers 401.
/// Authenticated requests carry the full-visibility [`api_context`] — the
/// per-user context is the unix-socket listener's job (see [`uds`]).
///
/// Both token kinds authenticate the same way and get the same context; what
/// separates them is the [`tokens::require_primary`] guard on the handful of
/// token-management routes. The classification travels alongside
/// the context so those handlers can consult it.
async fn auth(state: Arc<ApiState>, mut req: Request<Body>, next: Next) -> Response {
    let resolved = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|token| state.tokens.resolve(token));
    if let Some(resolved) = resolved {
        req.extensions_mut().insert(api_context());
        req.extensions_mut().insert(resolved);
        return next.run(req).await;
    }
    if is_grpc(req.headers()) {
        // 16 = UNAUTHENTICATED
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/grpc")
            .header("grpc-status", "16")
            .header("grpc-message", "invalid or missing API token")
            .body(Body::empty())
            .expect("static response")
    } else {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"error":"invalid or missing API token"}"#))
            .expect("static response")
    }
}

fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/grpc"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(
        id: &str,
        name: &str,
        state: &str,
        created: i64,
        project: Option<&str>,
    ) -> docker::ContainerInfo {
        docker::ContainerInfo {
            id: id.into(),
            names: vec![name.into()],
            image: "nginx:latest".into(),
            image_id: String::new(),
            state: state.into(),
            status: String::new(),
            created,
            ports: Vec::new(),
            labels: Default::default(),
            compose_project: project.map(str::to_string),
            compose_service: None,
            health: String::new(),
            size_rw: None,
            size_root_fs: None,
            networks: Vec::new(),
            mounts: Vec::new(),
        }
    }

    fn names(selected: &[&docker::ContainerInfo]) -> Vec<String> {
        selected.iter().map(|c| c.names[0].clone()).collect()
    }

    #[test]
    fn a_single_container_is_found_by_id_name_or_unique_prefix() {
        let all = [
            container("abc123", "web", "running", 1, None),
            container("abd456", "db", "exited", 2, None),
        ];
        let by_name = ContainerTarget::Container("db".into());
        let by_prefix = ContainerTarget::Container("abc".into());
        let ambiguous = ContainerTarget::Container("ab".into());
        let missing = ContainerTarget::Container("nope".into());
        assert_eq!(
            names(&select_control_targets(&all, &by_name, ContainerAction::Start).unwrap()),
            ["db"]
        );
        assert_eq!(
            names(&select_control_targets(&all, &by_prefix, ContainerAction::Stop).unwrap()),
            ["web"]
        );
        assert!(select_control_targets(&all, &ambiguous, ContainerAction::Stop).is_err());
        let Err(err) = select_control_targets(&all, &missing, ContainerAction::Stop) else {
            panic!("a missing container must not resolve");
        };
        assert!(format!("{err:#}").contains("not found"));
    }

    #[test]
    fn a_single_container_goes_to_the_engine_whatever_its_state() {
        // "Stop an already stopped container" is the Engine's call to make,
        // not something to silently swallow for a named container.
        let all = [container("abc", "web", "exited", 1, None)];
        let target = ContainerTarget::Container("web".into());
        assert_eq!(
            names(&select_control_targets(&all, &target, ContainerAction::Stop).unwrap()),
            ["web"]
        );
    }

    #[test]
    fn a_stack_keeps_applicable_members_in_dependency_order() {
        let all = [
            container("1", "shop-db", "running", 10, Some("shop")),
            container("2", "shop-web", "running", 20, Some("shop")),
            container("3", "shop-worker", "exited", 30, Some("shop")),
            container("4", "other", "running", 5, Some("other")),
        ];
        let shop = ContainerTarget::ComposeProject("shop".into());
        assert_eq!(
            names(&select_control_targets(&all, &shop, ContainerAction::Stop).unwrap()),
            ["shop-web", "shop-db"]
        );
        assert_eq!(
            names(&select_control_targets(&all, &shop, ContainerAction::Start).unwrap()),
            ["shop-worker"]
        );
        assert_eq!(
            names(&select_control_targets(&all, &shop, ContainerAction::Restart).unwrap()),
            ["shop-db", "shop-web", "shop-worker"]
        );
        let missing = ContainerTarget::ComposeProject("nope".into());
        assert!(select_control_targets(&all, &missing, ContainerAction::Stop).is_err());
    }

    #[test]
    fn container_actions_parse_their_wire_names_only() {
        for wire in ["start", "stop", "restart", "pause", "unpause", "remove"] {
            assert!(ContainerAction::from_wire(wire).is_some(), "{wire}");
        }
        assert!(ContainerAction::from_wire("kill").is_none());
    }

    /// A progress line reported from inside an async context must reach the
    /// stream instead of killing it: Docker pulls and builds report from
    /// within `docker::block_on`'s current-thread runtime, entered on the
    /// blocking worker's own thread, where `blocking_send` panics.
    #[test]
    fn a_progress_line_reported_from_inside_a_runtime_reaches_the_stream() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<InstallStreamEvent>(4);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            send_progress_line(&tx, InstallStreamEvent::Line("Pulling image".into()));
        });
        drop(runtime);
        // And the plain blocking path (a git clone's own lines) still works.
        send_progress_line(&tx, InstallStreamEvent::Line("$ git clone".into()));
        drop(tx);

        let mut lines = Vec::new();
        while let Some(InstallStreamEvent::Line(line)) = rx.blocking_recv() {
            lines.push(line);
        }
        assert_eq!(lines, ["Pulling image", "$ git clone"]);
    }

    /// A worker that panics still ends its stream with a terminal event —
    /// a failed one naming the reason, not a stream that just stops.
    #[test]
    fn a_panicking_worker_ends_the_stream_with_an_error() {
        let outcome: Result<()> = catching_panics("install", || panic!("blocking_send exploded"));
        let message = outcome.unwrap_err().to_string();
        assert!(message.contains("install panicked"), "{message}");
        assert!(message.contains("blocking_send exploded"), "{message}");

        // A non-panicking body is passed through untouched.
        assert_eq!(catching_panics("install", || Ok(7)).unwrap(), 7);
    }

    /// Generation, reuse and legacy migration of the API token. One test —
    /// it owns the `ASC_CONFIG` env var (parallel tests must not race it).
    #[test]
    fn api_token_lifecycle() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        unsafe { std::env::set_var("ASC_CONFIG", &config_path) };

        // First start: token generated, file is root-only.
        let mut config = Config::default();
        let token = ensure_api_token(&mut config).unwrap();
        assert_eq!(token.len(), 64);
        let token_path = api_token_path();
        assert_eq!(token_path, dir.path().join("api.token"));
        let mode = std::fs::metadata(&token_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // Second start: the same token is reused.
        let mut config = Config::default();
        assert_eq!(ensure_api_token(&mut config).unwrap(), token);

        // Legacy config with an embedded token: migrated out on start.
        std::fs::remove_file(&token_path).unwrap();
        let mut config = Config::default();
        config.api.token = Some("legacy-token".into());
        assert_eq!(ensure_api_token(&mut config).unwrap(), "legacy-token");
        assert_eq!(
            std::fs::read_to_string(&token_path).unwrap().trim(),
            "legacy-token"
        );
        // The rewritten config no longer contains the token and is 0644.
        let raw = std::fs::read_to_string(&config_path).unwrap();
        assert!(!raw.contains("legacy-token"));
        let mode = std::fs::metadata(&config_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);

        unsafe { std::env::remove_var("ASC_CONFIG") };
    }

    /// The token file is replaced, never truncated in place: an interrupted
    /// write must not be able to leave an empty `api.token` behind and lock
    /// the platform out for good.
    #[test]
    fn the_token_file_is_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.token");
        write_token(&path, "first").unwrap();
        write_token(&path, "second-and-longer").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second-and-longer");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Nothing readable is left behind for someone to scoop up.
        assert!(!dir.path().join("api.token.tmp").exists());
    }

    /// The whole point of the split: an access token drives the
    /// daemon like the primary, right up to the routes that manage tokens.
    #[tokio::test]
    async fn an_access_token_may_work_but_may_not_manage_tokens() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.daemon.apps_dir = dir.path().join("apps");
        config.daemon.data_dir = dir.path().join("data");
        let state = ApiState::new(config, "primary-token".into());
        let (access, _) = state.tokens.issue_access(None, "test");

        let call = async |token: &str, method: &str, uri: &str| {
            router(Arc::clone(&state))
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        };

        // An ordinary route: both kinds of token get through.
        assert_eq!(call(&access, "GET", "/v1/apps").await, StatusCode::OK);
        assert_eq!(
            call("primary-token", "GET", "/v1/apps").await,
            StatusCode::OK
        );
        // Token management: primary only. 403, not 401 — the credential is
        // valid, the operation is not open to it.
        assert_eq!(
            call(&access, "POST", "/v1/token/rotate").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&access, "DELETE", "/v1/token/access").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&access, "POST", "/v1/token/access").await,
            StatusCode::FORBIDDEN
        );
        // Status is open to everyone, and never carries the primary.
        assert_eq!(call(&access, "GET", "/v1/token").await, StatusCode::OK);
        // An unknown token still gets nowhere.
        assert_eq!(
            call("nonsense", "GET", "/v1/apps").await,
            StatusCode::UNAUTHORIZED
        );
    }
}
