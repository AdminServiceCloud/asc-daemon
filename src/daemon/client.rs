//! CLI-side client of the daemon's local unix-socket API.
//!
//! A blocking facade over a minimal HTTP/1 JSON client: one connection per
//! request, no TLS, no pooling — the peer is a local daemon over a unix
//! socket, not a network service. Identity travels out-of-band: the daemon
//! reads the caller's uid from SO_PEERCRED, so there is no token to present.
//! Under `sudo` the CLI forwards `SUDO_UID`/`SUDO_USER` as attribution-hint
//! headers, which the daemon honors only for a root peer.
//!
//! The typed install errors ([`pkg::LicenseRequired`], [`pkg::AmbiguousPackage`],
//! [`pkg::auth::AuthRequired`]) are reconstructed from the structured REST
//! payloads, so the CLI's interactive recoveries (license consent, source
//! pick, auth setup for a private repository) work identically whether the
//! install runs in-process or through the daemon.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::UnixStream;

use crate::daemon::api::uds::{SUDO_UID_HEADER, SUDO_USER_HEADER};
use crate::daemon::apps::disk::DiskUsage;
use crate::daemon::config::Config;
use crate::daemon::docker::PublishedPort;
use crate::daemon::i18n::{Msg, t, tf};
use crate::daemon::pkg;
use crate::daemon::pkg::settings::{SettingValues, SettingsFile};

/// How long a connection attempt may take before the daemon is declared
/// unreachable. Local socket: a healthy daemon answers instantly.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// One installed app as the API reports it (`AppJson` in the REST layer).
#[derive(Debug, serde::Deserialize)]
pub struct RemoteApp {
    pub id: String,
    /// Stable instance identity; absent for legacy installs.
    #[serde(default)]
    pub uuid: Option<String>,
    pub name: String,
    pub kind: String,
    pub state: String,
    pub version: Option<String>,
    pub source: Option<String>,
    pub owner: String,
    /// Package title when the app carries a custom name.
    pub title: Option<String>,
    /// Registry install spec (`name` or `stack/app`) — the app's stack
    /// membership for `asc stacks`.
    #[serde(default)]
    pub package: Option<String>,
    pub quota: Option<crate::daemon::apps::meta::Quota>,
}

impl RemoteApp {
    pub fn running(&self) -> bool {
        self.state == "running"
    }
}

/// The app a per-app report is about: the daemon resolves the reference the
/// caller passed (an id or a custom name) and names the app it answered for.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteAppRef {
    pub id: String,
    /// The name to show: the user's custom name, else the package title.
    pub name: String,
}

/// One app's line in the daemon's apps-wide disk report.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteDiskRow {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub bytes: u64,
}

/// `asc disk` with no app, as the daemon reports it: every visible app's
/// footprint plus the capacity of the filesystem holding the app store.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteDiskSummary {
    pub fs_total: Option<u64>,
    pub apps: Vec<RemoteDiskRow>,
}

/// One app and the ports it publishes.
#[derive(Debug, serde::Deserialize)]
pub struct RemotePortsRow {
    pub id: String,
    pub name: String,
    pub owner: String,
    pub ports: Vec<PublishedPort>,
}

/// One published or exposed port of a container, as the Engine reports it
/// in the container list. Unlike [`PublishedPort`], which is what
/// an app's manifest *asks for*, a merely exposed port has no host side.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteContainerPort {
    pub private: u16,
    pub public: Option<u16>,
    pub protocol: String,
    pub ip: String,
}

/// One mount of a container (volume or bind) in the container list.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteContainerMount {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub source: String,
    pub destination: String,
    pub rw: bool,
}

/// One container on the host — ASC-managed or not.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteContainer {
    pub id: String,
    pub names: Vec<String>,
    pub image: String,
    pub image_id: String,
    pub state: String,
    pub status: String,
    pub created: i64,
    pub ports: Vec<RemoteContainerPort>,
    #[serde(default)]
    pub labels: std::collections::HashMap<String, String>,
    /// Set when the container is the runtime of an installed ASC app.
    pub app_id: Option<String>,
    pub app_uuid: Option<String>,
    pub compose_project: Option<String>,
    pub compose_service: Option<String>,
    pub size_rw: Option<u64>,
    pub size_root_fs: Option<u64>,
    #[serde(default)]
    pub networks: Vec<String>,
    #[serde(default)]
    pub mounts: Vec<RemoteContainerMount>,
}

/// One container's live resource usage.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteContainerStats {
    pub id: String,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    /// `None` when the container has no memory limit.
    pub memory_limit_bytes: Option<u64>,
    pub network_rx_bytes: Option<u64>,
    pub network_tx_bytes: Option<u64>,
    pub block_read_bytes: Option<u64>,
    pub block_write_bytes: Option<u64>,
}

/// One real listening port on the host, merged with Docker/app
/// attribution where the daemon could resolve it.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteListeningPort {
    pub port: u16,
    pub protocol: String,
    pub address: String,
    pub family: String,
    pub pid: Option<u32>,
    pub process: Option<String>,
    pub command: Option<String>,
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub app_id: Option<String>,
    pub app_uuid: Option<String>,
    pub declared_only: bool,
    pub is_daemon: bool,
}

/// One image on the host.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDockerImage {
    pub id: String,
    pub tags: Vec<String>,
    pub size_bytes: u64,
    pub created: i64,
    #[serde(default)]
    pub labels: std::collections::HashMap<String, String>,
    pub dangling: bool,
    pub asc_protected: bool,
    pub protected_reason: Option<String>,
}

