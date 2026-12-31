//! REST transport (JSON over HTTP) — the same operations as the gRPC
//! services, mapped onto resource routes (see docs/api.md). Field names and
//! semantics mirror the proto messages so the two transports never diverge.

use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::ApiState;
use super::console::SessionType;
use super::tokens;
use crate::daemon::apps::{AppStatus, Outcome, RuntimeState, UserContext};
use crate::daemon::files;
use crate::daemon::pkg;
use crate::daemon::pkg::InstallOutcome;
use crate::daemon::users;

pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/status", get(status))
        .route("/v1/db", get(db_status))
        .route("/v1/db/verify", post(db_verify))
        .route("/v1/db/rebuild", post(db_rebuild))
        .route("/v1/system/reboot", post(reboot_system))
        .route("/v1/metrics", get(system_metrics))
        .route("/v1/metrics/history", get(metrics_history))
        // Sampling cadences.
        .route(
            "/v1/monitor/settings",
            get(monitor_settings).put(set_monitor_settings),
        )
        .route("/v1/network/interfaces", get(network_interfaces))
        .route("/v1/hardware", get(hardware))
        // Real host listening-port inventory, see
        // docs/monitoring.md — distinct from /v1/ports above, which reports
        // what apps *declare*, not what is actually bound.
        .route("/v1/ports/listening", get(listening_ports))
        // Host processes and signals.
        .route("/v1/processes", get(list_processes))
        .route("/v1/processes/{pid}/signal", post(signal_process))
        .route("/v1/apps", get(list_apps).post(install_app))
        // Read a repository without installing it — what `asc install`'s
        // method picker offers (gRPC: AppService.InspectPackage).
        .route("/v1/packages/inspect", post(inspect_package))
        // Apps-wide reports: the per-app routes below answer for
        // one app, these for every app the caller may see — the figures the
        // CLI cannot compute itself without reading the app tree.
        .route("/v1/disk", get(disk_summary))
        .route("/v1/ports", get(ports_summary))
        .route("/v1/stats", get(stats))
        .route("/v1/apps/{id}", get(get_app).delete(remove_app))
        .route("/v1/apps/{id}/disk", get(app_disk))
        // Image freshness and repull of a Docker app.
        .route("/v1/apps/{id}/image", get(app_image))
        .route("/v1/apps/{id}/repull", post(repull_app))
        .route("/v1/apps/{id}/ports", get(app_ports))
        .route("/v1/apps/{id}/upgrade", post(upgrade_app))
        .route("/v1/apps/{id}/upgrade-scoped", post(upgrade_app_scoped))
        // Rebuild without changing the version; the streamed sibling is
        // gRPC-only, like UpgradeAppStream.
        .route("/v1/apps/{id}/rebuild", post(rebuild_app))
        // Full copy of an installed app under a new id —
        // no streamed REST sibling; the platform's clone dialog uses the
        // gRPC CloneAppStream instead, the same split InstallApp/
        // InstallAppStream already has.
        .route("/v1/apps/{id}/clone", post(clone_app))
        .route("/v1/apps/{id}/name", put(rename_app))
        .route("/v1/apps/{id}/start", post(start_app))
        .route("/v1/apps/{id}/stop", post(stop_app))
        .route("/v1/apps/{id}/kill", post(kill_app))
        .route("/v1/apps/{id}/restart", post(restart_app))
        .route("/v1/apps/{id}/logs", get(app_logs))
        // Services of a docker compose app.
        .route("/v1/apps/{id}/services", get(app_services))
        .route(
            "/v1/apps/{id}/services/{service}/settings",
            get(app_service_settings).put(set_app_service_settings),
        )
        .route(
            "/v1/apps/{id}/services/{service}/{action}",
            post(control_app_service),
        )
        .route(
            "/v1/apps/{id}/settings",
            get(app_settings).put(set_app_settings),
        )
        .route("/v1/apps/{id}/console-token", post(console_token))
        // Docker host inventory (see
        // docs/app-management.md): the whole Engine, not just ASC's own
        // containers. Root context only, enforced in the service layer —
        // a container ASC did not create has no owner to authorize against.
        .route("/v1/docker/containers", get(list_containers))
        .route("/v1/docker/stats", get(container_stats))
        // Host inventory beyond containers and cleanup —
        // same root-only, service-layer-enforced pattern as the two above.
        .route("/v1/docker/images", get(list_images))
        .route("/v1/docker/volumes", get(list_volumes))
        .route("/v1/docker/networks", get(list_networks))
        .route("/v1/docker/disk-usage", get(docker_disk_usage))
        .route("/v1/docker/prune", post(prune_docker))
        // Lifecycle control over non-ASC containers and compose stacks
        // — ASC apps' own containers are refused with 409.
        .route("/v1/docker/control", post(control_container))
        // Logs and console of any container, ASC-owned or not (DMN-166).
        .route("/v1/docker/containers/{id}/logs", get(container_logs))
        .route(
            "/v1/docker/containers/{id}/console-token",
            post(container_console_token),
        )
        // Registry sources & credentials, pushed by the
        // platform — see docs/custom-registry.md, docs/package-manager.md.
        .route("/v1/sources", get(list_sources).put(replace_sources))
        .route(
            "/v1/credentials",
            get(list_credentials).post(upsert_credential),
        )
        .route("/v1/credentials/{pattern}", delete(remove_credential))
        // API tokens. Mounted here, so the CLI reaches them
        // over the unix socket too — `asc api token …` needs no bearer.
        .route("/v1/token", get(token_status))
        .route(
            "/v1/token/access",
            post(issue_access_token).delete(revoke_access_tokens),
        )
        .route("/v1/token/rotate", post(rotate_primary_token))
        .route("/v1/token/rotate/commit", post(commit_token_rotation))
        // Node filesystem access (see docs/files.md). Every handler
        // requires a root caller context (files::require_root, enforced in
        // the service layer) — unlike the rest of this API, a non-root
        // unix-socket peer is refused here. With an `app_id` query/body
        // field the call is app-scoped instead: only app
        // ownership is required, and the daemon confines every path to that
        // app's directory and private volumes — see
        // `ApiState::app_file_scope`.
        .route("/v1/files", get(list_directory))
        .route("/v1/files/stat", get(stat_path))
        .route("/v1/files/directory", post(create_directory))
        .route("/v1/files/move", post(move_path))
        .route("/v1/files/link", post(create_link))
        .route("/v1/files/copy", post(copy_path))
        .route("/v1/files/delete", post(delete_paths))
        .route("/v1/files/archive", post(create_archive))
        .route("/v1/files/extract", post(extract_archive))
        .route("/v1/files/attributes", post(set_path_attributes))
        .route("/v1/files/identities", get(list_system_identities))
        .route(
            "/v1/files/content",
            get(read_file_content).put(write_file_content),
        )
        // Local account management (see docs/user-management.md):
        // list local accounts (including root), create/delete, lock/unlock,
        // change shell, manage supplementary groups, and deploy an SSH
        // public key into an account's authorized_keys. Every handler
        // requires a root caller context, same as the files routes above.
        .route("/v1/users", get(list_users).post(create_user))
        .route("/v1/users/{name}", delete(delete_user))
        .route("/v1/users/{name}/locked", put(set_user_locked))
        .route("/v1/users/{name}/shell", put(set_user_shell))
        .route("/v1/users/{name}/groups", put(set_user_groups))
        .route(
            "/v1/users/{name}/authorized-keys",
            get(list_authorized_keys).post(add_authorized_key),
        )
        // Shares a path with the GET/POST route above under a different
        // method; the fingerprint travels in a JSON body rather than a
        // path/query param specifically to avoid URL-encoding a
        // `SHA256:...` value (its base64 alphabet includes `/`).
        .route(
            "/v1/users/{name}/authorized-keys",
            delete(remove_authorized_key_by_body),
        )
        .merge(super::rest_backups::routes())
        .merge(super::webserver::routes())
        .merge(super::firewall::routes())
        .merge(super::fail2ban::routes())
        .merge(super::wireguard::routes())
        .with_state(state)
}

/// anyhow errors → JSON error responses (404 for missing apps/packages).
///
/// The typed install errors keep their structure: a
/// client that can act on them — the CLI's consent prompt, the platform
/// UI's dialog — reads the payload instead of parsing the message.
pub(super) struct ApiError(anyhow::Error);

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self(err)
    }
}