/// One named volume on the host.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDockerVolume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub created_at: Option<i64>,
    #[serde(default)]
    pub labels: std::collections::HashMap<String, String>,
    pub ref_count: Option<i32>,
    pub size_bytes: Option<u64>,
    pub asc_protected: bool,
    pub protected_reason: Option<String>,
}

/// One network on the host, inventory-only.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDockerNetwork {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub created: Option<i64>,
    #[serde(default)]
    pub labels: std::collections::HashMap<String, String>,
}

/// One `docker system df` category.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDiskUsageGroup {
    pub active_count: i64,
    pub total_count: i64,
    pub size_bytes: u64,
    pub reclaimable_bytes: u64,
}

/// `docker system df`'s four categories.
#[derive(Debug, Default, serde::Deserialize)]
pub struct RemoteDockerDiskUsage {
    pub images: RemoteDiskUsageGroup,
    pub containers: RemoteDiskUsageGroup,
    pub volumes: RemoteDiskUsageGroup,
    #[serde(rename = "buildCache")]
    pub build_cache: RemoteDiskUsageGroup,
}

/// One item a prune considered but did not remove.
#[derive(Debug, serde::Deserialize)]
pub struct RemotePruneSkip {
    pub name: String,
    pub reason: String,
}

/// Result of a prune, real run or dry run alike.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePruneResult {
    pub removed: Vec<String>,
    pub reclaimed_bytes: u64,
    pub skipped: Vec<RemotePruneSkip>,
}

/// One app's resource counters, mirroring `AppStats` of the in-process path.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteStats {
    pub id: String,
    pub kind: String,
    pub owner: String,
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub disk_bytes: u64,
    pub quota_disk_bytes: Option<u64>,
    pub disk_read_bytes: Option<u64>,
    pub disk_write_bytes: Option<u64>,
    pub net_rx_bytes: Option<u64>,
    pub net_tx_bytes: Option<u64>,
    pub disk_read_rate: Option<f64>,
    pub disk_write_rate: Option<f64>,
    pub net_rx_rate: Option<f64>,
    pub net_tx_rate: Option<f64>,
}

/// Result of creating an app backup through the local daemon API.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteBackup {
    pub name: String,
    pub storage: String,
    pub bytes: u64,
}

/// One published port of a compose service, as `GET /v1/apps/{id}/services`
/// reports it.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteServicePort {
    pub private_port: u16,
    #[serde(default)]
    pub public_port: Option<u16>,
    #[serde(default)]
    pub protocol: String,
}

/// One service of a docker compose app.
#[derive(Debug, serde::Deserialize)]
pub struct RemoteService {
    pub name: String,
    #[serde(default)]
    pub image: String,
    pub state: String,
    #[serde(default)]
    pub health: String,
    #[serde(default)]
    pub ports: Vec<RemoteServicePort>,
    #[serde(default)]
    pub replicas: u32,
}

/// Blocking client of the daemon's unix-socket API.
pub struct Daemon {
    socket: PathBuf,
    rt: tokio::runtime::Runtime,
}

impl Daemon {
    /// Connect to the daemon socket from the config: `Ok(None)` when no
    /// socket file exists (no daemon on this host — the CLI works
    /// in-process), `Err` when the socket exists but the daemon
    /// does not answer (stopped or hung service, stale file).
    pub fn connect(config: &Config) -> Result<Option<Self>> {
        let socket = config.api.socket.clone();
        if !socket.exists() {
            return Ok(None);
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("cannot build the client runtime")?;
        let client = Self { socket, rt };
        // One cheap round-trip up front: every later error is then a real
        // operation error, not a lazily-discovered connection problem.
        // `/v1/health` answers without touching any app; a daemon older
        // than it (404) is probed with `/v1/status` as before.
        let unreachable = || anyhow!(tf(Msg::DaemonUnreachable, client.socket.display()));
        match client
            .rt
            .block_on(client.roundtrip(Method::GET, "/v1/health", None))
        {
            Ok((status, _)) if status.is_success() => {}
            Ok((StatusCode::NOT_FOUND, _)) => {
                client
                    .request(Method::GET, "/v1/status", None)
                    .map_err(|_| unreachable())?;
            }
            _ => return Err(unreachable()),
        }
        Ok(Some(client))
    }

    /// `asc db status` through the daemon (root only).
    pub fn db_status(&self) -> Result<crate::daemon::apps::index::IndexStatus> {
        let json = self.request(Method::GET, "/v1/db", None)?;
        serde_json::from_value(json["db"].clone())
            .context("malformed database status from the daemon")
    }

    /// `asc db verify` through the daemon (root only).
    pub fn db_verify(&self) -> Result<crate::daemon::apps::index::VerifyReport> {
        let json = self.request(Method::POST, "/v1/db/verify", None)?;
        serde_json::from_value(json["verify"].clone())
            .context("malformed verify report from the daemon")
    }

    /// `asc db rebuild` through the daemon (root only).
    pub fn db_rebuild(&self) -> Result<crate::daemon::apps::index::RebuildReport> {
        let json = self.request(Method::POST, "/v1/db/rebuild", None)?;
        serde_json::from_value(json["rebuild"].clone())
            .context("malformed rebuild report from the daemon")
    }

    /// Web server API passthrough: the CLI renders the JSON the
    /// daemon returns, the same shape the in-process path serializes.
    pub fn web(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let method = Method::from_bytes(method.as_bytes()).context("bad HTTP method")?;
        self.request(method, path, body)
    }

    /// `(daemon version, apps running, apps total)`.
    pub fn status(&self) -> Result<(String, u64, u64)> {
        let json = self.request(Method::GET, "/v1/status", None)?;
        Ok((
            json["version"].as_str().unwrap_or("-").to_string(),
            json["apps_running"].as_u64().unwrap_or(0),
            json["apps_total"].as_u64().unwrap_or(0),
        ))
    }

    pub fn list(&self) -> Result<Vec<RemoteApp>> {
        let json = self.request(Method::GET, "/v1/apps", None)?;
        serde_json::from_value(json["apps"].clone()).context("malformed app list from the daemon")
    }

    pub fn info(&self, id: &str) -> Result<RemoteApp> {
        let json = self.request(Method::GET, &format!("/v1/apps/{id}"), None)?;
        serde_json::from_value(json["app"].clone()).context("malformed app info from the daemon")
    }

    /// Disk usage of one app, broken down by image/repository/data/volumes,
    /// together with the resolved app (`reference` may be a custom name).
    pub fn app_disk(&self, reference: &str) -> Result<(RemoteAppRef, DiskUsage)> {
        let json = self.request(Method::GET, &format!("/v1/apps/{reference}/disk"), None)?;
        let app = serde_json::from_value(json.clone()).context("malformed app from the daemon")?;
        let usage = serde_json::from_value(json).context("malformed disk usage from the daemon")?;
        Ok((app, usage))
    }

    /// Space taken by every app the caller may see, largest first,
    /// with the capacity of the filesystem holding the app store.
    pub fn disk_summary(&self) -> Result<RemoteDiskSummary> {
        let json = self.request(Method::GET, "/v1/disk", None)?;
        serde_json::from_value(json).context("malformed disk report from the daemon")
    }

    /// The ports one app publishes, with the resolved app.
    pub fn app_ports(&self, reference: &str) -> Result<(RemoteAppRef, Vec<PublishedPort>)> {
        let json = self.request(Method::GET, &format!("/v1/apps/{reference}/ports"), None)?;
        let ports = serde_json::from_value(json["ports"].clone())
            .context("malformed port list from the daemon")?;
        let app = serde_json::from_value(json).context("malformed app from the daemon")?;
        Ok((app, ports))
    }

    pub fn ports_summary(&self) -> Result<Vec<RemotePortsRow>> {
        let json = self.request(Method::GET, "/v1/ports", None)?;
        serde_json::from_value(json["apps"].clone())
            .context("malformed port report from the daemon")
    }

    /// Every container on the host, ASC-managed or not. Root
    /// context only — over the unix socket a non-root peer is refused.
    pub fn list_containers(&self, all: bool, with_size: bool) -> Result<Vec<RemoteContainer>> {
        let path = format!("/v1/docker/containers?all={all}&size={with_size}");
        let json = self.request(Method::GET, &path, None)?;
        // An older daemon has no such route and answers without
        // the key; say so plainly instead of blaming the payload shape.
        if json["containers"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerUnsupportedByDaemon));
        }
        serde_json::from_value(json["containers"].clone())
            .context("malformed container list from the daemon")
    }

    /// Live container resource usage; empty `ids` means every
    /// running container. The daemon samples twice ~500 ms apart once for
    /// the whole set, so this call takes about that long regardless of how
    /// many containers were asked about.
    pub fn container_stats(&self, ids: &[String]) -> Result<Vec<RemoteContainerStats>> {
        let path = if ids.is_empty() {
            "/v1/docker/stats".to_string()
        } else {
            format!("/v1/docker/stats?ids={}", ids.join(","))
        };
        let json = self.request(Method::GET, &path, None)?;
        if json["stats"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerUnsupportedByDaemon));
        }
        serde_json::from_value(json["stats"].clone())
            .context("malformed container stats from the daemon")
    }

    /// Real host listening-port inventory — what is actually
    /// bound, not what an app's settings merely declare.
    pub fn listening_ports(&self) -> Result<Vec<RemoteListeningPort>> {
        let json = self.request(Method::GET, "/v1/ports/listening", None)?;
        // An older daemon has no such route and answers without
        // the key; say so plainly instead of blaming the payload shape.
        if json["ports"].is_null() {
            anyhow::bail!("{}", t(Msg::PortsListeningUnsupportedByDaemon));
        }
        serde_json::from_value(json["ports"].clone())
            .context("malformed listening-port report from the daemon")
    }

    /// Every image on the host, ASC-owned or not. Root context only.
    pub fn list_images(&self) -> Result<Vec<RemoteDockerImage>> {
        let json = self.request(Method::GET, "/v1/docker/images", None)?;
        if json["images"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerInventoryUnsupportedByDaemon));
        }
        serde_json::from_value(json["images"].clone())
            .context("malformed image list from the daemon")
    }

    /// Every named volume on the host. Root context only.
    pub fn list_volumes(&self) -> Result<Vec<RemoteDockerVolume>> {
        let json = self.request(Method::GET, "/v1/docker/volumes", None)?;
        if json["volumes"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerInventoryUnsupportedByDaemon));
        }
        serde_json::from_value(json["volumes"].clone())
            .context("malformed volume list from the daemon")
    }

    /// Every network on the host, inventory-only. Root context only.
    pub fn list_networks(&self) -> Result<Vec<RemoteDockerNetwork>> {
        let json = self.request(Method::GET, "/v1/docker/networks", None)?;
        if json["networks"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerInventoryUnsupportedByDaemon));
        }
        serde_json::from_value(json["networks"].clone())
            .context("malformed network list from the daemon")
    }

    /// `docker system df`'s four categories. Root context only.
    pub fn docker_disk_usage(&self) -> Result<RemoteDockerDiskUsage> {
        let json = self.request(Method::GET, "/v1/docker/disk-usage", None)?;
        if json["images"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerInventoryUnsupportedByDaemon));
        }
        serde_json::from_value(json).context("malformed disk usage from the daemon")
    }

    /// Remove unused images/volumes/build cache, one item at a time.
    /// `target` is `"images"`, `"volumes"` or `"build_cache"`. Root context
    /// only.
    pub fn prune_docker(
        &self,
        target: &str,
        dry_run: bool,
        dangling_only: bool,
    ) -> Result<RemotePruneResult> {
        let body = serde_json::json!({
            "target": target,
            "dryRun": dry_run,
            "danglingOnly": dangling_only,
        });
        let json = self.request(Method::POST, "/v1/docker/prune", Some(body))?;
        if json["removed"].is_null() {
            anyhow::bail!("{}", t(Msg::DockerInventoryUnsupportedByDaemon));
        }
        serde_json::from_value(json).context("malformed prune result from the daemon")
    }

    /// Resource consumption per app. The daemon samples twice ~500 ms apart,
    /// so this call takes about that long.
    pub fn stats(&self) -> Result<Vec<RemoteStats>> {
        let json = self.request(Method::GET, "/v1/stats", None)?;
        serde_json::from_value(json["apps"].clone()).context("malformed stats from the daemon")
    }

    /// Latest daemon system sample. Kept as JSON because the MCP tool returns
    /// the API's complete, forward-compatible metric document.
    pub fn metrics(&self) -> Result<Value> {
        self.request(Method::GET, "/v1/metrics", None)
    }

    /// The original upgrade route remains available on older daemons.
    pub fn upgrade(&self, reference: &str, version: Option<&str>) -> Result<pkg::UpgradeOutcome> {
        let json = self.request(
            Method::POST,
            &format!("/v1/apps/{reference}/upgrade"),
            Some(serde_json::json!({ "version": version })),
        )?;
        Ok(upgrade_outcome(reference, &json))
    }

    /// Never retry a scoped request as an ordinary full upgrade. An old
    /// daemon would ignore the new fields on its original route.
    pub fn upgrade_scoped(
        &self,
        reference: &str,
        version: Option<&str>,
        target: &pkg::UpgradeRef,
        mode: &pkg::UpgradeMode,
    ) -> Result<pkg::UpgradeOutcome> {
        let mut body = match mode {
            pkg::UpgradeMode::Full => serde_json::json!({"mode": "full"}),
            pkg::UpgradeMode::PullOnly => serde_json::json!({"mode": "pull_only"}),
            pkg::UpgradeMode::Services(names) => {
                serde_json::json!({"mode": "services", "services": names})
            }
        };
        match target {
            pkg::UpgradeRef::Spec => {}
            pkg::UpgradeRef::Branch(branch) => body["branch"] = branch.as_str().into(),
            pkg::UpgradeRef::Tag(tag) => body["tag"] = tag.as_str().into(),
        }
        if let Some(version) = version {
            body["version"] = version.into();
        }
        let path = format!("/v1/apps/{reference}/upgrade-scoped");
        let (status, bytes) = self
            .rt
            .block_on(self.roundtrip_bytes(Method::POST, &path, Some(body)))
            .with_context(|| format!("cannot reach the daemon at {}", self.socket.display()))?;
        // An unknown REST route can reach the old daemon's gRPC fallback,
        // which returns HTTP 200 with grpc-status 12 and an empty body.
        let json: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        if status == StatusCode::NOT_FOUND && json.is_null() {
            bail!(t(Msg::UpgradeScopedUnsupported));
        }
        if !status.is_success() {
            return Err(typed_error(&json));
        }
        let valid = match json["up_to_date"].as_bool() {
            Some(true) => json["version"].is_string(),
            Some(false) => {
                json["to"].is_string() && (json["from"].is_null() || json["from"].is_string())
            }
            None => false,
        };
        if !valid || !json["id"].is_string() {
            bail!(t(Msg::UpgradeScopedUnsupported));
        }
        Ok(upgrade_outcome(reference, &json))
    }

    /// Rebuild an app without changing its version: `service` narrows a
    /// compose app to one service, `pull_source` fetches the ref the app
    /// follows first. The daemon fetches with its own git credentials.
    pub fn rebuild(
        &self,
        reference: &str,
        service: Option<&str>,
        pull_source: bool,
    ) -> Result<pkg::RebuildOutcome> {
        let body = serde_json::json!({ "service": service, "pull_source": pull_source });
        let json = self.request(
            Method::POST,
            &format!("/v1/apps/{reference}/rebuild"),
            Some(body),
        )?;
        let strings = |key: &str| {
            json[key]
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(pkg::RebuildOutcome {
            id: json["id"].as_str().unwrap_or(reference).to_string(),
            services: strings("services"),
            from_commit: json["from_commit"].as_str().map(str::to_string),
            to_commit: json["to_commit"].as_str().map(str::to_string),
            source_updated: json["source_updated"].as_bool().unwrap_or(false),
            running: json["running"].as_bool().unwrap_or(false),
        })
    }

    /// `true` when the app was already running (idempotent call). `force`
    /// starts it even without answers to its required setup questions.
    pub fn start(&self, id: &str, force: bool) -> Result<bool> {
        let json = self.request(Method::POST, &lifecycle_path(id, "start", force), None)?;
        Ok(json["already_running"].as_bool().unwrap_or(false))
    }

    /// `true` when the app was already stopped.
    pub fn stop(&self, id: &str) -> Result<bool> {
        let json = self.request(Method::POST, &format!("/v1/apps/{id}/stop"), None)?;
        Ok(json["already_stopped"].as_bool().unwrap_or(false))
    }

    /// `true` when the app was already stopped.
    pub fn kill(&self, id: &str) -> Result<bool> {
        let json = self.request(Method::POST, &format!("/v1/apps/{id}/kill"), None)?;
        Ok(json["already_stopped"].as_bool().unwrap_or(false))
    }

    /// `force` as in [`Self::start`].
    pub fn restart(&self, id: &str, force: bool) -> Result<()> {
        self.request(Method::POST, &lifecycle_path(id, "restart", force), None)?;
        Ok(())
    }

    /// The app's log tail; `service` — one service of a docker compose app.
    pub fn logs(
        &self,
        id: &str,
        tail: usize,
        timestamps: bool,
        service: Option<&str>,
    ) -> Result<String> {
        let mut path = format!("/v1/apps/{id}/logs?tail={tail}&timestamps={timestamps}");
        if let Some(service) = service {
            path.push_str(&format!("&service={service}"));
        }
        let json = self.request(Method::GET, &path, None)?;
        Ok(json["logs"].as_str().unwrap_or_default().to_string())
    }

    /// The services of a docker compose app.
    pub fn services(&self, id: &str) -> Result<Vec<RemoteService>> {
        let json = self.request(Method::GET, &format!("/v1/apps/{id}/services"), None)?;
        serde_json::from_value(json["services"].clone())
            .context("malformed service list from the daemon")
    }

    /// `start|stop|restart|kill` one service of a docker compose app.
    pub fn control_service(&self, id: &str, service: &str, action: &str) -> Result<RemoteService> {
        let json = self.request(
            Method::POST,
            &format!("/v1/apps/{id}/services/{service}/{action}"),
            None,
        )?;
        serde_json::from_value(json["service"].clone()).context("malformed service from the daemon")
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.request(Method::DELETE, &format!("/v1/apps/{id}"), None)?;
        Ok(())
    }

    /// Local-only, UDS peer-authorized backup operations used by `asc mcp`.
    pub fn backup_list(&self, id: &str) -> Result<Vec<String>> {
        let json = self.request(Method::GET, &format!("/v1/local/apps/{id}/backups"), None)?;
        serde_json::from_value(json["backups"].clone())
            .context("malformed backup list from the daemon")
    }

    pub fn backup_create(&self, id: &str) -> Result<RemoteBackup> {
        let json = self.request(Method::POST, &format!("/v1/local/apps/{id}/backups"), None)?;
        serde_json::from_value(json).context("malformed backup response from the daemon")
    }

    pub fn backup_restore(&self, id: &str, name: &str) -> Result<()> {
        self.request(
            Method::POST,
            &format!("/v1/local/apps/{id}/backups/{name}"),
            None,
        )?;
        Ok(())
    }

    pub fn backup_prune(&self, id: &str, keep: u32) -> Result<Vec<String>> {
        let json = self.request(
            Method::DELETE,
            &format!("/v1/local/apps/{id}/backups"),
            Some(serde_json::json!({ "keep": keep })),
        )?;
        serde_json::from_value(json["removed"].clone())
            .context("malformed backup prune response from the daemon")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn install(
        &self,
        spec: &str,
        source: Option<&str>,
        name: Option<&str>,
        branch: Option<&str>,
        tag: Option<&str>,
        path: Option<&str>,
        stack_app: Option<&str>,
        license_ack: bool,
        image_choice: Option<crate::daemon::apps::ImageSource>,
        force: bool,
        install_method: Option<pkg::InstallMethod>,
    ) -> Result<pkg::InstallOutcome> {
        let body = serde_json::json!({
            "spec": spec,
            "source": source,
            "name": name,
            "branch": branch,
            "tag": tag,
            "path": path,
            "stack_app": stack_app,
            "license_ack": license_ack,
            "image_choice": image_choice,
            "force": force,
            "install_method": install_method,
        });
        let json = self.request(Method::POST, "/v1/apps", Some(body))?;
        let report = |v: &Value| pkg::InstallReport {
            id: v["id"].as_str().unwrap_or_default().to_string(),
            version: v["version"].as_str().unwrap_or_default().to_string(),
        };
        let apps = json["apps"].as_array().cloned().unwrap_or_default();
        let skipped: Vec<String> = json["skipped"]
            .as_array()
            .map(|s| {
                s.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if apps.is_empty() && skipped.is_empty() {
            return Ok(pkg::InstallOutcome::App(report(&json)));
        }
        Ok(pkg::InstallOutcome::Stack {
            stack: json["id"].as_str().unwrap_or_default().to_string(),
            installed: apps.iter().map(report).collect(),
            skipped,
        })
    }

    /// The install methods the daemon's host can install a repository with,
    /// in detection order — a sparse inspect, nothing is installed.
    pub fn installable_methods(
        &self,
        git_url: &str,
        branch: Option<&str>,
        tag: Option<&str>,
        path: Option<&str>,
    ) -> Result<Vec<pkg::DetectedMethod>> {
        let body = serde_json::json!({
            "git_url": git_url,
            "branch": branch,
            "tag": tag,
            "path": path,
        });
        let json = self.request(Method::POST, "/v1/packages/inspect", Some(body))?;
        Ok(installable_from_json(&json))
    }

    /// An app's settings schema and current values. The editor
    /// then runs entirely in the CLI, exactly as it does in-process — only
    /// the reading and the writing move to the daemon, which is the half a
    /// user without access to the system app tree cannot do themselves.
    pub fn settings(&self, id: &str) -> Result<(Option<SettingsFile>, SettingValues)> {
        let json = self.request(Method::GET, &format!("/v1/apps/{id}/settings"), None)?;
        let file: Option<SettingsFile> = serde_json::from_value(json["settings"].clone())
            .context("malformed settings schema from the daemon")?;
        let values = match json["values"].clone() {
            Value::Object(map) => SettingValues::from_map(map),
            Value::Null => SettingValues::default(),
            other => bail!("malformed setting values from the daemon: {other}"),
        };
        Ok((file, values))
    }

    /// Persist the edited values; the daemon validates them against the
    /// app's own schema before writing.
    pub fn save_settings(&self, id: &str, values: &SettingValues) -> Result<()> {
        let body = serde_json::json!({ "values": values.as_map() });
        self.request(Method::PUT, &format!("/v1/apps/{id}/settings"), Some(body))?;
        Ok(())
    }

    /// A one-time console token for `id` (`"logs"` or `"attach"`). Issued
    /// only for an app the caller may manage, and consumed by the first
    /// `/v1/console` connection that presents it.
    pub fn console_token(&self, id: &str, session: &str) -> Result<String> {
        let body = serde_json::json!({ "session": session });
        let json = self.request(
            Method::POST,
            &format!("/v1/apps/{id}/console-token"),
            Some(body),
        )?;
        json["token"]
            .as_str()
            .map(str::to_string)
            .context("the daemon issued no console token")
    }

    // ── API tokens ──
    //
    // Reached over the unix socket, where the peer uid is the authorization:
    // these calls carry no bearer token and the daemon requires the peer to
    // be root for everything but the status read.

    /// Token state without any token material: kind, live access tokens,
    /// rotation window, and the primary's truncated digest.
    pub fn token_status(&self) -> Result<Value> {
        self.request(Method::GET, "/v1/token", None)
    }

    /// The primary token itself. Root only, socket only — this is the value
    /// the platform stores, and the recovery path when a rotation is lost.
    pub fn primary_token(&self) -> Result<String> {
        // The API never returns the primary over HTTP: reading the file is
        // the point, and the socket call above only proves the daemon agrees
        // this caller may see it.
        self.token_status()?;
        let path = crate::daemon::api::api_token_path();
        std::fs::read_to_string(&path)
            .map(|raw| raw.trim().to_string())
            .with_context(|| format!("cannot read token file {}", path.display()))
    }

    /// Mint a short-lived access token. `(token, expires_at)`.
    pub fn issue_access_token(&self, ttl_secs: Option<u64>, label: &str) -> Result<(String, i64)> {
        let body = serde_json::json!({ "ttl_secs": ttl_secs, "label": label });
        let json = self.request(Method::POST, "/v1/token/access", Some(body))?;
        let token = json["token"]
            .as_str()
            .map(str::to_string)
            .context("the daemon issued no access token")?;
        Ok((token, json["expires_at"].as_i64().unwrap_or_default()))
    }

    /// Kill every live access token; returns how many were dropped.
    pub fn revoke_access_tokens(&self) -> Result<u64> {
        let json = self.request(Method::DELETE, "/v1/token/access", None)?;
        Ok(json["revoked"].as_u64().unwrap_or_default())
    }

    /// Replace the primary token. Returns `(new token, grace_until)`.
    pub fn rotate_primary_token(&self, grace_secs: Option<u64>) -> Result<(String, Option<i64>)> {
        let body = serde_json::json!({ "grace_secs": grace_secs });
        let json = self.request(Method::POST, "/v1/token/rotate", Some(body))?;
        let token = json["token"]
            .as_str()
            .map(str::to_string)
            .context("the daemon returned no new token")?;
        Ok((token, json["grace_until"].as_i64()))
    }

    /// Attach to an app's console through the daemon: the daemon
    /// holds the Docker connection, so this works for a user who is not in
    /// the `docker` group and cannot read the system app tree. The terminal's
    /// stdin goes to the app, the app's output to stdout — the same contract
    /// as the in-process attach, and the same shared session the browser
    /// console joins (all clients of one app see the same live output).
    ///
    /// Returns when the app stops, the socket closes or stdin reaches EOF.
    pub fn attach(&self, id: &str) -> Result<()> {
        let token = self.console_token(id, "attach")?;
        self.rt.block_on(self.attach_loop(&token))
    }

    async fn attach_loop(&self, token: &str) -> Result<()> {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.socket))
            .await
            .context("connection timed out")?
            .with_context(|| format!("cannot reach the daemon at {}", self.socket.display()))?;
        // The host is meaningless over a unix socket, but the handshake
        // needs a syntactically valid ws:// URL to derive its headers from.
        let url = format!("ws://asc-daemon/v1/console?token={token}");
        let (mut socket, _) = tokio_tungstenite::client_async(url, stream)
            .await
            .context("cannot open the console session")?;

        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut buf = [0u8; 4096];
        loop {
            tokio::select! {
                frame = socket.next() => match frame {
                    Some(Ok(Message::Binary(data))) => {
                        stdout.write_all(&data).await?;
                        stdout.flush().await?;
                    }
                    // The console reports its own failures as text before
                    // closing (app stopped, attach unsupported).
                    Some(Ok(Message::Text(text))) => {
                        if let Some(err) = text.strip_prefix("error: ") {
                            bail!("{err}");
                        }
                        stdout.write_all(text.as_bytes()).await?;
                        stdout.flush().await?;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(err).context("console session failed"),
                },
                read = stdin.read(&mut buf) => match read? {
                    0 => break, // stdin closed: detach, the app keeps running
                    n => socket.send(Message::Binary(buf[..n].to_vec().into())).await?,
                },
            }
        }
        socket.close(None).await.ok();
        Ok(())
    }

    /// One request/response round-trip; non-2xx responses become errors,
    /// with the typed install errors reconstructed from their payloads.
    fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let (status, json) = self
            .rt
            .block_on(self.roundtrip(method, path, body))
            .with_context(|| format!("cannot reach the daemon at {}", self.socket.display()))?;
        if status.is_success() {
            return Ok(json);
        }
        Err(typed_error(&json))
    }

    async fn roundtrip(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let (status, bytes) = self.roundtrip_bytes(method, path, body).await?;
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).context("malformed JSON from the daemon")?
        };
        Ok((status, json))
    }

    async fn roundtrip_bytes(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes)> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.socket))
            .await
            .context("connection timed out")??;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .context("HTTP handshake failed")?;
        // The connection task finishes when the response body is done.
        tokio::spawn(conn);

        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "asc-daemon");
        // Attribution hint for `sudo asc ...` — meaningful (and honored)
        // only when the peer is root; see UserContext::from_peer.
        if let Ok(uid) = std::env::var("SUDO_UID") {
            request = request.header(SUDO_UID_HEADER, uid);
        }
        if let Ok(user) = std::env::var("SUDO_USER") {
            request = request.header(SUDO_USER_HEADER, user);
        }
        let request = match body {
            Some(json) => request
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(serde_json::to_vec(&json)?)))?,
            None => request.body(Full::new(Bytes::new()))?,
        };
        let response = sender.send_request(request).await?;
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        Ok((status, bytes))
    }
}