impl From<tokens::TokenDenied> for ApiError {
    fn from(err: tokens::TokenDenied) -> Self {
        Self(err.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let msg = format!("{:#}", self.0);
        if let Some(required) = self.0.downcast_ref::<crate::daemon::pkg::LicenseRequired>() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "license_required": {
                        "package": required.package,
                        "source": required.source,
                        "git": required.git,
                        "license": required.license,
                    },
                })),
            )
                .into_response();
        }
        if let Some(not_met) = self
            .0
            .downcast_ref::<crate::daemon::pkg::RequirementsNotMet>()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "requirements_not_met": {
                        "app": not_met.app,
                        "shortages": not_met.shortages.iter().map(|s| {
                            serde_json::json!({ "resource": s.resource, "need": s.need, "have": s.have })
                        }).collect::<Vec<_>>(),
                    },
                })),
            )
                .into_response();
        }
        if let Some(ambiguous) = self
            .0
            .downcast_ref::<crate::daemon::pkg::AmbiguousPackage>()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "ambiguous": {
                        "name": ambiguous.name,
                        "candidates": ambiguous.candidates.iter().map(|(source, git)| {
                            serde_json::json!({ "source": source, "git": git })
                        }).collect::<Vec<_>>(),
                    },
                })),
            )
                .into_response();
        }
        if let Some(choice) = self
            .0
            .downcast_ref::<crate::daemon::pkg::VersionChoiceRequired>()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "version_choice": {
                        "package": choice.package,
                        "source": choice.source,
                        "tags": choice.tags,
                        "branches": choice.branches,
                    },
                })),
            )
                .into_response();
        }
        if let Some(choice) = self
            .0
            .downcast_ref::<crate::daemon::pkg::ImageChoiceRequired>()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "image_choice": {
                        "package": choice.package,
                        "image": choice.image,
                        "build": choice.build,
                    },
                })),
            )
                .into_response();
        }
        // The local database: root-only, or not in use on this node.
        if let Some(err) = self.0.downcast_ref::<crate::daemon::apps::index::DbError>() {
            use crate::daemon::apps::index::DbError as D;
            let status = match err {
                D::RootOnly => StatusCode::FORBIDDEN,
                D::Disabled => StatusCode::CONFLICT,
            };
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
        // Typed errors of the system modules (firewall, fail2ban).
        if let Some(err) = self.0.downcast_ref::<crate::daemon::exec::ModuleError>() {
            use crate::daemon::exec::ModuleError as M;
            let status = match err {
                M::Invalid(_) => StatusCode::BAD_REQUEST,
                M::Precondition(_) => StatusCode::CONFLICT,
                M::NotFound(_) => StatusCode::NOT_FOUND,
            };
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
        // Typed process errors, same mapping as the gRPC
        // `to_status` arm.
        if let Some(err) = self
            .0
            .downcast_ref::<crate::daemon::monitor::processes::ProcessError>()
        {
            use crate::daemon::monitor::processes::ProcessError as P;
            let status = match err {
                P::NotFound(_) => StatusCode::NOT_FOUND,
                P::Replaced(_) => StatusCode::CONFLICT,
                P::Protected { .. } | P::PermissionDenied(_) => StatusCode::FORBIDDEN,
                P::InvalidPid(_) => StatusCode::BAD_REQUEST,
                P::Io(..) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
        if self
            .0
            .downcast_ref::<crate::daemon::pkg::image::NotRepullable>()
            .is_some()
            || self.0.downcast_ref::<pkg::NotRebuildable>().is_some()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
        if let Some(pending) = self
            .0
            .downcast_ref::<crate::daemon::apps::SetupIncomplete>()
        {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "setup_incomplete": { "app": pending.app, "settings": pending.settings },
                })),
            )
                .into_response();
        }
        if let Some(owned) = self.0.downcast_ref::<super::ContainerOwnedByApp>() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "owned_by_app": { "container": owned.container, "app": owned.app_id },
                })),
            )
                .into_response();
        }
        // Typed file-operation errors: the file manager UI needs
        // "already exists" told apart from "the node is broken", and both
        // arrive here as one `anyhow::Error`.
        if let Some(err) = self.0.downcast_ref::<files::FileError>() {
            use files::FileError as F;
            let status = match err {
                F::NotFound(_) => StatusCode::NOT_FOUND,
                F::Exists(_) => StatusCode::CONFLICT,
                F::PermissionDenied(_) | F::Protected(_) | F::OutsideScope(_) => {
                    StatusCode::FORBIDDEN
                }
                F::InvalidPath(_) | F::InvalidArchive(_) | F::DestinationInsideSource { .. } => {
                    StatusCode::BAD_REQUEST
                }
                F::NotADirectory(_) | F::IsADirectory(_) | F::DirectoryNotEmpty(_) => {
                    StatusCode::CONFLICT
                }
                F::UnknownUser(_) | F::UnknownGroup(_) => StatusCode::BAD_REQUEST,
                F::Io(..) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
        // Typed account-management errors, same status mapping as
        // the gRPC `to_status` arm.
        if let Some(err) = self.0.downcast_ref::<users::UserError>() {
            use users::UserError as U;
            let status = match err {
                U::NotFound(_) => StatusCode::NOT_FOUND,
                U::AlreadyExists(_) => StatusCode::CONFLICT,
                U::Protected(_) => StatusCode::FORBIDDEN,
                U::InvalidInput(_) | U::UnknownGroup(_) => StatusCode::BAD_REQUEST,
                U::CommandFailed { .. } => StatusCode::CONFLICT,
                U::Io(..) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
        }
        // Token management attempted with something other than the primary.
        // 403, not 401: the credential is valid, the operation is
        // not open to it, and a client must not read this as "refresh me".
        if let Some(denied) = self.0.downcast_ref::<super::tokens::TokenDenied>() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": msg,
                    "token_denied": { "reason": denied.reason },
                })),
            )
                .into_response();
        }
        // The repository is private and nothing the caller configured opens
        // it. The URL travels structured so the CLI can offer the
        // token / ssh-key setup right there and retry, instead of leaving the
        // user to read an `asc auth add` hint out of a message.
        if let Some(required) = self
            .0
            .downcast_ref::<crate::daemon::pkg::auth::AuthRequired>()
        {
            // 409, not 401: on the TCP listener a 401 is what a bad bearer
            // token answers with, and the platform must not read "this
            // repository is private" as "my API token expired".
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": msg,
                    "auth_required": { "url": required.url },
                })),
            )
                .into_response();
        }
        let code = if msg.contains("not found") || msg.contains("не найдено") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        (code, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

#[derive(Serialize)]
struct AppJson {
    id: String,
    name: String,
    kind: &'static str,
    state: &'static str,
    version: Option<String>,
    source: Option<String>,
    owner: String,
    /// The package title when the app carries a custom name (then `name`
    /// is the custom name).
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// Registry install spec (`name` or `stack/app`) — what groups an app
    /// under its stack in `asc stacks`; absent for apps installed
    /// straight from a repository URL and for legacy installs.
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota: Option<crate::daemon::apps::meta::Quota>,
    /// Stable instance identity; absent for legacy installs.
    #[serde(skip_serializing_if = "Option::is_none")]
    uuid: Option<String>,
    /// A docker compose app's services (`name`, `state`, `health`); absent
    /// for every other kind.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    compose_services: Vec<serde_json::Value>,
}

fn to_json(status: &AppStatus) -> AppJson {
    AppJson {
        id: status.meta.id.clone(),
        uuid: status.meta.uuid.clone(),
        name: status.meta.display_name().to_string(),
        kind: status.meta.runtime.kind(),
        state: match status.state {
            RuntimeState::Running => "running",
            RuntimeState::Stopped => "stopped",
        },
        version: status.meta.version.clone(),
        source: status.meta.source.clone(),
        owner: status.meta.owner.name.clone(),
        title: status
            .meta
            .custom_name
            .is_some()
            .then(|| status.meta.name.clone()),
        package: status.meta.package.clone(),
        quota: status.meta.quota,
        compose_services: status
            .compose_services
            .iter()
            .map(|service| {
                serde_json::json!({
                    "name": service.name,
                    "state": service.state,
                    "health": service.health,
                })
            })
            .collect(),
    }
}

async fn reboot_system(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    resolved: Option<Extension<tokens::Resolved>>,
) -> Result<Response, ApiError> {
    tokens::require_primary(resolved.map(|Extension(r)| r), &ctx)?;
    state.reboot_system().await?;
    Ok(Json(serde_json::json!({ "accepted": true })).into_response())
}

/// Liveness for clients that only need to know the daemon answers (the CLI
/// before every command): no app list, no runtime queries — unlike
/// `/v1/status`, whose counters cost a pass over every app.
async fn health() -> Response {
    Json(serde_json::json!({
        "version": crate::VERSION,
        "status": "ok",
    }))
    .into_response()
}

async fn db_status(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let status = state.db_status(ctx).await?;
    Ok(Json(serde_json::json!({ "db": status })).into_response())
}

async fn db_verify(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let report = state.db_verify(ctx).await?;
    Ok(Json(serde_json::json!({ "verify": report })).into_response())
}

async fn db_rebuild(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let report = state.db_rebuild(ctx).await?;
    Ok(Json(serde_json::json!({ "rebuild": report })).into_response())
}

async fn status(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let (running, total) = state.status(ctx).await?;
    Ok(Json(serde_json::json!({
        "version": crate::VERSION,
        "apps_total": total,
        "apps_running": running,
        "capabilities": super::capabilities(&state.config.docker),
    }))
    .into_response())
}

/// Flat JSON mirroring `SystemMetrics` in the proto, so REST and gRPC
/// consumers see identical field names.
fn metrics_json(m: &crate::daemon::monitor::SystemMetrics) -> serde_json::Value {
    serde_json::json!({
        "timestamp": m.timestamp,
        "cpu_usage_percent": m.cpu.usage_percent,
        "cpu_cores": m.cpu.cores,
        "load1": m.cpu.load1,
        "load5": m.cpu.load5,
        "load15": m.cpu.load15,
        "mem_total": m.memory.total,
        "mem_used": m.memory.used,
        "mem_available": m.memory.available,
        "swap_total": m.memory.swap_total,
        "swap_used": m.memory.swap_used,
        "uptime_secs": m.uptime_secs,
        "disks": m.disks.iter().map(|d| serde_json::json!({
            "mount": d.mount,
            "filesystem": d.filesystem,
            "total": d.total,
            "used": d.used,
            "available": d.available,
        })).collect::<Vec<_>>(),
        "network": m.network.iter().map(|n| serde_json::json!({
            "interface": n.interface,
            "rx_bytes": n.rx_bytes,
            "tx_bytes": n.tx_bytes,
            "rx_errors": n.rx_errors,
            "tx_errors": n.tx_errors,
            "rx_bytes_per_sec": n.rx_bytes_per_sec,
            "tx_bytes_per_sec": n.tx_bytes_per_sec,
        })).collect::<Vec<_>>(),
        "gpus": m.gpus.iter().map(|g| serde_json::json!({
            "index": g.index,
            "vendor": g.vendor,
            "name": g.name,
            "utilization_percent": g.utilization_percent,
            "memory_total": g.memory_total,
            "memory_used": g.memory_used,
            "temperature_c": g.temperature_c,
            "power_watts": g.power_watts,
        })).collect::<Vec<_>>(),
        "disk_io": m.disk_io.iter().map(|d| serde_json::json!({
            "device": d.device,
            "read_bytes": d.read_bytes,
            "write_bytes": d.write_bytes,
            "read_bytes_per_sec": d.read_bytes_per_sec,
            "write_bytes_per_sec": d.write_bytes_per_sec,
            "io_ms": d.io_ms,
        })).collect::<Vec<_>>(),
        "temperatures": m.temperatures.iter().map(|t| serde_json::json!({
            "kind": t.kind,
            "device_id": t.device_id,
            "chip": t.chip,
            "label": t.label,
            "temperature_c": t.temperature_c,
            "max_c": t.max_c,
            "crit_c": t.crit_c,
        })).collect::<Vec<_>>(),
        "fans": m.fans.iter().map(|f| serde_json::json!({
            "chip": f.chip,
            "label": f.label,
            "rpm": f.rpm,
        })).collect::<Vec<_>>(),
    })
}

/// Flat JSON mirroring `NetworkInterface` in the proto.
fn interface_json(i: &crate::daemon::monitor::NetworkInterface) -> serde_json::Value {
    serde_json::json!({
        "name": i.name,
        "mac": i.mac,
        "mtu": i.mtu,
        "state": i.state,
        "is_loopback": i.is_loopback,
        "addresses": i.addresses.iter().map(|a| serde_json::json!({
            "address": a.address,
            "prefix_len": a.prefix_len,
            "family": a.family,
            "scope": a.scope,
        })).collect::<Vec<_>>(),
    })
}

async fn network_interfaces() -> Response {
    let interfaces = tokio::task::spawn_blocking(crate::daemon::monitor::network::list_interfaces)
        .await
        .unwrap_or_default();
    Json(serde_json::json!({
        "interfaces": interfaces.iter().map(interface_json).collect::<Vec<_>>(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct HardwareQuery {
    /// `?refresh=1` (or `true`) skips the ten-minute cache.
    #[serde(default)]
    refresh: Option<String>,
}

/// Hardware inventory, serialized straight from the monitor
/// module's structs: their field names are the proto's.
async fn hardware(Query(query): Query<HardwareQuery>) -> Response {
    let refresh = matches!(query.refresh.as_deref(), Some("1" | "true"));
    let info = tokio::task::spawn_blocking(move || {
        crate::daemon::monitor::hardware::hardware_info(refresh)
    })
    .await;
    match info {
        Ok(info) => Json(info).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Real host listening ports, merged with Docker/app attribution —
/// see `ApiState::listening_ports`.
async fn listening_ports(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let rows = state.listening_ports(ctx).await?;
    Ok(Json(serde_json::json!({
        "ports": rows.iter().map(|row| serde_json::json!({
            "port": row.port,
            "protocol": row.protocol,
            "address": row.address,
            "family": row.family,
            "pid": row.pid,
            "process": row.process,
            "command": row.command,
            "containerId": row.container_id,
            "containerName": row.container_name,
            "appId": row.app_id,
            "appUuid": row.app_uuid,
            "declaredOnly": row.declared_only,
            "isDaemon": row.is_daemon,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessesQuery {
    #[serde(default)]
    kernel_threads: bool,
}

/// Host processes, see `ApiState::list_processes`.
async fn list_processes(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<ProcessesQuery>,
) -> Result<Response, ApiError> {
    let list = state.list_processes(ctx, query.kernel_threads).await?;
    Ok(Json(serde_json::json!({
        "memoryTotalBytes": list.memory_total_bytes,
        "cpuCount": list.cpu_count,
        "processes": list.processes.iter().map(|row| {
            let p = &row.info;
            serde_json::json!({
                "pid": p.pid,
                "ppid": p.ppid,
                "name": p.name,
                "command": p.command,
                "uid": p.uid,
                "user": p.user,
                "state": p.state,
                "cpuPercent": p.cpu_percent,
                "rssBytes": p.rss_bytes,
                "virtualBytes": p.virtual_bytes,
                "threads": p.threads,
                "nice": p.nice,
                "startedAt": p.started_at,
                "startTicks": p.start_ticks,
                "kernelThread": p.kernel_thread,
                "containerId": p.container_id,
                "containerName": row.container_name,
                "appId": row.app_id,
                "appUuid": row.app_uuid,
                "protectedReason": p.protected_reason,
            })
        }).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Body of `POST /v1/processes/{pid}/signal`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalProcessBody {
    /// "term" | "kill" | "hup" | "int" | "stop" | "cont" | "usr1" | "usr2".
    signal: String,
    #[serde(default)]
    expected_start_ticks: Option<u64>,
}

/// Deliver a signal to one host process. Root context only.
async fn signal_process(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(pid): Path<u32>,
    Json(body): Json<SignalProcessBody>,
) -> Result<Response, ApiError> {
    let Some(signal) = crate::daemon::monitor::processes::Signal::from_wire(&body.signal) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "signal must be 'term', 'kill', 'hup', 'int', 'stop', 'cont', 'usr1' or 'usr2'",
            })),
        )
            .into_response());
    };
    state
        .signal_process(ctx, pid, signal, body.expected_start_ticks)
        .await?;
    Ok(Json(serde_json::json!({})).into_response())
}

async fn system_metrics(State(state): State<Arc<ApiState>>) -> Response {
    match state.monitor.latest() {
        Some(m) => Json(serde_json::json!({ "metrics": metrics_json(&m) })).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no metrics samples yet, retry shortly" })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    /// Maximum number of most recent samples; 0 or absent = the whole buffer.
    #[serde(default)]
    limit: usize,
}

async fn metrics_history(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    let samples: Vec<_> = state
        .monitor
        .history(query.limit)
        .iter()
        .map(metrics_json)
        .collect();
    Json(serde_json::json!({ "samples": samples })).into_response()
}

#[derive(Serialize)]
struct MonitorSettingsJson {
    interval_ms: u64,
    idle_interval_ms: u64,
}

impl From<crate::daemon::monitor::MonitorSettings> for MonitorSettingsJson {
    fn from(settings: crate::daemon::monitor::MonitorSettings) -> Self {
        Self {
            interval_ms: settings.interval_ms,
            idle_interval_ms: settings.idle_interval_ms,
        }
    }
}

#[derive(Deserialize)]
struct MonitorSettingsBody {
    #[serde(default)]
    interval_ms: Option<u64>,
    #[serde(default)]
    idle_interval_ms: Option<u64>,
}

async fn monitor_settings(State(state): State<Arc<ApiState>>) -> Response {
    Json(MonitorSettingsJson::from(state.monitor.settings())).into_response()
}

async fn set_monitor_settings(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<MonitorSettingsBody>,
) -> Result<Response, ApiError> {
    let settings = state
        .set_monitor_settings(ctx, body.interval_ms, body.idle_interval_ms)
        .await?;
    Ok(Json(MonitorSettingsJson::from(settings)).into_response())
}

async fn list_apps(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let apps = state.list_apps(ctx).await?;
    let apps: Vec<AppJson> = apps.iter().map(to_json).collect();
    Ok(Json(serde_json::json!({ "apps": apps })).into_response())
}

async fn get_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let status = state.get_app(ctx, id).await?;
    Ok(Json(serde_json::json!({ "app": to_json(&status) })).into_response())
}

async fn app_disk(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (meta, usage) = state.app_disk(ctx, id).await?;
    Ok(Json(serde_json::json!({
        // The resolved app: `id` in the path may have been a custom name.
        "id": meta.id,
        "name": meta.display_name(),
        "app_dir": usage.app_dir,
        "app_dir_bytes": usage.app_dir_bytes,
        "quota_bytes": usage.quota_bytes,
        "image_bytes": usage.image_bytes,
        "repository_bytes": usage.repository_bytes,
        "data_bytes": usage.data_bytes,
        "volumes": usage.volumes.iter().map(|v| serde_json::json!({
            "entry": v.entry,
            "path": v.path,
            "bytes": v.bytes,
            "shared": v.shared,
            "counted": v.counted,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// `asc disk` with no app: every visible app's footprint plus the capacity of
/// the filesystem the app store lives on.
async fn disk_summary(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let summary = state.disk_summary(ctx).await?;
    Ok(Json(serde_json::json!({
        "fs_total": summary.fs_total,
        "apps": summary.apps.iter().map(|app| serde_json::json!({
            "id": app.id,
            "name": app.name,
            "owner": app.owner,
            "bytes": app.bytes,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

async fn app_ports(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (meta, ports) = state.app_ports(ctx, id).await?;
    Ok(Json(serde_json::json!({
        "id": meta.id,
        "name": meta.display_name(),
        "ports": ports,
    }))
    .into_response())
}

async fn ports_summary(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let rows = state.ports_summary(ctx).await?;
    Ok(Json(serde_json::json!({
        "apps": rows.iter().map(|app| serde_json::json!({
            "id": app.id,
            "name": app.name,
            "owner": app.owner,
            "ports": app.ports,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Query of `GET /v1/docker/containers`.
#[derive(Deserialize)]
struct ContainersQuery {
    /// Include stopped containers, like `docker ps -a`.
    #[serde(default)]
    all: bool,
    /// Ask the Engine for container sizes. Off by default — it walks every
    /// container's writable layer.
    #[serde(default)]
    size: bool,
}

/// Every container on the host, ASC-managed or not. Root context only.
async fn list_containers(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<ContainersQuery>,
) -> Result<Response, ApiError> {
    let rows = state.list_containers(ctx, query.all, query.size).await?;
    Ok(Json(serde_json::json!({
        "containers": rows.iter().map(|row| serde_json::json!({
            "id": row.info.id,
            "names": row.info.names,
            "image": row.info.image,
            "imageId": row.info.image_id,
            "state": row.info.state,
            "status": row.info.status,
            "created": row.info.created,
            "ports": row.info.ports.iter().map(|port| serde_json::json!({
                "private": port.private,
                "public": port.public,
                "protocol": port.protocol,
                "ip": port.ip,
            })).collect::<Vec<_>>(),
            "labels": row.info.labels,
            "appId": row.app_id,
            "appUuid": row.app_uuid,
            "composeProject": row.info.compose_project,
            "composeService": row.info.compose_service,
            "sizeRw": row.info.size_rw,
            "sizeRootFs": row.info.size_root_fs,
            "networks": row.info.networks,
            "mounts": row.info.mounts.iter().map(|mount| serde_json::json!({
                "type": mount.kind,
                "name": mount.name,
                "source": mount.source,
                "destination": mount.destination,
                "rw": mount.rw,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Query of `GET /v1/docker/stats`.
#[derive(Deserialize)]
struct ContainerStatsQuery {
    /// Comma-separated container ids or names; absent = every running one.
    ids: Option<String>,
}

/// Live container resource usage. Costs the sampling window (~500 ms) per
/// call, once for the whole set — the CPU percentage is a delta of two
/// readings.
async fn container_stats(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<ContainerStatsQuery>,
) -> Result<Response, ApiError> {
    let ids = query
        .ids
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    let rows = state.list_container_stats(ctx, ids).await?;
    Ok(Json(serde_json::json!({
        "stats": rows.iter().map(|row| serde_json::json!({
            "id": row.id,
            "cpuPercent": row.cpu_percent,
            "memoryBytes": row.memory_bytes,
            "memoryLimitBytes": row.memory_limit_bytes,
            "networkRxBytes": row.net_rx_bytes,
            "networkTxBytes": row.net_tx_bytes,
            "blockReadBytes": row.block_read_bytes,
            "blockWriteBytes": row.block_write_bytes,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Every image on the host, ASC-owned or not. Root context only.
async fn list_images(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let rows = state.list_images(ctx).await?;
    Ok(Json(serde_json::json!({
        "images": rows.iter().map(|row| serde_json::json!({
            "id": row.id,
            "tags": row.tags,
            "sizeBytes": row.size_bytes,
            "created": row.created,
            "labels": row.labels,
            "dangling": row.dangling,
            "ascProtected": row.asc_protected,
            "protectedReason": row.protected_reason,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Every named volume on the host. Root context only.
async fn list_volumes(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let rows = state.list_volumes(ctx).await?;
    Ok(Json(serde_json::json!({
        "volumes": rows.iter().map(|row| serde_json::json!({
            "name": row.name,
            "driver": row.driver,
            "mountpoint": row.mountpoint,
            "createdAt": row.created_at,
            "labels": row.labels,
            "refCount": row.ref_count,
            "sizeBytes": row.size_bytes,
            "ascProtected": row.asc_protected,
            "protectedReason": row.protected_reason,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Every network on the host, inventory-only. Root context only.
async fn list_networks(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let rows = state.list_networks(ctx).await?;
    Ok(Json(serde_json::json!({
        "networks": rows.iter().map(|row| serde_json::json!({
            "id": row.id,
            "name": row.name,
            "driver": row.driver,
            "scope": row.scope,
            "internal": row.internal,
            "created": row.created,
            "labels": row.labels,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// `docker system df`'s four categories. Root context only.
async fn docker_disk_usage(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let usage = state.docker_disk_usage(ctx).await?;
    let group = |g: &super::DiskUsageGroupRow| {
        serde_json::json!({
            "activeCount": g.active_count,
            "totalCount": g.total_count,
            "sizeBytes": g.size_bytes,
            "reclaimableBytes": g.reclaimable_bytes,
        })
    };
    Ok(Json(serde_json::json!({
        "images": group(&usage.images),
        "containers": group(&usage.containers),
        "volumes": group(&usage.volumes),
        "buildCache": group(&usage.build_cache),
    }))
    .into_response())
}

/// Body of `POST /v1/docker/prune`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PruneDockerBody {
    /// "images" | "volumes" | "build_cache".
    target: String,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    dangling_only: bool,
}

/// Remove unused images/volumes/build cache, one item at a time — an item an
/// installed app still needs is protected and reported in `skipped`, never
/// silently removed. Root context only.
async fn prune_docker(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<PruneDockerBody>,
) -> Result<Response, ApiError> {
    let target = match body.target.as_str() {
        "images" => super::PruneTarget::Images,
        "volumes" => super::PruneTarget::Volumes,
        "build_cache" => super::PruneTarget::BuildCache,
        _ => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "target must be 'images', 'volumes' or 'build_cache'"
                })),
            )
                .into_response());
        }
    };
    let row = state
        .prune_docker(ctx, target, body.dry_run, body.dangling_only)
        .await?;
    Ok(Json(serde_json::json!({
        "removed": row.removed,
        "reclaimedBytes": row.reclaimed_bytes,
        "skipped": row.skipped.iter().map(|s| serde_json::json!({
            "name": s.name,
            "reason": s.reason,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// Body of `POST /v1/docker/control`: exactly one of `container`
/// and `composeProject`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlContainerBody {
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    compose_project: Option<String>,
    /// "start" | "stop" | "restart" | "pause" | "unpause" | "remove".
    action: String,
}

/// Start/stop/restart/pause/unpause/remove a container or a whole compose
/// stack ASC does not own. Root context only.
async fn control_container(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<ControlContainerBody>,
) -> Result<Response, ApiError> {
    let bad_request = |error: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response()
    };
    let Some(action) = super::ContainerAction::from_wire(&body.action) else {
        return Ok(bad_request(
            "action must be 'start', 'stop', 'restart', 'pause', 'unpause' or 'remove'",
        ));
    };
    let target = match (body.container, body.compose_project) {
        (Some(id), None) => super::ContainerTarget::Container(id),
        (None, Some(project)) => super::ContainerTarget::ComposeProject(project),
        _ => {
            return Ok(bad_request(
                "set exactly one of 'container' and 'composeProject'",
            ));
        }
    };
    let affected = state.control_container(ctx, target, action).await?;
    Ok(Json(serde_json::json!({ "affected": affected })).into_response())
}

#[derive(Deserialize)]
struct ContainerLogsQuery {
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    timestamps: bool,
}

/// Last lines of one container's logs, any container on the host.
/// Root context only.
async fn container_logs(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<ContainerLogsQuery>,
) -> Result<Response, ApiError> {
    let logs = state
        .container_logs(ctx, id, query.tail.unwrap_or(100), query.timestamps)
        .await?;
    Ok(Json(serde_json::json!({ "logs": logs })).into_response())
}

#[derive(Deserialize)]
struct ContainerConsoleTokenBody {
    /// "logs" | "exec".
    session: String,
    /// EXEC only: the command to run. Empty asks the daemon to probe a
    /// shell.
    #[serde(default)]
    command: Vec<String>,
}

/// One-time console token bound to one container. Root context only.
async fn container_console_token(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Json(body): Json<ContainerConsoleTokenBody>,
) -> Result<Response, ApiError> {
    let session = match body.session.as_str() {
        "logs" => SessionType::Logs,
        "exec" => SessionType::Exec,
        _ => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "session must be 'logs' or 'exec'" })),
            )
                .into_response());
        }
    };
    let (token, expires_at) = state
        .issue_container_console_token(ctx, id, session, body.command)
        .await?;
    Ok(Json(serde_json::json!({ "token": token, "expires_at": expires_at })).into_response())
}

/// Resource consumption per app, like `docker stats --no-stream`. Costs the
/// sampling interval (~500 ms) per call — the CPU percentage is a delta of
/// two readings.
#[derive(Deserialize)]
struct StatsQuery {
    /// Comma-separated app ids; empty/absent means every app the caller can
    /// see. Applied before the sampling window, same as the gRPC
    /// GetAppStats/StreamAppStats filter.
    #[serde(default)]
    ids: Option<String>,
}

async fn stats(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<StatsQuery>,
) -> Result<Response, ApiError> {
    let ids: Vec<String> = query
        .ids
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let stats = state.stats_for(ctx, ids).await?;
    Ok(Json(serde_json::json!({
        "apps": stats.iter().map(|s| serde_json::json!({
            "id": s.meta.id,
            "name": s.meta.display_name(),
            "kind": s.meta.runtime.kind(),
            "owner": s.meta.owner.name,
            "cpu_percent": s.cpu_percent,
            "memory_bytes": s.memory_bytes,
            "disk_bytes": s.disk_bytes,
            "quota_disk_bytes": s.quota_disk_bytes,
            "disk_read_bytes": s.disk_read_bytes,
            "disk_write_bytes": s.disk_write_bytes,
            "net_rx_bytes": s.net_rx_bytes,
            "net_tx_bytes": s.net_tx_bytes,
            "disk_read_rate": s.disk_read_rate,
            "disk_write_rate": s.disk_write_rate,
            "net_rx_rate": s.net_rx_rate,
            "net_tx_rate": s.net_tx_rate,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpgradeBody {
    /// Target version (a git tag of the package repository); absent — the
    /// newest tag, or the tracked branch for a direct repository install.
    #[serde(default)]
    version: Option<String>,
    /// Switch to following this branch; it is remembered, so later
    /// upgrades keep pulling it. Exclusive with `tag` and `version`.
    #[serde(default)]
    branch: Option<String>,
    /// Pin to this tag and stop following a branch. Exclusive with
    /// `branch` and `version`.
    #[serde(default)]
    tag: Option<String>,
}

impl UpgradeBody {
    fn resolve(self, id: String) -> Result<(String, pkg::UpgradeRef), ApiError> {
        use crate::daemon::exec::invalid;

        let (spec, target) = match (self.version, self.branch, self.tag) {
            (None, None, None) => (id, pkg::UpgradeRef::Spec),
            (Some(version), None, None) if !version.trim().is_empty() => {
                (format!("{id}@{version}"), pkg::UpgradeRef::Spec)
            }
            (None, Some(branch), None) if !branch.trim().is_empty() => {
                (id, pkg::UpgradeRef::Branch(branch))
            }
            (None, None, Some(tag)) if !tag.trim().is_empty() => (id, pkg::UpgradeRef::Tag(tag)),
            _ => return Err(invalid("give at most one nonempty version, branch or tag").into()),
        };
        Ok((spec, target))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScopedMode {
    Full,
    Services,
    PullOnly,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopedUpgradeBody {
    mode: ScopedMode,
    services: Option<Vec<String>>,
    version: Option<String>,
    branch: Option<String>,
    tag: Option<String>,
}

/// A separate endpoint makes every older daemon reject the request before
/// running anything. A missing or empty service selection must never widen it.
async fn upgrade_app_scoped(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    body: Result<Json<ScopedUpgradeBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    use crate::daemon::exec::invalid;
    use crate::daemon::i18n::{Msg, t, tf};

    let Json(body) = body.map_err(invalid)?;
    let mode = match (body.mode, body.services) {
        (ScopedMode::Full, None) => pkg::UpgradeMode::Full,
        (ScopedMode::PullOnly, None) => pkg::UpgradeMode::PullOnly,
        (ScopedMode::PullOnly, Some(_)) => {
            return Err(invalid(t(Msg::UpgradeServiceWithPullOnly)).into());
        }
        (ScopedMode::Services, Some(names)) if !names.is_empty() => {
            if let Some(name) = names
                .iter()
                .find(|name| name.trim().is_empty() || name.starts_with('-'))
            {
                return Err(invalid(tf(Msg::UpgradeInvalidService, name)).into());
            }
            pkg::UpgradeMode::Services(names)
        }
        _ => {
            return Err(
                invalid("services must be a nonempty list provided only in services mode").into(),
            );
        }
    };
    let (spec, target) = UpgradeBody {
        version: body.version,
        branch: body.branch,
        tag: body.tag,
    }
    .resolve(id)?;
    let outcome = state.upgrade_scoped(ctx, spec, target, mode).await?;
    Ok(upgrade_response(outcome))
}

/// Upgrade one app. The app must be stopped — a docker compose app
/// excepted, which is upgraded in place while it runs; the caller must own
/// it. Cloning uses the daemon's git credentials.
async fn upgrade_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    // An absent body still requests a normal upgrade. A nonempty body must
    // parse even when the caller forgot Content-Type: application/json.
    let body = if body.is_empty() {
        UpgradeBody::default()
    } else {
        serde_json::from_slice::<UpgradeBody>(&body).map_err(crate::daemon::exec::invalid)?
    };
    let (spec, target) = body.resolve(id)?;
    let outcome = state.upgrade(ctx, spec, target).await?;
    Ok(upgrade_response(outcome))
}

fn upgrade_response(outcome: pkg::UpgradeOutcome) -> Response {
    let json = match outcome {
        // The commits are full shas; abbreviating them is the
        // caller's choice.
        crate::daemon::pkg::UpgradeOutcome::Upgraded {
            id,
            from,
            to,
            from_commit,
            to_commit,
        } => serde_json::json!({
            "id": id,
            "up_to_date": false,
            "from": from,
            "to": to,
            "from_commit": from_commit,
            "to_commit": to_commit,
        }),
        crate::daemon::pkg::UpgradeOutcome::UpToDate { id, version } => serde_json::json!({
            "id": id,
            "up_to_date": true,
            "version": version,
        }),
    };
    Json(json).into_response()
}

#[derive(Deserialize, Default)]
struct RebuildBody {
    /// One service of a docker compose app only.
    #[serde(default)]
    service: Option<String>,
    /// Fetch the ref the app follows first. Absent: `true` for the whole
    /// app, `false` for a single service (which cannot pull its source).
    #[serde(default)]
    pull_source: Option<bool>,
}

/// Rebuild one app without changing its version — mirrors
/// `RebuildAppResponse`. 409 for a systemd/process app or while another
/// upgrade/rebuild of it runs.
async fn rebuild_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    body: Option<Json<RebuildBody>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let pull_source = body.pull_source.unwrap_or(body.service.is_none());
    let outcome = state.rebuild(ctx, id, body.service, pull_source).await?;
    Ok(Json(serde_json::json!({
        "id": outcome.id,
        "services": outcome.services,
        "from_commit": outcome.from_commit,
        "to_commit": outcome.to_commit,
        "source_updated": outcome.source_updated,
        "running": outcome.running,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct InstallBody {
    /// "name", "stack" or "stack/app", optionally with "@version" — or a
    /// direct git repository URL.
    spec: String,
    /// Registry source to install from; required when several provide the package.
    #[serde(default)]
    source: Option<String>,
    /// Custom app name; for a stack — the per-app name prefix.
    #[serde(default)]
    name: Option<String>,
    /// Branch/tag to check out — direct repository installs only.
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    /// In-repository subdirectory of the manifest — direct
    /// repository installs only, for a monorepo package.
    #[serde(default)]
    path: Option<String>,
    /// One app of a stack to install instead of every non-optional one
    /// — direct repository installs only, where there is no
    /// registry entry and so no `<stack>/<app>` spec form.
    #[serde(default)]
    stack_app: Option<String>,
    /// Consent to the package license; without it a repository
    /// shipping a LICENSE fails with the structured license error.
    #[serde(default)]
    license_ack: bool,
    /// Image source when the manifest offers both `image` and `image-build`:
    /// "prebuilt" or "build". Absent → the structured image-choice
    /// error for such manifests.
    #[serde(default)]
    image_choice: Option<crate::daemon::apps::ImageSource>,
    /// Skip the resource shortfall check; without it, a host that
    /// cannot currently cover the package's requirements or runtime quota
    /// fails with the structured `requirements_not_met` error.
    #[serde(default)]
    force: bool,
    /// Install as one of InspectPackageResponse's detected methods instead
    /// of the package's own asc.yaml — direct repository installs
    /// only. Absent, `asc_manifest` and `asc_stack` all read the manifest
    /// normally.
    #[serde(default)]
    install_method: Option<crate::daemon::pkg::InstallMethod>,
}

async fn install_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<InstallBody>,
) -> Result<Response, ApiError> {
    // Mirrors InstallAppResponse from the proto contract.
    let json = match state
        .install(
            ctx,
            body.spec,
            body.source,
            body.name,
            body.branch,
            body.tag,
            body.path,
            body.stack_app,
            body.license_ack,
            body.image_choice,
            body.force,
            body.install_method,
        )
        .await?
    {
        InstallOutcome::App(report) => serde_json::json!({
            "id": report.id,
            "version": report.version,
            "apps": [],
            "skipped": [],
        }),
        InstallOutcome::Stack {
            stack,
            installed,
            skipped,
        } => serde_json::json!({
            "id": stack,
            "version": installed.first().map(|r| r.version.clone()).unwrap_or_default(),
            "apps": installed
                .iter()
                .map(|r| serde_json::json!({ "id": r.id, "version": r.version }))
                .collect::<Vec<_>>(),
            "skipped": skipped,
        }),
    };
    Ok((StatusCode::CREATED, Json(json)).into_response())
}

#[derive(Deserialize)]
struct InspectBody {
    git_url: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    /// In-repository subdirectory of the package, for a monorepo.
    #[serde(default)]
    path: Option<String>,
}

/// The REST subset of InspectPackageResponse: what the package is and every
/// install method detected in it, `supported` already resolved against this
/// host (docker compose needs the plugin). A private repository without
/// credentials is the structured `auth_required` error, as for an install.
async fn inspect_package(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<InspectBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let info = state
        .inspect_package(ctx, body.git_url, body.branch, body.tag, body.path)
        .await?;
    let compose_available = crate::daemon::compose::available(&state.config.docker);
    Ok(Json(serde_json::json!({
        "kind": match info.kind {
            crate::daemon::pkg::PackageKind::App => "app",
            crate::daemon::pkg::PackageKind::Stack => "stack",
            crate::daemon::pkg::PackageKind::Unknown => "unknown",
        },
        "name": info.name,
        "methods": info
            .methods
            .iter()
            .map(|method| serde_json::json!({
                "kind": method.kind,
                "files": method.files,
                "items": method.items,
                "supported": method.kind.installable(compose_available),
            }))
            .collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct CloneBody {
    /// Custom name for the clone; absent — the new id doubles as the
    /// display name.
    #[serde(default)]
    name: Option<String>,
}

/// Full copy of one app the caller owns, under the next
/// free `<id>-N`. The clone always starts stopped.
async fn clone_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    body: Option<Json<CloneBody>>,
) -> Result<Response, ApiError> {
    let name = body.and_then(|Json(body)| body.name);
    let (meta, copied_bytes) = state.clone_app(ctx, id, name).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": meta.id,
            "name": meta.custom_name,
            "copied_bytes": copied_bytes,
        })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct RenameBody {
    /// New custom name; empty resets to the package's own name.
    #[serde(default)]
    name: String,
}

async fn rename_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Result<Response, ApiError> {
    let status = state.rename(ctx, id, body.name).await?;
    Ok(Json(to_json(&status)).into_response())
}

/// `?force=true` on start/restart: go ahead even though required
/// first-time setup questions are unanswered (DMN-164).
#[derive(Deserialize)]
struct ForceQuery {
    #[serde(default)]
    force: bool,
}

async fn start_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<ForceQuery>,
) -> Result<Response, ApiError> {
    let outcome = state.start(ctx, id, query.force).await?;
    Ok(Json(serde_json::json!({
        "already_running": outcome == Outcome::AlreadyInState
    }))
    .into_response())
}

async fn stop_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let outcome = state.stop(ctx, id).await?;
    Ok(Json(serde_json::json!({
        "already_stopped": outcome == Outcome::AlreadyInState
    }))
    .into_response())
}

async fn kill_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let outcome = state.kill(ctx, id).await?;
    Ok(Json(serde_json::json!({
        "already_stopped": outcome == Outcome::AlreadyInState
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppImageQuery {
    #[serde(default)]
    check_remote: bool,
}

/// Image freshness of a Docker app; `{}` for other runtimes.
async fn app_image(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<AppImageQuery>,
) -> Result<Response, ApiError> {
    use crate::daemon::pkg::image::ImageState;
    let Some(status) = state.app_image(ctx, id, query.check_remote).await? else {
        return Ok(Json(serde_json::json!({})).into_response());
    };
    let state_name = match status.state {
        ImageState::UpToDate => "up_to_date",
        ImageState::UpdateAvailable => "update_available",
        ImageState::RestartRequired => "restart_required",
        ImageState::Unknown => "unknown",
    };
    Ok(Json(serde_json::json!({
        "image": status.image,
        "tag": status.tag,
        "builtLocally": status.built_locally,
        "repullable": status.repullable,
        "imageId": status.image_id,
        "digest": status.digest,
        "version": status.version,
        "created": status.created,
        "runningImageId": status.running_image_id,
        "remoteDigest": status.remote_digest,
        "remoteError": status.remote_error,
        "state": state_name,
    }))
    .into_response())
}

/// Re-pull a Docker app's `latest` image and restart it when it changed.
async fn repull_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (outcome, restarted) = state.repull_app(ctx, id).await?;
    Ok(Json(serde_json::json!({
        "image": outcome.image,
        "imageId": outcome.image_id,
        "previousImageId": outcome.previous_image_id,
        "updated": outcome.changed,
        "restarted": restarted,
    }))
    .into_response())
}

async fn restart_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<ForceQuery>,
) -> Result<Response, ApiError> {
    state.restart(ctx, id, query.force).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    timestamps: bool,
    /// One service of a docker compose app.
    #[serde(default)]
    service: Option<String>,
}

async fn app_logs(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
    let service = query.service.filter(|s| !s.is_empty());
    let logs = state
        .logs(
            ctx,
            id,
            query.tail.unwrap_or(100),
            query.timestamps,
            service,
        )
        .await?;
    Ok(Json(serde_json::json!({ "logs": logs })).into_response())
}

/// One compose service — the JSON form of `ComposeServiceInfo`.
fn service_json(
    info: &crate::daemon::apps::compose_services::ServiceInfo,
    stats: Option<&super::ContainerStatsRow>,
) -> serde_json::Value {
    serde_json::json!({
        "name": info.name,
        "container": info.container,
        "container_id": info.container_id,
        "image": info.image,
        "state": info.state,
        "health": info.health,
        "status": info.status,
        "exit_code": info.exit_code,
        "started_at": info.started_at,
        "ports": info.ports.iter().map(|port| serde_json::json!({
            "private_port": port.private,
            "public_port": port.public,
            "protocol": port.protocol,
            "ip": port.ip,
        })).collect::<Vec<_>>(),
        "replicas": info.replicas,
        "buildable": info.buildable,
        "has_overrides": info.has_overrides,
        "stats": stats.map(|row| serde_json::json!({
            "cpu_percent": row.cpu_percent,
            "memory_bytes": row.memory_bytes,
            "memory_limit_bytes": row.memory_limit_bytes,
            "network_rx_bytes": row.net_rx_bytes,
            "network_tx_bytes": row.net_tx_bytes,
            "block_read_bytes": row.block_read_bytes,
            "block_write_bytes": row.block_write_bytes,
        })),
    })
}

#[derive(Deserialize)]
struct ServicesQuery {
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    stats: bool,
}

/// Services of a docker compose app; 400 for any other app kind.
async fn app_services(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Query(query): Query<ServicesQuery>,
) -> Result<Response, ApiError> {
    let service = query.service.filter(|s| !s.is_empty());
    let services = state
        .list_app_services(ctx, id, service, query.stats)
        .await?;
    Ok(Json(serde_json::json!({
        "services": services
            .iter()
            .map(|(info, stats)| service_json(info, stats.as_ref()))
            .collect::<Vec<_>>(),
    }))
    .into_response())
}

/// `start|stop|restart|kill` one service; the app's desired state stays.
async fn control_app_service(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path((id, service, action)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let Some(action) = crate::daemon::apps::compose_services::ServiceAction::from_wire(&action)
    else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "action must be start, stop, restart or kill" })),
        )
            .into_response());
    };
    let info = state.control_app_service(ctx, id, service, action).await?;
    Ok(Json(serde_json::json!({ "service": service_json(&info, None) })).into_response())
}

/// The JSON form of `ComposeServiceSettings`.
#[derive(Deserialize, Serialize, Default)]
struct ServiceOverridesJson {
    #[serde(default)]
    environment: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart: Option<String>,
}

async fn app_service_settings(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path((id, service)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let settings = state.app_service_settings(ctx, id, service).await?;
    let overrides = ServiceOverridesJson {
        environment: settings.overrides.environment,
        cpus: settings.overrides.cpus,
        memory_bytes: settings.overrides.memory_bytes,
        restart: settings.overrides.restart,
    };
    Ok(Json(serde_json::json!({
        "overrides": overrides,
        "effective": {
            "environment_keys": settings.effective_environment_keys,
            "cpus": settings.effective_cpus,
            "memory_bytes": settings.effective_memory_bytes,
            "restart": settings.effective_restart,
        },
    }))
    .into_response())
}

#[derive(Deserialize)]
struct ServiceSettingsBody {
    /// Full replacement: what is absent here is cleared.
    #[serde(default)]
    overrides: ServiceOverridesJson,
    #[serde(default)]
    apply: bool,
}

async fn set_app_service_settings(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path((id, service)): Path<(String, String)>,
    Json(body): Json<ServiceSettingsBody>,
) -> Result<Response, ApiError> {
    let overrides = crate::daemon::apps::compose_override::ServiceOverride {
        environment: body.overrides.environment,
        cpus: body.overrides.cpus,
        memory_bytes: body.overrides.memory_bytes,
        restart: body.overrides.restart.filter(|r| !r.is_empty()),
    };
    let write = state
        .set_app_service_settings(ctx, id, service, overrides, body.apply)
        .await?;
    Ok(Json(serde_json::json!({
        "applied": write.applied,
        "restart_required": write.restart_required,
    }))
    .into_response())
}

async fn remove_app(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    state.remove(ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The app's settings schema (`asc.settings.yaml`, `null` when the package
/// defines none) together with the values chosen so far — everything an
/// out-of-process editor needs.
async fn app_settings(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let (file, values) = state.app_settings(ctx, id).await?;
    Ok(Json(serde_json::json!({
        "settings": file,
        "values": values.as_map(),
    }))
    .into_response())
}

#[derive(Deserialize)]
struct SettingsBody {
    /// The complete value map, as the editor leaves it: what is absent here
    /// is reset to the package default.
    values: serde_json::Map<String, serde_json::Value>,
}

async fn set_app_settings(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Json(body): Json<SettingsBody>,
) -> Result<Response, ApiError> {
    let values = crate::daemon::pkg::settings::SettingValues::from_map(body.values);
    let restart_required = state.set_app_settings(ctx, id, values).await?;
    Ok(Json(serde_json::json!({ "restartRequired": restart_required })).into_response())
}

#[derive(Deserialize)]
struct ConsoleTokenBody {
    /// "logs", "attach" or "exec" — mirrors ConsoleSessionType in the proto.
    session: String,
    /// EXEC only: the command to run. Empty asks the daemon to probe a
    /// shell.
    #[serde(default)]
    command: Vec<String>,
    /// Docker compose apps only: scope the session to one service.
    #[serde(default)]
    service: Option<String>,
}

async fn console_token(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(id): Path<String>,
    Json(body): Json<ConsoleTokenBody>,
) -> Result<Response, ApiError> {
    let session = match body.session.as_str() {
        "logs" => SessionType::Logs,
        "attach" => SessionType::Attach,
        "exec" => SessionType::Exec,
        _ => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "session must be 'logs', 'attach' or 'exec'" })),
            )
                .into_response());
        }
    };
    let (token, expires_at) = state
        .issue_console_token(
            ctx,
            id,
            session,
            body.command,
            body.service.filter(|s| !s.is_empty()),
        )
        .await?;
    Ok(Json(serde_json::json!({ "token": token, "expires_at": expires_at })).into_response())
}

// ── Registry sources & credentials ──

async fn list_sources(State(state): State<Arc<ApiState>>) -> Result<Response, ApiError> {
    let sources = state.list_sources().await?;
    Ok(Json(serde_json::json!({ "sources": sources })).into_response())
}

#[derive(Deserialize)]
struct ReplaceSourcesBody {
    sources: Vec<pkg::sources::Source>,
}

async fn replace_sources(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<ReplaceSourcesBody>,
) -> Result<Response, ApiError> {
    let sources = state.replace_sources(body.sources).await?;
    Ok(Json(serde_json::json!({ "sources": sources })).into_response())
}

/// Credential shape safe to serialize back to a caller — never the secret
/// itself, mirroring `CredentialSummary` in the gRPC contract.
#[derive(Serialize)]
struct CredentialJson {
    #[serde(rename = "type")]
    kind: &'static str,
    pattern: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<String>,
    method: String,
    has_secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_by: Option<String>,
}

fn credential_to_json(c: &pkg::auth::Credential) -> CredentialJson {
    CredentialJson {
        kind: c.kind.label(),
        pattern: c.pattern.clone(),
        username: c.username.clone(),
        app: c.app.clone(),
        method: c.method.label(),
        // Every stored Credential has some Method — Token or SshKey — so a
        // secret is always configured once an entry exists at all.
        has_secret: true,
        managed_by: c.managed_by.clone(),
    }
}

async fn list_credentials(State(state): State<Arc<ApiState>>) -> Result<Response, ApiError> {
    let credentials = state.list_credentials().await?;
    let credentials: Vec<CredentialJson> = credentials.iter().map(credential_to_json).collect();
    Ok(Json(serde_json::json!({ "credentials": credentials })).into_response())
}

/// Exactly one of `token`/`sshPrivateKeyPem` is required — mirrors the
/// gRPC contract's `oneof secret`.
#[derive(Deserialize)]
struct UpsertCredentialBody {
    #[serde(rename = "type", default)]
    kind: String,
    target: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    ssh_private_key_pem: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    app: Option<String>,
}

async fn upsert_credential(
    State(state): State<Arc<ApiState>>,
    Json(body): Json<UpsertCredentialBody>,
) -> Result<Response, ApiError> {
    let kind = pkg::auth::Kind::parse(&body.kind)?;
    let secret = match (body.token, body.ssh_private_key_pem) {
        (Some(token), None) => pkg::auth::CredentialSecret::Token(token),
        (None, Some(pem)) => pkg::auth::CredentialSecret::SshKeyPem(pem.into_bytes()),
        (None, None) => {
            return Err(anyhow::anyhow!("token or sshPrivateKeyPem is required").into());
        }
        (Some(_), Some(_)) => {
            return Err(anyhow::anyhow!("only one of token or sshPrivateKeyPem may be set").into());
        }
    };
    let credential = state
        // Not managed by anything pushed through the local REST API — that
        // marker is reserved for the platform's own gRPC push.
        .upsert_credential(kind, body.target, secret, body.username, body.app, None)
        .await?;
    Ok(Json(serde_json::json!({ "credential": credential_to_json(&credential) })).into_response())
}

#[derive(Deserialize)]
struct RemoveCredentialQuery {
    #[serde(rename = "type")]
    kind: Option<String>,
}

async fn remove_credential(
    State(state): State<Arc<ApiState>>,
    Path(pattern): Path<String>,
    Query(query): Query<RemoveCredentialQuery>,
) -> Result<Response, ApiError> {
    let kind = query
        .kind
        .as_deref()
        .map(pkg::auth::Kind::parse)
        .transpose()?;
    state.remove_credential(kind, pattern, None).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ── API tokens (see docs/security-tokens.md) ──
//
// Four routes, three of them behind `require_primary`: an access token may
// drive the whole daemon but may not touch the tokens themselves.

#[derive(Deserialize, Default)]
struct IssueAccessBody {
    /// Requested lifetime; clamped by the store. Omitted → the 10-minute
    /// default.
    ttl_secs: Option<u64>,
    /// Free-form note about who asked, surfaced by `asc api status`.
    #[serde(default)]
    label: String,
}

async fn issue_access_token(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    resolved: Option<Extension<tokens::Resolved>>,
    body: Option<Json<IssueAccessBody>>,
) -> Result<Response, ApiError> {
    tokens::require_primary(resolved.map(|Extension(r)| r), &ctx)?;
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let ttl = body.ttl_secs.map(std::time::Duration::from_secs);
    let (token, expires_at) = state.tokens.issue_access(ttl, &body.label);
    Ok(Json(serde_json::json!({
        "token": token,
        "expires_at": expires_at,
        "ttl_secs": tokens::ACCESS_TTL.as_secs(),
    }))
    .into_response())
}

async fn revoke_access_tokens(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    resolved: Option<Extension<tokens::Resolved>>,
) -> Result<Response, ApiError> {
    tokens::require_primary(resolved.map(|Extension(r)| r), &ctx)?;
    let revoked = state.tokens.revoke_all_access();
    Ok(Json(serde_json::json!({ "revoked": revoked })).into_response())
}

#[derive(Deserialize, Default)]
struct RotateBody {
    /// How long the previous primary keeps working. Omitted → 300s, `0` →
    /// switch over immediately.
    grace_secs: Option<u64>,
}

async fn rotate_primary_token(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    resolved: Option<Extension<tokens::Resolved>>,
    body: Option<Json<RotateBody>>,
) -> Result<Response, ApiError> {
    tokens::require_primary(resolved.map(|Extension(r)| r), &ctx)?;
    let grace = body
        .map(|Json(b)| b)
        .unwrap_or_default()
        .grace_secs
        .map_or(tokens::ROTATION_GRACE, std::time::Duration::from_secs);
    let path = super::api_token_path();
    let rotation = state
        .tokens
        .rotate(grace, |token| super::write_token(&path, token))?;
    Ok(Json(serde_json::json!({
        "token": rotation.token,
        "rotated_at": rotation.rotated_at,
        "grace_until": rotation.grace_until,
        "revoked_access_tokens": rotation.revoked,
    }))
    .into_response())
}

async fn commit_token_rotation(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    resolved: Option<Extension<tokens::Resolved>>,
) -> Result<Response, ApiError> {
    let resolved = resolved.map(|Extension(r)| r);
    tokens::require_primary(resolved, &ctx)?;
    // The whole point of the confirmation is that the caller can already use
    // the new token; confirming with the one it replaced proves nothing.
    tokens::reject_grace(resolved)?;
    state.tokens.commit_rotation();
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn token_status(
    State(state): State<Arc<ApiState>>,
    resolved: Option<Extension<tokens::Resolved>>,
) -> Result<Response, ApiError> {
    // Open to every kind of caller, so it must never carry a secret — the
    // primary appears only as a truncated digest.
    let resolved = resolved
        .map(|Extension(r)| r)
        .unwrap_or_else(tokens::Resolved::local_peer);
    let status = state.tokens.status(resolved);
    Ok(Json(serde_json::json!({
        "kind": match status.kind {
            tokens::TokenKind::Primary => "primary",
            tokens::TokenKind::Access => "access",
            tokens::TokenKind::LocalPeer => "local",
        },
        "expires_at": status.expires_at,
        "access_tokens_live": status.access_tokens_live,
        "primary_digest": status.primary_digest,
        "rotation": {
            "pending": status.rotation_pending,
            "grace_until": status.grace_until,
        },
        "ttl_default_secs": status.ttl_default_secs,
    }))
    .into_response())
}

// ── Files — see docs/files.md ──

fn file_kind_str(kind: files::FileKind) -> &'static str {
    match kind {
        files::FileKind::File => "file",
        files::FileKind::Directory => "directory",
        files::FileKind::Symlink => "symlink",
        files::FileKind::Other => "other",
    }
}

fn file_entry_json(entry: &files::FileEntry) -> serde_json::Value {
    serde_json::json!({
        "name": entry.name,
        "kind": file_kind_str(entry.kind),
        "size": entry.size,
        "modified_at": entry.modified_at,
        "mode": entry.mode,
        "uid": entry.uid,
        "gid": entry.gid,
        "owner": entry.owner,
        "group": entry.group,
        "is_symlink": entry.is_symlink,
        "symlink_target": entry.symlink_target,
        "target_kind": entry.target_kind.map(file_kind_str),
    })
}

/// Minimal RFC 5987 `filename*` percent-encoding: alphanumerics and a small
/// safe set pass through, everything else (including all non-ASCII bytes)
/// is escaped. Conservative on purpose — this only needs to round-trip
/// through `Content-Disposition`, not be pretty.
fn percent_encode_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Deserialize)]
struct ListQuery {
    path: String,
    #[serde(default)]
    hidden: bool,
    /// App-scoped confinement — see `ApiState::app_file_scope`.
    #[serde(default)]
    app_id: Option<String>,
}

async fn list_directory(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let listing = state
        .list_directory(ctx, query.app_id, query.path, query.hidden)
        .await?;
    Ok(Json(serde_json::json!({
        "path": listing.path,
        "entries": listing.entries.iter().map(file_entry_json).collect::<Vec<_>>(),
        "truncated": listing.truncated,
        "total_entries": listing.total_entries,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct StatQuery {
    path: String,
    #[serde(default)]
    app_id: Option<String>,
}

async fn stat_path(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<StatQuery>,
) -> Result<Response, ApiError> {
    let (entry, parent) = state.stat_path(ctx, query.app_id, query.path).await?;
    Ok(
        Json(serde_json::json!({ "entry": file_entry_json(&entry), "parent": parent }))
            .into_response(),
    )
}

#[derive(Deserialize)]
struct DirectoryBody {
    path: String,
    #[serde(default)]
    parents: bool,
    #[serde(default)]
    app_id: Option<String>,
}

async fn create_directory(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<DirectoryBody>,
) -> Result<Response, ApiError> {
    let entry = state
        .create_directory(ctx, body.app_id, body.path, body.parents)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "entry": file_entry_json(&entry) })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct LinkBody {
    path: String,
    target: String,
    /// "symbolic" (default) or "hard".
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
}

async fn create_link(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<LinkBody>,
) -> Result<Response, ApiError> {
    let kind = match body.kind.as_deref().unwrap_or("symbolic") {
        "symbolic" | "symlink" => files::LinkKind::Symbolic,
        "hard" => files::LinkKind::Hard,
        other => {
            return Err(anyhow::Error::from(files::FileError::InvalidPath(format!(
                "kind must be \"symbolic\" or \"hard\", got {other:?}"
            )))
            .into());
        }
    };
    let entry = state
        .create_link(ctx, body.app_id, body.path, body.target, kind)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "entry": file_entry_json(&entry) })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct TransformBody {
    source: String,
    destination: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    app_id: Option<String>,
}

async fn move_path(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<TransformBody>,
) -> Result<Response, ApiError> {
    let entry = state
        .move_path(
            ctx,
            body.app_id,
            body.source,
            body.destination,
            body.overwrite,
        )
        .await?;
    Ok(Json(serde_json::json!({ "entry": file_entry_json(&entry) })).into_response())
}

async fn copy_path(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<TransformBody>,
) -> Result<Response, ApiError> {
    let (entry, bytes, files) = state
        .copy_path(
            ctx,
            body.app_id,
            body.source,
            body.destination,
            body.overwrite,
        )
        .await?;
    Ok(Json(serde_json::json!({
        "entry": file_entry_json(&entry),
        "bytes_copied": bytes,
        "files_copied": files,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct DeleteBody {
    paths: Vec<String>,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    app_id: Option<String>,
}

async fn delete_paths(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<DeleteBody>,
) -> Result<Response, ApiError> {
    let (deleted, failures) = state
        .delete_paths(ctx, body.app_id, body.paths, body.recursive)
        .await?;
    Ok(Json(serde_json::json!({
        "deleted": deleted,
        "failures": failures.into_iter().map(|(path, error)| serde_json::json!({
            "path": path,
            "error": error,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[derive(Deserialize)]
struct ArchiveBody {
    directory: String,
    names: Vec<String>,
    archive_path: String,
    #[serde(default)]
    format: String,
    #[serde(default)]
    app_id: Option<String>,
}

async fn create_archive(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<ArchiveBody>,
) -> Result<Response, ApiError> {
    let format = match body.format.as_str() {
        "" | "tar.gz" | "tar_gz" => files::ArchiveFormat::TarGz,
        "zip" => files::ArchiveFormat::Zip,
        other => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("unknown archive format '{other}'") })),
            )
                .into_response());
        }
    };
    let (entry, bytes, file_count) = state
        .create_archive(
            ctx,
            body.app_id,
            body.directory,
            body.names,
            body.archive_path,
            format,
        )
        .await?;
    Ok(archive_response(entry, bytes, file_count))
}

#[derive(Deserialize)]
struct ExtractArchiveBody {
    archive_path: String,
    destination_directory: String,
    app_id: Option<String>,
}

async fn extract_archive(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<ExtractArchiveBody>,
) -> Result<Response, ApiError> {
    let (entry, bytes, file_count) = state
        .extract_archive(
            ctx,
            body.app_id,
            body.archive_path,
            body.destination_directory,
        )
        .await?;
    Ok(archive_response(entry, bytes, file_count))
}

fn archive_response(entry: files::FileEntry, bytes: u64, file_count: u32) -> Response {
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "entry": file_entry_json(&entry),
            "bytes": bytes,
            "files": file_count,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct AttributesBody {
    path: String,
    #[serde(default)]
    mode: Option<u32>,
    /// User/group name from `GET /v1/files/identities`, not a raw uid/gid.
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
}

async fn set_path_attributes(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<AttributesBody>,
) -> Result<Response, ApiError> {
    let entry = state
        .set_file_attributes(
            ctx,
            body.app_id,
            body.path,
            body.mode,
            body.owner,
            body.group,
        )
        .await?;
    Ok(Json(serde_json::json!({ "entry": file_entry_json(&entry) })).into_response())
}

/// The machine's local users and groups, for a UI dropdown when reassigning
/// ownership (see `POST /v1/files/attributes`).
async fn list_system_identities(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let (users, groups) = state.list_system_identities(ctx).await?;
    Ok(Json(serde_json::json!({
        "users": users.into_iter().map(|u| serde_json::json!({
            "name": u.name,
            "uid": u.uid,
            "home": u.home,
        })).collect::<Vec<_>>(),
        "groups": groups.into_iter().map(|g| serde_json::json!({
            "name": g.name,
            "gid": g.gid,
        })).collect::<Vec<_>>(),
    }))
    .into_response())
}

// ── Local account management (see docs/user-management.md) ──

fn managed_user_json(u: &users::ManagedUser) -> serde_json::Value {
    serde_json::json!({
        "name": u.name,
        "uid": u.uid,
        "gid": u.gid,
        "home": u.home,
        "shell": u.shell,
        "locked": u.locked,
        "is_system": u.is_system,
        "groups": u.groups,
    })
}

fn authorized_key_json(k: &users::AuthorizedKey) -> serde_json::Value {
    serde_json::json!({
        "fingerprint": k.fingerprint,
        "key_type": k.key_type,
        "comment": k.comment,
    })
}

/// Every local account, root included.
async fn list_users(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
) -> Result<Response, ApiError> {
    let accounts = state.list_users(ctx).await?;
    Ok(Json(serde_json::json!({
        "users": accounts.iter().map(managed_user_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[derive(Deserialize)]
struct CreateUserBody {
    name: String,
    #[serde(default)]
    home: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    create_home: Option<bool>,
    #[serde(default)]
    groups: Vec<String>,
}

async fn create_user(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Json(body): Json<CreateUserBody>,
) -> Result<Response, ApiError> {
    let user = state
        .create_user(
            ctx,
            body.name,
            body.home,
            body.shell,
            body.create_home,
            body.groups,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "user": managed_user_json(&user) })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct DeleteUserQuery {
    #[serde(default)]
    remove_home: bool,
}

async fn delete_user(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Query(query): Query<DeleteUserQuery>,
) -> Result<Response, ApiError> {
    state.delete_user(ctx, name, query.remove_home).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct LockedBody {
    locked: bool,
}

async fn set_user_locked(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Json(body): Json<LockedBody>,
) -> Result<Response, ApiError> {
    let user = state.set_user_locked(ctx, name, body.locked).await?;
    Ok(Json(serde_json::json!({ "user": managed_user_json(&user) })).into_response())
}

#[derive(Deserialize)]
struct ShellBody {
    shell: String,
}

async fn set_user_shell(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Json(body): Json<ShellBody>,
) -> Result<Response, ApiError> {
    let user = state.set_user_shell(ctx, name, body.shell).await?;
    Ok(Json(serde_json::json!({ "user": managed_user_json(&user) })).into_response())
}

#[derive(Deserialize)]
struct GroupsBody {
    #[serde(default)]
    groups: Vec<String>,
}

async fn set_user_groups(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Json(body): Json<GroupsBody>,
) -> Result<Response, ApiError> {
    let user = state.set_user_groups(ctx, name, body.groups).await?;
    Ok(Json(serde_json::json!({ "user": managed_user_json(&user) })).into_response())
}

async fn list_authorized_keys(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let keys = state.list_authorized_keys(ctx, name).await?;
    Ok(Json(serde_json::json!({
        "keys": keys.iter().map(authorized_key_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[derive(Deserialize)]
struct AddAuthorizedKeyBody {
    public_key: String,
}

async fn add_authorized_key(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Json(body): Json<AddAuthorizedKeyBody>,
) -> Result<Response, ApiError> {
    let key = state.add_authorized_key(ctx, name, body.public_key).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "key": authorized_key_json(&key) })),
    )
        .into_response())
}

/// `DELETE /v1/users/{name}/authorized-keys`, named distinctly from the
/// GET/POST handlers above since it takes a JSON body `{"fingerprint"}`
/// rather than a path/query param — a `SHA256:...` fingerprint's base64
/// alphabet includes `/`, which is awkward to URL-encode into a path
/// segment.
#[derive(Deserialize)]
struct RemoveAuthorizedKeyBody {
    fingerprint: String,
}

async fn remove_authorized_key_by_body(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Path(name): Path<String>,
    Json(body): Json<RemoveAuthorizedKeyBody>,
) -> Result<Response, ApiError> {
    state
        .remove_authorized_key(ctx, name, body.fingerprint)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct ContentQuery {
    path: String,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    app_id: Option<String>,
}

/// Streams the file straight from the daemon's read worker into the HTTP
/// body — the platform facade relays it the same way, so the file's bytes
/// are never buffered whole at any hop.
async fn read_file_content(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<ContentQuery>,
) -> Result<Response, ApiError> {
    let (size, rx) = state
        .open_file_read(ctx, query.app_id.clone(), query.path.clone(), query.offset)
        .await?;
    let remaining = size.saturating_sub(query.offset);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let filename = query.path.rsplit('/').next().unwrap_or("file");
    let response = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/octet-stream")
        .header("content-length", remaining.to_string())
        .header(
            "content-disposition",
            format!(
                "attachment; filename*=UTF-8''{}",
                percent_encode_filename(filename)
            ),
        )
        .body(Body::from_stream(stream))
        .expect("static response builder");
    Ok(response)
}

#[derive(Deserialize)]
struct WriteQuery {
    path: String,
    name: String,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    app_id: Option<String>,
}

/// Accepts the request body as raw bytes — not multipart: the body *is* the
/// file, so the platform facade's upload route can relay it unparsed and
/// report progress from the byte count alone.
async fn write_file_content(
    State(state): State<Arc<ApiState>>,
    Extension(ctx): Extension<UserContext>,
    Query(query): Query<WriteQuery>,
    body: Body,
) -> Result<Response, ApiError> {
    let header = files::WriteHeader {
        directory: query.path,
        name: query.name,
        overwrite: query.overwrite,
        mode: None,
    };
    let (tx, join) = state.open_file_write(ctx, query.app_id, header).await?;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("error reading upload body: {e}"))?;
        if tx.send(chunk.to_vec()).await.is_err() {
            break;
        }
    }
    drop(tx);
    let entry = join
        .await
        .map_err(|_| anyhow::anyhow!("upload worker panicked"))??;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "entry": file_entry_json(&entry) })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    /// The producing side of the contract the client reconstructs in
    /// `daemon::client::typed_error`: a private repository must reach the
    /// caller as a structured `auth_required`, not as a message to parse.
    #[tokio::test]
    async fn private_repository_is_reported_structurally() {
        let err = ApiError(anyhow::Error::new(crate::daemon::pkg::auth::AuthRequired {
            url: "https://github.com/org/private".into(),
        }));
        let response = err.into_response();
        // Not 401: on the TCP listener that status belongs to the bearer
        // token, and this is about the repository, not about the API.
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["auth_required"]["url"],
            "https://github.com/org/private"
        );
        assert!(json["error"].as_str().is_some_and(|m| !m.is_empty()));
    }
}