fn upgrade_outcome(reference: &str, json: &Value) -> pkg::UpgradeOutcome {
    let id = json["id"].as_str().unwrap_or(reference).to_string();
    if json["up_to_date"].as_bool().unwrap_or(false) {
        return pkg::UpgradeOutcome::UpToDate {
            id,
            version: json["version"].as_str().unwrap_or_default().to_string(),
        };
    }
    pkg::UpgradeOutcome::Upgraded {
        id,
        from: json["from"].as_str().map(str::to_string),
        to: json["to"].as_str().unwrap_or_default().to_string(),
        // Absent from an older daemon's answer: the CLI then
        // prints the versions alone, as it did before.
        from_commit: json["from_commit"].as_str().map(str::to_string),
        to_commit: json["to_commit"].as_str().map(str::to_string),
    }
}

/// `/v1/apps/{id}/<action>`, with `?force=true` for a forced start or
/// restart (DMN-164).
fn lifecycle_path(id: &str, action: &str, force: bool) -> String {
    let query = if force { "?force=true" } else { "" };
    format!("/v1/apps/{id}/{action}{query}")
}

/// The `supported` methods of a `POST /v1/packages/inspect` answer. A kind
/// this CLI does not know (a newer daemon) is skipped rather than failing
/// the whole answer.
fn installable_from_json(json: &Value) -> Vec<pkg::DetectedMethod> {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    json["methods"]
        .as_array()
        .map(|methods| {
            methods
                .iter()
                .filter(|m| m["supported"].as_bool().unwrap_or(false))
                .filter_map(|m| {
                    Some(pkg::DetectedMethod {
                        kind: serde_json::from_value(m["kind"].clone()).ok()?,
                        files: strings(&m["files"]),
                        items: strings(&m["items"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Rebuild the typed install errors from the structured REST payload, so
/// the CLI's downcast-based recoveries (license consent, source pick) see
/// the same error types as the in-process path. Everything else surfaces
/// as a plain error carrying the daemon's message.
fn typed_error(json: &Value) -> anyhow::Error {
    if let Some(required) = json.get("auth_required") {
        return anyhow::Error::new(pkg::auth::AuthRequired {
            url: required["url"].as_str().unwrap_or_default().to_string(),
        });
    }
    if let Some(license) = json.get("license_required") {
        return anyhow::Error::new(pkg::LicenseRequired {
            package: license["package"].as_str().unwrap_or_default().to_string(),
            source: license["source"].as_str().unwrap_or_default().to_string(),
            git: license["git"].as_str().unwrap_or_default().to_string(),
            license: license["license"].as_str().unwrap_or_default().to_string(),
        });
    }
    if let Some(not_met) = json.get("requirements_not_met") {
        return anyhow::Error::new(pkg::RequirementsNotMet {
            app: not_met["app"].as_str().unwrap_or_default().to_string(),
            shortages: not_met["shortages"]
                .as_array()
                .map(|list| {
                    list.iter()
                        .map(|s| pkg::Shortage {
                            resource: s["resource"].as_str().unwrap_or_default().to_string(),
                            need: s["need"].as_str().unwrap_or_default().to_string(),
                            have: s["have"].as_str().unwrap_or_default().to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    if let Some(ambiguous) = json.get("ambiguous") {
        return anyhow::Error::new(pkg::AmbiguousPackage {
            name: ambiguous["name"].as_str().unwrap_or_default().to_string(),
            candidates: ambiguous["candidates"]
                .as_array()
                .map(|list| {
                    list.iter()
                        .map(|c| {
                            (
                                c["source"].as_str().unwrap_or_default().to_string(),
                                c["git"].as_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    if let Some(choice) = json.get("version_choice") {
        let strings = |key: &str| {
            choice[key]
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        return anyhow::Error::new(pkg::VersionChoiceRequired {
            package: choice["package"].as_str().unwrap_or_default().to_string(),
            source: choice["source"].as_str().map(str::to_string),
            tags: strings("tags"),
            branches: strings("branches"),
        });
    }
    if let Some(choice) = json.get("image_choice") {
        return anyhow::Error::new(pkg::ImageChoiceRequired {
            package: choice["package"].as_str().unwrap_or_default().to_string(),
            image: choice["image"].as_str().unwrap_or_default().to_string(),
            build: choice["build"].as_str().unwrap_or_default().to_string(),
        });
    }
    if let Some(pending) = json.get("setup_incomplete") {
        return anyhow::Error::new(crate::daemon::apps::SetupIncomplete {
            app: pending["app"].as_str().unwrap_or_default().to_string(),
            settings: pending["settings"]
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    match json.get("error").and_then(|e| e.as_str()) {
        Some(msg) => anyhow!("{msg}"),
        None => anyhow!("daemon request failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_answer_keeps_only_installable_known_methods() {
        let methods = installable_from_json(&serde_json::json!({
            "kind": "unknown",
            "name": "repo",
            "methods": [
                { "kind": "docker_compose", "files": ["compose.yml"],
                  "items": ["web", "db"], "supported": true },
                { "kind": "swarm", "files": ["compose.yml"], "items": [],
                  "supported": false },
                { "kind": "nomad", "files": ["job.hcl"], "items": [],
                  "supported": true },
                { "kind": "dockerfile", "files": ["Dockerfile"], "items": [],
                  "supported": true },
            ],
        }));
        let kinds: Vec<_> = methods.iter().map(|m| m.kind).collect();
        assert_eq!(
            kinds,
            [
                pkg::InstallMethod::DockerCompose,
                pkg::InstallMethod::Dockerfile
            ]
        );
        assert_eq!(methods[0].items, ["web", "db"]);
        assert!(installable_from_json(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn typed_errors_are_reconstructed() {
        let err = typed_error(&serde_json::json!({
            "error": "license required",
            "license_required": {
                "package": "cs2", "source": "official",
                "git": "https://example.com/cs2", "license": "MIT",
            },
        }));
        let license = err.downcast_ref::<pkg::LicenseRequired>().unwrap();
        assert_eq!(license.package, "cs2");
        assert_eq!(license.license, "MIT");

        let err = typed_error(&serde_json::json!({
            "error": "ambiguous",
            "ambiguous": { "name": "nginx", "candidates": [
                { "source": "official", "git": "https://a" },
                { "source": "fork", "git": "https://b" },
            ]},
        }));
        let ambiguous = err.downcast_ref::<pkg::AmbiguousPackage>().unwrap();
        assert_eq!(ambiguous.candidates.len(), 2);
        assert_eq!(ambiguous.candidates[1].0, "fork");

        let err = typed_error(&serde_json::json!({
            "error": "pick a version",
            "version_choice": {
                "package": "nginx", "source": "official",
                "tags": ["v1.28.0", "v1.27.0"], "branches": ["main"],
            },
        }));
        let choice = err.downcast_ref::<pkg::VersionChoiceRequired>().unwrap();
        assert_eq!(choice.package, "nginx");
        assert_eq!(choice.source.as_deref(), Some("official"));
        assert_eq!(choice.tags, vec!["v1.28.0", "v1.27.0"]);
        assert_eq!(choice.branches, vec!["main"]);

        let err = typed_error(&serde_json::json!({
            "error": "not enough resources",
            "requirements_not_met": {
                "app": "cs2",
                "shortages": [
                    { "resource": "CPU", "need": "2", "have": "1" },
                ],
            },
        }));
        let not_met = err.downcast_ref::<pkg::RequirementsNotMet>().unwrap();
        assert_eq!(not_met.app, "cs2");
        assert_eq!(not_met.shortages.len(), 1);
        assert_eq!(not_met.shortages[0].resource, "CPU");

        // a private repository reported by the daemon must arrive
        // as the same typed error the in-process clone raises, so the CLI's
        // interactive auth setup runs on both paths.
        let err = typed_error(&serde_json::json!({
            "error": "authorization required",
            "auth_required": { "url": "https://github.com/org/private" },
        }));
        let required = err.downcast_ref::<pkg::auth::AuthRequired>().unwrap();
        assert_eq!(required.url, "https://github.com/org/private");

        let err = typed_error(&serde_json::json!({ "error": "boom" }));
        assert_eq!(err.to_string(), "boom");
    }
}
