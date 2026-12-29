//! gRPC transport: generated tonic services delegating to [`ApiState`].

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use futures_util::stream::Stream;
use tonic::{Request, Response, Status};

use super::console::SessionType;
use super::proto::v1 as pb;
use super::tokens;
use super::{ApiState, proto};
use crate::daemon::apps::compose_services as apps_services;
use crate::daemon::apps::{AppStatus, Outcome, RuntimeState, UserContext};
use crate::daemon::files;
use crate::daemon::pkg;
use crate::daemon::pkg::InstallOutcome;
use crate::daemon::users;

use pb::app_service_server::{AppService, AppServiceServer};
use pb::backup_service_server::BackupServiceServer;
use pb::credential_service_server::{CredentialService, CredentialServiceServer};
use pb::daemon_service_server::{DaemonService, DaemonServiceServer};
use pb::docker_service_server::{DockerService, DockerServiceServer};
use pb::fail2ban_service_server::Fail2banServiceServer;
use pb::file_service_server::{FileService, FileServiceServer};
use pb::firewall_service_server::FirewallServiceServer;
use pb::monitor_service_server::{MonitorService, MonitorServiceServer};
use pb::process_service_server::{ProcessService, ProcessServiceServer};
use pb::schedule_service_server::ScheduleServiceServer;
use pb::source_service_server::{SourceService, SourceServiceServer};
use pb::system_service_server::{SystemService, SystemServiceServer};
use pb::token_service_server::{TokenService, TokenServiceServer};
use pb::user_service_server::{UserService, UserServiceServer};
use pb::web_server_service_server::WebServerServiceServer;
use pb::wireguard_service_server::WireguardServiceServer;

/// gRPC routes as an axum router (mounted next to REST on one listener).
pub fn routes(state: Arc<ApiState>) -> Router {
    tonic::service::Routes::new(DaemonServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(AppServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(SystemServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(MonitorServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(ProcessServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(TokenServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(SourceServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(CredentialServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(FileServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(UserServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(DockerServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(BackupServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(ScheduleServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(WebServerServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(FirewallServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(Fail2banServiceServer::new(Grpc(Arc::clone(&state))))
        .add_service(WireguardServiceServer::new(Grpc(state)))
        .into_axum_router()
}

pub(super) struct Grpc(pub(super) Arc<ApiState>);

/// The caller's context, stamped into the request extensions by the
/// transport middleware: the full-visibility context after bearer auth
/// (TCP), the peer-cred context on the unix socket. Absence means a
/// middleware bug — fail closed with an unprivileged nobody context
/// rather than defaulting to full visibility.
pub(super) fn ctx_of<T>(request: &Request<T>) -> UserContext {
    request
        .extensions()
        .get::<UserContext>()
        .cloned()
        .unwrap_or(UserContext {
            uid: u32::MAX,
            name: "unauthenticated".into(),
            is_root: false,
        })
}

/// anyhow errors → gRPC status. Typed [`files::FileError`]s keep their own
/// code; "not found" text otherwise keeps its code too; everything
/// else becomes INTERNAL with the message preserved.
pub(super) fn to_status(err: anyhow::Error) -> Status {
    let msg = format!("{err:#}");
    if let Some(err) = err.downcast_ref::<files::FileError>() {
        use files::FileError as F;
        return match err {
            F::NotFound(_) => Status::not_found(msg),
            F::Exists(_) => Status::already_exists(msg),
            F::PermissionDenied(_) | F::Protected(_) | F::OutsideScope(_) => {
                Status::permission_denied(msg)
            }
            F::InvalidPath(_) | F::InvalidArchive(_) | F::DestinationInsideSource { .. } => {
                Status::invalid_argument(msg)
            }
            F::UnknownUser(_) | F::UnknownGroup(_) => Status::invalid_argument(msg),
            F::NotADirectory(_) | F::IsADirectory(_) | F::DirectoryNotEmpty(_) => {
                Status::failed_precondition(msg)
            }
            F::Io(..) => Status::internal(msg),
        };
    }
    if let Some(err) = err.downcast_ref::<crate::daemon::exec::ModuleError>() {
        use crate::daemon::exec::ModuleError as M;
        return match err {
            M::Invalid(_) => Status::invalid_argument(msg),
            M::Precondition(_) => Status::failed_precondition(msg),
            M::NotFound(_) => Status::not_found(msg),
        };
    }
    if err.downcast_ref::<super::ContainerOwnedByApp>().is_some() {
        return Status::failed_precondition(msg);
    }
    if let Some(pending) = err.downcast_ref::<crate::daemon::apps::SetupIncomplete>() {
        return setup_incomplete_status(msg, &pending.settings);
    }
    if err
        .downcast_ref::<crate::daemon::progress::Cancelled>()
        .is_some()
    {
        return Status::cancelled(msg);
    }
    if err
        .downcast_ref::<crate::daemon::pkg::image::NotRepullable>()
        .is_some()
        || err.downcast_ref::<pkg::NotRebuildable>().is_some()
    {
        return Status::failed_precondition(msg);
    }
    if let Some(err) = err.downcast_ref::<crate::daemon::monitor::processes::ProcessError>() {
        use crate::daemon::monitor::processes::ProcessError as P;
        return match err {
            P::NotFound(_) => Status::not_found(msg),
            P::Replaced(_) => Status::failed_precondition(msg),
            P::Protected { .. } | P::PermissionDenied(_) => Status::permission_denied(msg),
            P::InvalidPid(_) => Status::invalid_argument(msg),
            P::Io(..) => Status::internal(msg),
        };
    }
    // A configured credential that git rejected: explicit, never the
    // generic internal error (the platform would render it as a bare 502).
    if err
        .downcast_ref::<crate::daemon::pkg::auth::AuthRejected>()
        .is_some()
    {
        return Status::permission_denied(msg);
    }
    if let Some(err) = err.downcast_ref::<users::UserError>() {
        use users::UserError as U;
        return match err {
            U::NotFound(_) => Status::not_found(msg),
            U::AlreadyExists(_) => Status::already_exists(msg),
            U::Protected(_) => Status::permission_denied(msg),
            U::InvalidInput(_) | U::UnknownGroup(_) => Status::invalid_argument(msg),
            U::CommandFailed { .. } => Status::failed_precondition(msg),
            U::Io(..) => Status::internal(msg),
        };
    }
    // Any other git failure (host key, network, missing ref) carries git's
    // own message — surface it instead of an opaque internal error. Checked
    // before "not found": git's "Repository not found" is not a daemon object.
    if msg.contains("git clone failed")
        || msg.contains("git ls-remote failed")
        || msg.contains("git fetch failed")
    {
        return Status::failed_precondition(msg);
    }
    if msg.contains("not found") || msg.contains("не найдено") {
        Status::not_found(msg)
    } else if msg.contains("unsupported")
        || msg.contains("reserved")
        || msg.contains("duplicate")
        || msg.contains("cannot derive")
        || msg.contains("ssh private key")
    {
        Status::invalid_argument(msg)
    } else {
        Status::internal(msg)
    }
}

/// `FAILED_PRECONDITION` for a start refused over unanswered setup
/// questions (DMN-164), marked with metadata a client can tell apart
/// from the other preconditions without parsing the translated message:
/// `asc-error-reason: SETUP_INCOMPLETE` and `asc-setup-settings` — the
/// setting keys, comma-separated. A client offers a forced start on it.
fn setup_incomplete_status(msg: String, settings: &[String]) -> Status {
    let mut status = Status::failed_precondition(msg);
    let metadata = status.metadata_mut();
    metadata.insert(
        "asc-error-reason",
        tonic::metadata::MetadataValue::from_static("SETUP_INCOMPLETE"),
    );
    // Setting keys are identifiers; a key that is not a valid header value
    // only drops the list, never the reason.
    if let Ok(value) = settings.join(",").parse() {
        metadata.insert("asc-setup-settings", value);
    }
    status
}

fn disk_to_pb(usage: &crate::daemon::apps::disk::DiskUsage) -> pb::GetAppDiskResponse {
    pb::GetAppDiskResponse {
        app_dir: usage.app_dir.clone(),
        app_dir_bytes: usage.app_dir_bytes,
        quota_bytes: usage.quota_bytes,
        image_bytes: usage.image_bytes,
        repository_bytes: usage.repository_bytes,
        data_bytes: usage.data_bytes,
        volumes: usage
            .volumes
            .iter()
            .map(|v| pb::AppVolumeUsage {
                entry: v.entry.clone(),
                path: v.path.clone(),
                bytes: v.bytes,
                shared: v.shared,
                counted: v.counted,
            })
            .collect(),
    }
}

fn to_pb(status: &AppStatus) -> pb::App {
    pb::App {
        id: status.meta.id.clone(),
        uuid: status.meta.uuid.clone(),
        name: status.meta.display_name().to_string(),
        kind: status.meta.runtime.kind().to_string(),
        state: match status.state {
            RuntimeState::Running => pb::AppState::Running as i32,
            RuntimeState::Stopped => pb::AppState::Stopped as i32,
        },
        version: status.meta.version.clone().unwrap_or_default(),
        source: status.meta.source.clone().unwrap_or_default(),
        owner: status.meta.owner.name.clone(),
        title: status
            .meta
            .custom_name
            .is_some()
            .then(|| status.meta.name.clone()),
        quota: status.meta.quota.as_ref().map(|q| pb::AppQuota {
            cpu_cores: q.cpu_cores,
            ram_bytes: q.ram_bytes,
            disk_bytes: q.disk_bytes,
        }),
        commit: status.commit.clone(),
        package: status.meta.package.clone(),
        repo_path: status.meta.repo_path.clone(),
        branch: status.meta.branch.clone(),
        compose_services: status
            .compose_services
            .iter()
            .map(|service| pb::AppServiceSummary {
                name: service.name.clone(),
                state: service.state.clone(),
                health: service.health.clone(),
            })
            .collect(),
    }
}

/// One compose service, with its first replica's usage when sampled.
fn service_info_to_pb(
    info: &apps_services::ServiceInfo,
    stats: Option<&super::ContainerStatsRow>,
) -> pb::ComposeServiceInfo {
    pb::ComposeServiceInfo {
        name: info.name.clone(),
        container: info.container.clone(),
        container_id: info.container_id.clone(),
        image: info.image.clone(),
        state: info.state.clone(),
        health: info.health.clone(),
        status: info.status.clone(),
        exit_code: info.exit_code.and_then(|code| i32::try_from(code).ok()),
        started_at: info.started_at,
        ports: info
            .ports
            .iter()
            .map(|port| pb::ContainerPort {
                private_port: port.private as u32,
                public_port: port.public.map(u32::from),
                protocol: port.protocol.clone(),
                ip: port.ip.clone(),
            })
            .collect(),
        replicas: info.replicas,
        buildable: info.buildable,
        has_overrides: info.has_overrides,
        stats: stats.map(container_stats_to_pb),
    }
}

fn service_settings_to_pb(
    overrides: &crate::daemon::apps::compose_override::ServiceOverride,
) -> pb::ComposeServiceSettings {
    pb::ComposeServiceSettings {
        environment: overrides
            .environment
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        cpus: overrides.cpus,
        memory_bytes: overrides.memory_bytes,
        restart: overrides.restart.clone(),
    }
}

fn service_settings_from_pb(
    settings: pb::ComposeServiceSettings,
) -> crate::daemon::apps::compose_override::ServiceOverride {
    crate::daemon::apps::compose_override::ServiceOverride {
        environment: settings.environment.into_iter().collect(),
        cpus: settings.cpus,
        memory_bytes: settings.memory_bytes,
        restart: settings.restart.filter(|r| !r.is_empty()),
    }
}

fn service_action_from_pb(action: i32) -> Result<apps_services::ServiceAction, Status> {
    match pb::AppServiceAction::try_from(action) {
        Ok(pb::AppServiceAction::Start) => Ok(apps_services::ServiceAction::Start),
        Ok(pb::AppServiceAction::Stop) => Ok(apps_services::ServiceAction::Stop),
        Ok(pb::AppServiceAction::Restart) => Ok(apps_services::ServiceAction::Restart),
        Ok(pb::AppServiceAction::Kill) => Ok(apps_services::ServiceAction::Kill),
        _ => Err(Status::invalid_argument(
            "action must be START, STOP, RESTART or KILL",
        )),
    }
}

#[tonic::async_trait]
impl DaemonService for Grpc {
    async fn get_status(
        &self,
        request: Request<pb::GetStatusRequest>,
    ) -> Result<Response<pb::GetStatusResponse>, Status> {
        let (running, total) = self.0.status(ctx_of(&request)).await.map_err(to_status)?;
        Ok(Response::new(pb::GetStatusResponse {
            version: crate::VERSION.to_string(),
            apps_total: total as u32,
            apps_running: running as u32,
            capabilities: super::capabilities(&self.0.config.docker)
                .into_iter()
                .map(|s| s.to_string())
                .collect(),
        }))
    }
}

#[tonic::async_trait]
impl SystemService for Grpc {
    async fn reboot_system(
        &self,
        request: Request<pb::RebootSystemRequest>,
    ) -> Result<Response<pb::RebootSystemResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        self.0.reboot_system().await.map_err(to_status)?;
        Ok(Response::new(pb::RebootSystemResponse { accepted: true }))
    }
}

fn metrics_to_pb(m: &crate::daemon::monitor::SystemMetrics) -> pb::SystemMetrics {
    pb::SystemMetrics {
        timestamp: m.timestamp,
        cpu_usage_percent: m.cpu.usage_percent,
        cpu_cores: m.cpu.cores,
        load1: m.cpu.load1,
        load5: m.cpu.load5,
        load15: m.cpu.load15,
        mem_total: m.memory.total,
        mem_used: m.memory.used,
        mem_available: m.memory.available,
        swap_total: m.memory.swap_total,
        swap_used: m.memory.swap_used,
        uptime_secs: m.uptime_secs,
        disks: m
            .disks
            .iter()
            .map(|d| pb::DiskMetrics {
                mount: d.mount.clone(),
                filesystem: d.filesystem.clone(),
                total: d.total,
                used: d.used,
                available: d.available,
            })
            .collect(),
        network: m
            .network
            .iter()
            .map(|n| pb::NetworkMetrics {
                interface: n.interface.clone(),
                rx_bytes: n.rx_bytes,
                tx_bytes: n.tx_bytes,
                rx_errors: n.rx_errors,
                tx_errors: n.tx_errors,
                rx_bytes_per_sec: n.rx_bytes_per_sec,
                tx_bytes_per_sec: n.tx_bytes_per_sec,
            })
            .collect(),
        gpus: m
            .gpus
            .iter()
            .map(|g| pb::GpuMetrics {
                index: g.index,
                vendor: g.vendor.clone(),
                name: g.name.clone(),
                utilization_percent: g.utilization_percent,
                memory_total: g.memory_total,
                memory_used: g.memory_used,
                temperature_c: g.temperature_c,
                power_watts: g.power_watts,
            })
            .collect(),
        disk_io: m
            .disk_io
            .iter()
            .map(|d| pb::DiskIoMetrics {
                device: d.device.clone(),
                read_bytes: d.read_bytes,
                write_bytes: d.write_bytes,
                read_bytes_per_sec: d.read_bytes_per_sec,
                write_bytes_per_sec: d.write_bytes_per_sec,
                io_ms: d.io_ms,
            })
            .collect(),
        temperatures: m
            .temperatures
            .iter()
            .map(|t| pb::SensorReading {
                kind: t.kind.clone(),
                device_id: t.device_id.clone(),
                chip: t.chip.clone(),
                label: t.label.clone(),
                temperature_c: t.temperature_c,
                max_c: t.max_c,
                crit_c: t.crit_c,
            })
            .collect(),
        fans: m
            .fans
            .iter()
            .map(|f| pb::FanReading {
                chip: f.chip.clone(),
                label: f.label.clone(),
                rpm: f.rpm,
            })
            .collect(),
    }
}

/// Hardware inventory → proto. Kept next to `metrics_to_pb`: the
/// two mirror the monitor module's structs one to one.
fn hardware_to_pb(h: &crate::daemon::monitor::hardware::HardwareInfo) -> pb::HardwareInfo {
    pb::HardwareInfo {
        machine: Some(pb::MachineInfo {
            machine_type: h.machine.machine_type.clone(),
            virtualization: h.machine.virtualization.clone(),
            hypervisor_vendor: h.machine.hypervisor_vendor.clone(),
            system_vendor: h.machine.system_vendor.clone(),
            product_name: h.machine.product_name.clone(),
        }),
        cpu: Some(pb::CpuInfo {
            vendor: h.cpu.vendor.clone(),
            model: h.cpu.model.clone(),
            sockets: h.cpu.sockets,
            physical_cores: h.cpu.physical_cores,
            threads: h.cpu.threads,
            max_mhz: h.cpu.max_mhz,
        }),
        board: Some(pb::BoardInfo {
            vendor: h.board.vendor.clone(),
            name: h.board.name.clone(),
            version: h.board.version.clone(),
            bios_vendor: h.board.bios_vendor.clone(),
            bios_version: h.board.bios_version.clone(),
            bios_date: h.board.bios_date.clone(),
        }),
        memory: Some(pb::MemoryInfo {
            total_bytes: h.memory.total_bytes,
            modules: h
                .memory
                .modules
                .iter()
                .map(|m| pb::MemoryModule {
                    slot: m.slot.clone(),
                    size_bytes: m.size_bytes,
                    kind: m.kind.clone(),
                    speed_mts: m.speed_mts,
                    configured_speed_mts: m.configured_speed_mts,
                    manufacturer: m.manufacturer.clone(),
                    part_number: m.part_number.clone(),
                })
                .collect(),
        }),
        disks: h
            .disks
            .iter()
            .map(|d| pb::DiskInfo {
                name: d.name.clone(),
                model: d.model.clone(),
                vendor: d.vendor.clone(),
                size_bytes: d.size_bytes,
                kind: d.kind.clone(),
                transport: d.transport.clone(),
            })
            .collect(),
        gpus: h
            .gpus
            .iter()
            .map(|g| pb::GpuInfo {
                id: g.id.clone(),
                vendor: g.vendor.clone(),
                pci_id: g.pci_id.clone(),
                model: g.model.clone(),
                vram_bytes: g.vram_bytes,
                driver: g.driver.clone(),
                uuid: g.uuid.clone(),
                render_node: g.render_node.clone(),
                card_node: g.card_node.clone(),
                attachable: g.attachable,
                attach_hint: g.attach_hint.clone(),
            })
            .collect(),
    }
}

fn interface_to_pb(i: &crate::daemon::monitor::NetworkInterface) -> pb::NetworkInterface {
    pb::NetworkInterface {
        name: i.name.clone(),
        mac: i.mac.clone(),
        mtu: i.mtu,
        state: i.state.clone(),
        is_loopback: i.is_loopback,
        addresses: i
            .addresses
            .iter()
            .map(|a| pb::InterfaceAddress {
                address: a.address.clone(),
                prefix_len: a.prefix_len,
                family: a.family.clone(),
                scope: a.scope.clone(),
            })
            .collect(),
    }
}

#[tonic::async_trait]
impl MonitorService for Grpc {
    type StreamSystemMetricsStream =
        Pin<Box<dyn Stream<Item = Result<pb::SystemMetrics, Status>> + Send>>;

    async fn get_system_metrics(
        &self,
        _request: Request<pb::GetSystemMetricsRequest>,
    ) -> Result<Response<pb::GetSystemMetricsResponse>, Status> {
        let metrics = self
            .0
            .monitor
            .latest()
            .ok_or_else(|| Status::unavailable("no metrics samples yet, retry shortly"))?;
        Ok(Response::new(pb::GetSystemMetricsResponse {
            metrics: Some(metrics_to_pb(&metrics)),
        }))
    }

    async fn get_monitor_settings(
        &self,
        _request: Request<pb::GetMonitorSettingsRequest>,
    ) -> Result<Response<pb::MonitorSettings>, Status> {
        let settings = self.0.monitor.settings();
        Ok(Response::new(pb::MonitorSettings {
            interval_ms: settings.interval_ms,
            idle_interval_ms: settings.idle_interval_ms,
        }))
    }

    async fn set_monitor_settings(
        &self,
        request: Request<pb::SetMonitorSettingsRequest>,
    ) -> Result<Response<pb::MonitorSettings>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let settings = self
            .0
            .set_monitor_settings(ctx, req.interval_ms, req.idle_interval_ms)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::MonitorSettings {
            interval_ms: settings.interval_ms,
            idle_interval_ms: settings.idle_interval_ms,
        }))
    }

    async fn get_metrics_history(
        &self,
        request: Request<pb::GetMetricsHistoryRequest>,
    ) -> Result<Response<pb::GetMetricsHistoryResponse>, Status> {
        let limit = request.into_inner().limit as usize;
        let samples = self.0.monitor.history(limit);
        Ok(Response::new(pb::GetMetricsHistoryResponse {
            samples: samples.iter().map(metrics_to_pb).collect(),
        }))
    }

    async fn stream_system_metrics(
        &self,
        _request: Request<pb::StreamSystemMetricsRequest>,
    ) -> Result<Response<Self::StreamSystemMetricsStream>, Status> {
        // Subscribe before reading `latest()`: the other order would drop a
        // sample taken between the two calls.
        let rx = self.0.monitor.subscribe();
        // The sample already in the buffer is the first frame, so a
        // panel that just connected paints immediately instead of waiting out
        // a whole sampling interval. Repeating it as the next broadcast frame
        // is harmless — the client only ever renders the newest numbers.
        let pending = self.0.monitor.latest();
        // unfold rather than a broadcast-to-Stream adapter crate: a `Lagged`
        // receiver is not a stream error here, it is "skip ahead and keep
        // going" — the panel wants the newest numbers, not a gap-free log.
        let stream = futures_util::stream::unfold((pending, rx), |(pending, mut rx)| async move {
            if let Some(sample) = pending {
                return Some((Ok(metrics_to_pb(&sample)), (None, rx)));
            }
            loop {
                match rx.recv().await {
                    Ok(sample) => return Some((Ok(metrics_to_pb(&sample)), (None, rx))),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_network_interfaces(
        &self,
        _request: Request<pb::ListNetworkInterfacesRequest>,
    ) -> Result<Response<pb::ListNetworkInterfacesResponse>, Status> {
        let interfaces =
            tokio::task::spawn_blocking(crate::daemon::monitor::network::list_interfaces)
                .await
                .map_err(|err| Status::internal(err.to_string()))?;
        Ok(Response::new(pb::ListNetworkInterfacesResponse {
            interfaces: interfaces.iter().map(interface_to_pb).collect(),
        }))
    }

    async fn get_hardware_info(
        &self,
        request: Request<pb::GetHardwareInfoRequest>,
    ) -> Result<Response<pb::HardwareInfo>, Status> {
        let refresh = request.into_inner().refresh;
        let info = tokio::task::spawn_blocking(move || {
            crate::daemon::monitor::hardware::hardware_info(refresh)
        })
        .await
        .map_err(|err| Status::internal(err.to_string()))?;
        Ok(Response::new(hardware_to_pb(&info)))
    }

    async fn list_listening_ports(
        &self,
        request: Request<pb::ListListeningPortsRequest>,
    ) -> Result<Response<pb::ListListeningPortsResponse>, Status> {
        let ctx = ctx_of(&request);
        let rows = self.0.listening_ports(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::ListListeningPortsResponse {
            ports: rows.iter().map(listening_port_to_pb).collect(),
        }))
    }
}

#[tonic::async_trait]
impl ProcessService for Grpc {
    async fn list_processes(
        &self,
        request: Request<pb::ListProcessesRequest>,
    ) -> Result<Response<pb::ListProcessesResponse>, Status> {
        let ctx = ctx_of(&request);
        let include_kernel_threads = request.into_inner().include_kernel_threads;
        let list = self
            .0
            .list_processes(ctx, include_kernel_threads)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListProcessesResponse {
            processes: list.processes.iter().map(process_to_pb).collect(),
            memory_total_bytes: list.memory_total_bytes,
            cpu_count: list.cpu_count,
        }))
    }

    async fn signal_process(
        &self,
        request: Request<pb::SignalProcessRequest>,
    ) -> Result<Response<pb::SignalProcessResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let signal = process_signal_from_pb(req.signal)?;
        self.0
            .signal_process(ctx, req.pid, signal, req.expected_start_ticks)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SignalProcessResponse {}))
    }
}

/// `pb::ProcessSignal` -> the monitor's closed signal set, refusing the zero
/// value.
fn process_signal_from_pb(
    signal: i32,
) -> Result<crate::daemon::monitor::processes::Signal, Status> {
    use crate::daemon::monitor::processes::Signal as S;
    match pb::ProcessSignal::try_from(signal) {
        Ok(pb::ProcessSignal::Term) => Ok(S::Term),
        Ok(pb::ProcessSignal::Kill) => Ok(S::Kill),
        Ok(pb::ProcessSignal::Hup) => Ok(S::Hup),
        Ok(pb::ProcessSignal::Int) => Ok(S::Int),
        Ok(pb::ProcessSignal::Stop) => Ok(S::Stop),
        Ok(pb::ProcessSignal::Cont) => Ok(S::Cont),
        Ok(pb::ProcessSignal::Usr1) => Ok(S::Usr1),
        Ok(pb::ProcessSignal::Usr2) => Ok(S::Usr2),
        _ => Err(Status::invalid_argument("signal must be set")),
    }
}

fn process_to_pb(row: &super::ProcessRow) -> pb::Process {
    let p = &row.info;
    pb::Process {
        pid: p.pid,
        ppid: p.ppid,
        name: p.name.clone(),
        command: p.command.clone(),
        uid: p.uid,
        user: p.user.clone(),
        state: p.state.clone(),
        cpu_percent: p.cpu_percent,
        rss_bytes: p.rss_bytes,
        virtual_bytes: p.virtual_bytes,
        threads: p.threads,
        nice: p.nice,
        started_at: p.started_at,
        start_ticks: p.start_ticks,
        kernel_thread: p.kernel_thread,
        container_id: p.container_id.clone(),
        container_name: row.container_name.clone(),
        app_id: row.app_id.clone(),
        app_uuid: row.app_uuid.clone(),
        protected_reason: p.protected_reason.map(str::to_string),
    }
}

fn listening_port_to_pb(row: &super::ListeningPortRow) -> pb::ListeningPort {
    pb::ListeningPort {
        port: row.port as u32,
        protocol: row.protocol.to_string(),
        address: row.address.clone(),
        family: row.family.to_string(),
        pid: row.pid,
        process: row.process.clone(),
        command: row.command.clone(),
        container_id: row.container_id.clone(),
        container_name: row.container_name.clone(),
        app_id: row.app_id.clone(),
        app_uuid: row.app_uuid.clone(),
        declared_only: row.declared_only,
        is_daemon: row.is_daemon,
    }
}

/// Shared by `install_app` and `install_app_stream`: both end in the same
/// result shape, one returned directly, the other as the last stream event.
fn install_outcome_to_pb(outcome: InstallOutcome) -> pb::InstallAppResponse {
    match outcome {
        InstallOutcome::App(report) => pb::InstallAppResponse {
            id: report.id,
            version: report.version,
            apps: vec![],
            skipped: vec![],
            license_required: None,
            requirements_not_met: None,
            auth_required: None,
        },
        InstallOutcome::Stack {
            stack,
            installed,
            skipped,
        } => pb::InstallAppResponse {
            id: stack,
            version: installed
                .first()
                .map(|r| r.version.clone())
                .unwrap_or_default(),
            apps: installed
                .into_iter()
                .map(|r| pb::InstalledApp {
                    id: r.id,
                    version: r.version,
                })
                .collect(),
            skipped,
            license_required: None,
            requirements_not_met: None,
            auth_required: None,
        },
    }
}

fn repull_outcome_to_pb(
    outcome: pkg::image::RepullOutcome,
    restarted: bool,
) -> pb::RepullAppResponse {
    pb::RepullAppResponse {
        image: outcome.image,
        image_id: outcome.image_id,
        previous_image_id: outcome.previous_image_id,
        updated: outcome.changed,
        restarted,
    }
}

/// The inspected package in its wire form. `compose_available`
/// reflects whether the `docker compose` plugin was found on this host
/// — unlike every other method, `DockerCompose.supported()` cannot
/// be a pure function of the kind alone.
fn package_info_to_pb(
    info: pkg::PackageInfo,
    compose_available: bool,
    git_url: &str,
) -> pb::InspectPackageResponse {
    // Built before the fields below move out of `info`.
    let license = info.license.map(|license| pb::LicenseRequiredDetail {
        package: info.name.clone(),
        source: "git".to_string(),
        git: git_url.to_string(),
        license,
    });
    let requirements_not_met = info.shortfall.map(requirements_not_met_detail);
    // Same shape GetAppSettingsResponse.settings_json carries; a
    // SettingsFile always serializes, so a failure here is not worth an error.
    let settings_json = info
        .settings
        .as_ref()
        .and_then(|settings| serde_json::to_string(settings).ok());
    pb::InspectPackageResponse {
        kind: match info.kind {
            pkg::PackageKind::Unknown => pb::PackageKind::Unspecified as i32,
            pkg::PackageKind::App => pb::PackageKind::App as i32,
            pkg::PackageKind::Stack => pb::PackageKind::Stack as i32,
        },
        name: info.name,
        version: info.version,
        title: info.title,
        description: info.description,
        requirements: info.requirements.as_ref().map(requirements_to_pb),
        apps: info
            .apps
            .into_iter()
            .map(|app| pb::StackApp {
                name: app.name,
                app_id: app.app_id,
                version: app.version,
                title: app.title,
                description: app.description,
                optional: app.optional,
                depends_on: app.depends_on,
                requirements: app.requirements.as_ref().map(requirements_to_pb),
            })
            .collect(),
        methods: info
            .methods
            .into_iter()
            .map(|method| detected_method_to_pb(method, compose_available))
            .collect(),
        auth_required: None,
        license,
        requirements_not_met,
        settings_json,
    }
}

/// Reverse of `detected_method_to_pb`'s kind mapping: which method the
/// caller wants `InstallApp`/`InstallAppStream` to install as,
/// rather than reading whatever manifest happens to be at the package root.
/// `Unspecified`/`AscManifest`/`AscStack` all mean "read the package's own
/// manifest normally" — `install_one` already does that when given `None`.
fn install_method_from_pb(kind: i32) -> Option<pkg::InstallMethod> {
    match pb::InstallMethodKind::try_from(kind).unwrap_or_default() {
        pb::InstallMethodKind::Unspecified
        | pb::InstallMethodKind::AscManifest
        | pb::InstallMethodKind::AscStack => None,
        pb::InstallMethodKind::DockerCompose => Some(pkg::InstallMethod::DockerCompose),
        pb::InstallMethodKind::Dockerfile => Some(pkg::InstallMethod::Dockerfile),
        pb::InstallMethodKind::Swarm => Some(pkg::InstallMethod::Swarm),
        pb::InstallMethodKind::Kubernetes => Some(pkg::InstallMethod::Kubernetes),
        pb::InstallMethodKind::Helm => Some(pkg::InstallMethod::Helm),
    }
}

fn detected_method_to_pb(
    method: pkg::DetectedMethod,
    compose_available: bool,
) -> pb::DetectedInstallMethod {
    let kind = match method.kind {
        pkg::InstallMethod::AscManifest => pb::InstallMethodKind::AscManifest,
        pkg::InstallMethod::AscStack => pb::InstallMethodKind::AscStack,
        pkg::InstallMethod::DockerCompose => pb::InstallMethodKind::DockerCompose,
        pkg::InstallMethod::Dockerfile => pb::InstallMethodKind::Dockerfile,
        pkg::InstallMethod::Swarm => pb::InstallMethodKind::Swarm,
        pkg::InstallMethod::Kubernetes => pb::InstallMethodKind::Kubernetes,
        pkg::InstallMethod::Helm => pb::InstallMethodKind::Helm,
    };
    // DockerCompose is the one method whose support depends on the host, not
    // just the kind — everything else is a pure function of `supported()`.
    let supported = method.kind.installable(compose_available);
    pb::DetectedInstallMethod {
        kind: kind as i32,
        files: method.files,
        supported,
        unsupported_reason: if supported {
            String::new()
        } else {
            unsupported_reason(method.kind)
        },
        items: method.items,
    }
}

/// Plain English, not translated through the daemon's CLI i18n system: this
/// is API data the platform's own (already localized) UI reads, not a
/// message the CLI ever prints on its own.
fn unsupported_reason(kind: pkg::InstallMethod) -> String {
    match kind {
        pkg::InstallMethod::AscManifest
        | pkg::InstallMethod::AscStack
        | pkg::InstallMethod::Dockerfile => String::new(),
        pkg::InstallMethod::DockerCompose => {
            "the docker compose plugin is not available on this host".into()
        }
        pkg::InstallMethod::Swarm => "Docker Swarm stacks are not supported".into(),
        pkg::InstallMethod::Kubernetes => "Kubernetes manifests are not supported".into(),
        pkg::InstallMethod::Helm => "Helm charts are not supported".into(),
    }
}

/// See InspectPackageResponse.auth_required / InstallAppResponse.auth_required.
fn auth_required_to_pb(required: &pkg::auth::AuthRequired) -> pb::AuthRequiredDetail {
    pb::AuthRequiredDetail {
        url: required.url.clone(),
        pattern: pkg::auth::normalize(&required.url),
        transport: if pkg::auth::is_ssh_url(&required.url) {
            "ssh".into()
        } else {
            "https".into()
        },
    }
}

fn requirements_to_pb(
    requirements: &crate::daemon::pkg::manifest::Requirements,
) -> pb::PackageRequirements {
    pb::PackageRequirements {
        ram: requirements.ram.clone(),
        disk: requirements.disk.clone(),
        cpu: requirements.cpu,
    }
}

/// `LicenseRequired` is not a gRPC error: the caller's request otherwise
/// succeeded, it just needs a consent round trip. `install_app`
/// and `install_app_stream` catch the typed error before it would reach
/// [`to_status`] and render it through this instead.
fn license_required_to_pb(required: pkg::LicenseRequired) -> pb::InstallAppResponse {
    pb::InstallAppResponse {
        license_required: Some(pb::LicenseRequiredDetail {
            package: required.package,
            source: required.source,
            git: required.git,
            license: required.license,
        }),
        ..Default::default()
    }
}

/// `RequirementsNotMet` is the same non-error shape as `LicenseRequired`:
/// the caller renders its own "not enough resources" screen and
/// retries with `force = true`.
fn requirements_not_met_to_pb(not_met: pkg::RequirementsNotMet) -> pb::InstallAppResponse {
    pb::InstallAppResponse {
        requirements_not_met: Some(requirements_not_met_detail(not_met)),
        ..Default::default()
    }
}

/// The wire form of a resource shortfall — an install's typed error and the
/// inspect preflight alike.
fn requirements_not_met_detail(not_met: pkg::RequirementsNotMet) -> pb::RequirementsNotMetDetail {
    pb::RequirementsNotMetDetail {
        app: not_met.app,
        shortages: not_met
            .shortages
            .into_iter()
            .map(|s| pb::ResourceShortage {
                resource: s.resource,
                need: s.need,
                have: s.have,
            })
            .collect(),
    }
}

/// Shared by `install_app` and `install_app_stream`: catches the three
/// "otherwise succeeded, needs one more round trip" install errors
/// (`LicenseRequired`, `RequirementsNotMet`, `AuthRequired`) before they
/// would reach [`to_status`] and renders each as a normal, successful
/// response instead of a bare INTERNAL status.
/// (`to_status` has no downcast for `pkg::auth::AuthRequired`.)
fn install_error_to_pb(err: anyhow::Error) -> Result<pb::InstallAppResponse, Status> {
    let err = match err.downcast::<pkg::LicenseRequired>() {
        Ok(required) => return Ok(license_required_to_pb(required)),
        Err(err) => err,
    };
    let err = match err.downcast::<pkg::RequirementsNotMet>() {
        Ok(not_met) => return Ok(requirements_not_met_to_pb(not_met)),
        Err(err) => err,
    };
    match err.downcast::<pkg::auth::AuthRequired>() {
        Ok(required) => Ok(pb::InstallAppResponse {
            auth_required: Some(auth_required_to_pb(&required)),
            ..Default::default()
        }),
        Err(err) => Err(to_status(err)),
    }
}

/// Shared by `upgrade_app` and `upgrade_app_stream`: both end in the same
/// result shape, one returned directly, the other as the last stream event.
/// `UpgradeAppRequest.branch`/`.tag` -> the upgrade target. They
/// are mutually exclusive: naming both would leave it unclear whether the app
/// should follow a branch afterwards.
fn upgrade_target(
    branch: Option<String>,
    tag: Option<String>,
) -> Result<crate::daemon::pkg::UpgradeRef, Status> {
    use crate::daemon::pkg::UpgradeRef;
    match (branch, tag) {
        (Some(_), Some(_)) => Err(Status::invalid_argument(
            "give either a branch or a tag, not both",
        )),
        (Some(branch), None) => Ok(UpgradeRef::Branch(branch)),
        (None, Some(tag)) => Ok(UpgradeRef::Tag(tag)),
        (None, None) => Ok(UpgradeRef::Spec),
    }
}

fn upgrade_outcome_to_pb(outcome: pkg::UpgradeOutcome) -> pb::UpgradeAppResponse {
    match outcome {
        pkg::UpgradeOutcome::Upgraded {
            id,
            from,
            to,
            from_commit,
            to_commit,
        } => pb::UpgradeAppResponse {
            id,
            from,
            to,
            from_commit,
            to_commit,
            up_to_date: false,
        },
        pkg::UpgradeOutcome::UpToDate { id, version } => pb::UpgradeAppResponse {
            id,
            from: Some(version.clone()),
            to: version,
            from_commit: None,
            to_commit: None,
            up_to_date: true,
        },
    }
}

/// Shared by `rebuild_app` and `rebuild_app_stream`.
fn rebuild_outcome_to_pb(outcome: pkg::RebuildOutcome) -> pb::RebuildAppResponse {
    pb::RebuildAppResponse {
        id: outcome.id,
        services: outcome.services,
        from_commit: outcome.from_commit,
        to_commit: outcome.to_commit,
        source_updated: outcome.source_updated,
        running: outcome.running,
    }
}

/// Shared by `clone_app` and `clone_app_stream`: both end in the same
/// `CloneAppResponse` shape, one returned directly, the other as the last
/// stream event.
fn clone_outcome_to_pb(
    meta: crate::daemon::apps::meta::AppMeta,
    copied_bytes: u64,
) -> pb::CloneAppResponse {
    pb::CloneAppResponse {
        id: meta.id,
        name: meta.custom_name,
        copied_bytes,
    }
}

#[tonic::async_trait]
impl AppService for Grpc {
    type InstallAppStreamStream =
        Pin<Box<dyn Stream<Item = Result<pb::InstallAppEvent, Status>> + Send>>;
    type UpgradeAppStreamStream =
        Pin<Box<dyn Stream<Item = Result<pb::UpgradeAppEvent, Status>> + Send>>;
    type RepullAppStreamStream =
        Pin<Box<dyn Stream<Item = Result<pb::RepullAppEvent, Status>> + Send>>;
    type CloneAppStreamStream =
        Pin<Box<dyn Stream<Item = Result<pb::CloneAppEvent, Status>> + Send>>;
    type RebuildAppStreamStream =
        Pin<Box<dyn Stream<Item = Result<pb::RebuildAppEvent, Status>> + Send>>;

    async fn list_apps(
        &self,
        request: Request<pb::ListAppsRequest>,
    ) -> Result<Response<pb::ListAppsResponse>, Status> {
        let apps = self
            .0
            .list_apps(ctx_of(&request))
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListAppsResponse {
            apps: apps.iter().map(to_pb).collect(),
        }))
    }

    async fn get_app(
        &self,
        request: Request<pb::GetAppRequest>,
    ) -> Result<Response<pb::GetAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let status = self
            .0
            .get_app(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::GetAppResponse {
            app: Some(to_pb(&status)),
        }))
    }

    async fn get_app_disk(
        &self,
        request: Request<pb::GetAppDiskRequest>,
    ) -> Result<Response<pb::GetAppDiskResponse>, Status> {
        let ctx = ctx_of(&request);
        let (_, usage) = self
            .0
            .app_disk(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(disk_to_pb(&usage)))
    }

    async fn get_app_image(
        &self,
        request: Request<pb::GetAppImageRequest>,
    ) -> Result<Response<pb::GetAppImageResponse>, Status> {
        use crate::daemon::pkg::image::ImageState;
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let status = self
            .0
            .app_image(ctx, req.id, req.check_remote)
            .await
            .map_err(to_status)?;
        let Some(status) = status else {
            return Ok(Response::new(pb::GetAppImageResponse::default()));
        };
        let state = match status.state {
            ImageState::UpToDate => pb::ImageUpdateState::UpToDate,
            ImageState::UpdateAvailable => pb::ImageUpdateState::UpdateAvailable,
            ImageState::RestartRequired => pb::ImageUpdateState::RestartRequired,
            ImageState::Unknown => pb::ImageUpdateState::Unknown,
        };
        Ok(Response::new(pb::GetAppImageResponse {
            image: Some(status.image),
            tag: status.tag,
            built_locally: status.built_locally,
            repullable: status.repullable,
            image_id: status.image_id,
            digest: status.digest,
            version: status.version,
            created: status.created,
            running_image_id: status.running_image_id,
            remote_digest: status.remote_digest,
            remote_error: status.remote_error,
            state: state as i32,
        }))
    }

    async fn repull_app(
        &self,
        request: Request<pb::RepullAppRequest>,
    ) -> Result<Response<pb::RepullAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let (outcome, restarted) = self
            .0
            .repull_app(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(repull_outcome_to_pb(outcome, restarted)))
    }

    async fn repull_app_stream(
        &self,
        request: Request<pb::RepullAppRequest>,
    ) -> Result<Response<Self::RepullAppStreamStream>, Status> {
        let ctx = ctx_of(&request);
        let rx = self.0.repull_stream(ctx, request.into_inner().id);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Some(super::RepullStreamEvent::Line(line)) => Some((
                    Ok(pb::RepullAppEvent {
                        event: Some(pb::repull_app_event::Event::Line(line)),
                    }),
                    rx,
                )),
                Some(super::RepullStreamEvent::Done(Ok((outcome, restarted)))) => Some((
                    Ok(pb::RepullAppEvent {
                        event: Some(pb::repull_app_event::Event::Result(repull_outcome_to_pb(
                            outcome, restarted,
                        ))),
                    }),
                    rx,
                )),
                Some(super::RepullStreamEvent::Done(Err(err))) => Some((Err(to_status(err)), rx)),
                None => None,
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn install_app(
        &self,
        request: Request<pb::InstallAppRequest>,
    ) -> Result<Response<pb::InstallAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let source = Some(request.source).filter(|s| !s.is_empty());
        match self
            .0
            .install(
                ctx,
                request.spec,
                source,
                request.name,
                request.branch,
                request.tag,
                request.path,
                request.stack_app,
                request.license_ack,
                // The image-source choice has no gRPC field yet; a
                // both-image manifest surfaces ImageChoiceRequired here. The
                // interactive flow is the CLI/REST path.
                None,
                request.force,
                request.install_method.and_then(install_method_from_pb),
            )
            .await
        {
            Ok(outcome) => Ok(Response::new(install_outcome_to_pb(outcome))),
            Err(err) => install_error_to_pb(err).map(Response::new),
        }
    }

    /// Streamed sibling of `install_app`: the platform's install
    /// dialog uses this one instead, so an operator watching it sees the
    /// package clone / image pull / image build happen live rather than a
    /// spinner that resolves minutes later with no way to tell progress from
    /// a hang. A disconnect here does not cancel the install — see
    /// `ApiState::install_stream`.
    async fn install_app_stream(
        &self,
        request: Request<pb::InstallAppRequest>,
    ) -> Result<Response<Self::InstallAppStreamStream>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let source = Some(request.source).filter(|s| !s.is_empty());
        let install_method = request.install_method.and_then(install_method_from_pb);
        let rx = self.0.install_stream(
            ctx,
            request.spec,
            source,
            request.name,
            request.branch,
            request.tag,
            request.path,
            request.stack_app,
            request.license_ack,
            None,
            request.force,
            install_method,
        );
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Some(super::InstallStreamEvent::Line(line)) => Some((
                    Ok(pb::InstallAppEvent {
                        event: Some(pb::install_app_event::Event::Line(line)),
                    }),
                    rx,
                )),
                Some(super::InstallStreamEvent::Done(Ok(outcome))) => Some((
                    Ok(pb::InstallAppEvent {
                        event: Some(pb::install_app_event::Event::Result(install_outcome_to_pb(
                            outcome,
                        ))),
                    }),
                    rx,
                )),
                Some(super::InstallStreamEvent::Done(Err(err))) => Some((
                    install_error_to_pb(err).map(|response| pb::InstallAppEvent {
                        event: Some(pb::install_app_event::Event::Result(response)),
                    }),
                    rx,
                )),
                None => None,
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_app_versions(
        &self,
        request: Request<pb::ListAppVersionsRequest>,
    ) -> Result<Response<pb::ListAppVersionsResponse>, Status> {
        let ctx = ctx_of(&request);
        let refs = self
            .0
            .list_app_versions(ctx, request.into_inner().git_url)
            .await
            .map_err(to_status)?;
        let latest = refs.latest_tag().map(str::to_string);
        Ok(Response::new(pb::ListAppVersionsResponse {
            tags: refs.tags,
            latest,
            branches: refs.branches,
        }))
    }

    async fn inspect_package(
        &self,
        request: Request<pb::InspectPackageRequest>,
    ) -> Result<Response<pb::InspectPackageResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let git_url = request.git_url.clone();
        match self
            .0
            .inspect_package(
                ctx,
                request.git_url,
                request.branch,
                request.tag,
                request.path,
            )
            .await
        {
            Ok(info) => Ok(Response::new(package_info_to_pb(
                info,
                crate::daemon::compose::available(&self.0.config.docker),
                &git_url,
            ))),
            // The repository is private and nothing the caller configured
            // opens it — not a gRPC error, the same "otherwise
            // succeeded, needs one more round trip" shape install_error_to_pb
            // gives InstallAppResponse.
            Err(err) => match err.downcast::<pkg::auth::AuthRequired>() {
                Ok(required) => Ok(Response::new(pb::InspectPackageResponse {
                    auth_required: Some(auth_required_to_pb(&required)),
                    ..Default::default()
                })),
                Err(err) => Err(to_status(err)),
            },
        }
    }

    async fn upgrade_app(
        &self,
        request: Request<pb::UpgradeAppRequest>,
    ) -> Result<Response<pb::UpgradeAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let outcome = self
            .0
            .upgrade(
                ctx,
                request.spec,
                upgrade_target(request.branch, request.tag)?,
            )
            .await
            .map_err(to_status)?;
        Ok(Response::new(upgrade_outcome_to_pb(outcome)))
    }

    /// Streamed sibling of `upgrade_app`, mirroring `install_app_stream`
    /// exactly: the danger-zone upgrade dialog watches this one so a slow
    /// upgrade (a big new image pull) doesn't look like a hang. A disconnect
    /// here does not cancel the upgrade — see `ApiState::upgrade_stream`.
    async fn upgrade_app_stream(
        &self,
        request: Request<pb::UpgradeAppRequest>,
    ) -> Result<Response<Self::UpgradeAppStreamStream>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let target = upgrade_target(request.branch, request.tag)?;
        let rx = self.0.upgrade_stream(ctx, request.spec, target);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Some(super::UpgradeStreamEvent::Line(line)) => Some((
                    Ok(pb::UpgradeAppEvent {
                        event: Some(pb::upgrade_app_event::Event::Line(line)),
                    }),
                    rx,
                )),
                Some(super::UpgradeStreamEvent::Done(Ok(outcome))) => Some((
                    Ok(pb::UpgradeAppEvent {
                        event: Some(pb::upgrade_app_event::Event::Result(upgrade_outcome_to_pb(
                            outcome,
                        ))),
                    }),
                    rx,
                )),
                Some(super::UpgradeStreamEvent::Done(Err(err))) => Some((Err(to_status(err)), rx)),
                None => None,
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn clone_app(
        &self,
        request: Request<pb::CloneAppRequest>,
    ) -> Result<Response<pb::CloneAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let (meta, copied_bytes) = self
            .0
            .clone_app(ctx, request.id, request.name)
            .await
            .map_err(to_status)?;
        Ok(Response::new(clone_outcome_to_pb(meta, copied_bytes)))
    }

    /// Streamed sibling of `clone_app`, mirroring
    /// `upgrade_app_stream` exactly: the danger-zone clone dialog watches
    /// this one so a large copy doesn't look like a hang. A disconnect here
    /// does not cancel the clone — see `ApiState::clone_app_stream`.
    async fn clone_app_stream(
        &self,
        request: Request<pb::CloneAppRequest>,
    ) -> Result<Response<Self::CloneAppStreamStream>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let rx = self.0.clone_app_stream(ctx, request.id, request.name);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Some(super::CloneStreamEvent::Line(line)) => Some((
                    Ok(pb::CloneAppEvent {
                        event: Some(pb::clone_app_event::Event::Line(line)),
                    }),
                    rx,
                )),
                Some(super::CloneStreamEvent::Done(outcome)) => Some((
                    match *outcome {
                        Ok((meta, copied_bytes)) => Ok(pb::CloneAppEvent {
                            event: Some(pb::clone_app_event::Event::Result(clone_outcome_to_pb(
                                meta,
                                copied_bytes,
                            ))),
                        }),
                        Err(err) => Err(to_status(err)),
                    },
                    rx,
                )),
                None => None,
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn rename_app(
        &self,
        request: Request<pb::RenameAppRequest>,
    ) -> Result<Response<pb::RenameAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let status = self
            .0
            .rename(ctx, req.id, req.name)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::RenameAppResponse {
            app: Some(to_pb(&status)),
        }))
    }

    async fn start_app(
        &self,
        request: Request<pb::StartAppRequest>,
    ) -> Result<Response<pb::StartAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        let outcome = self
            .0
            .start(ctx, request.id, request.force)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::StartAppResponse {
            already_running: outcome == Outcome::AlreadyInState,
        }))
    }

    async fn stop_app(
        &self,
        request: Request<pb::StopAppRequest>,
    ) -> Result<Response<pb::StopAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let outcome = self
            .0
            .stop(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::StopAppResponse {
            already_stopped: outcome == Outcome::AlreadyInState,
        }))
    }

    async fn kill_app(
        &self,
        request: Request<pb::KillAppRequest>,
    ) -> Result<Response<pb::KillAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let outcome = self
            .0
            .kill(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::KillAppResponse {
            already_stopped: outcome == Outcome::AlreadyInState,
        }))
    }

    async fn restart_app(
        &self,
        request: Request<pb::RestartAppRequest>,
    ) -> Result<Response<pb::RestartAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let request = request.into_inner();
        self.0
            .restart(ctx, request.id, request.force)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::RestartAppResponse {}))
    }

    async fn get_app_logs(
        &self,
        request: Request<pb::GetAppLogsRequest>,
    ) -> Result<Response<pb::GetAppLogsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let tail = if req.tail == 0 {
            100
        } else {
            req.tail as usize
        };
        let logs = self
            .0
            .logs(ctx, req.id, tail, req.timestamps, req.service)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::GetAppLogsResponse { logs }))
    }

    async fn remove_app(
        &self,
        request: Request<pb::RemoveAppRequest>,
    ) -> Result<Response<pb::RemoveAppResponse>, Status> {
        let ctx = ctx_of(&request);
        self.0
            .remove(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::RemoveAppResponse {}))
    }

    async fn issue_console_token(
        &self,
        request: Request<pb::IssueConsoleTokenRequest>,
    ) -> Result<Response<pb::IssueConsoleTokenResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let session = match proto::v1::ConsoleSessionType::try_from(req.session) {
            Ok(pb::ConsoleSessionType::Attach) => SessionType::Attach,
            Ok(pb::ConsoleSessionType::Logs) => SessionType::Logs,
            Ok(pb::ConsoleSessionType::Exec) => SessionType::Exec,
            _ => {
                return Err(Status::invalid_argument(
                    "session must be LOGS, ATTACH or EXEC",
                ));
            }
        };
        let (token, expires_at) = self
            .0
            .issue_console_token(ctx, req.app_id, session, req.command, req.service)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::IssueConsoleTokenResponse {
            token,
            expires_at,
        }))
    }

    async fn get_app_stats(
        &self,
        request: Request<pb::GetAppStatsRequest>,
    ) -> Result<Response<pb::GetAppStatsResponse>, Status> {
        let ctx = ctx_of(&request);
        let ids = request.into_inner().ids;
        let apps = self.0.stats_for(ctx, ids).await.map_err(to_status)?;
        Ok(Response::new(pb::GetAppStatsResponse {
            apps: apps.iter().map(app_stats_to_pb).collect(),
        }))
    }

    type StreamAppStatsStream =
        Pin<Box<dyn Stream<Item = Result<pb::AppStatsSample, Status>> + Send>>;

    async fn stream_app_stats(
        &self,
        request: Request<pb::StreamAppStatsRequest>,
    ) -> Result<Response<Self::StreamAppStatsStream>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        // A sampling window already costs ~500ms; anything faster than 1s
        // is not a live stream, it is a busy loop. Nor faster than
        // the node's own sampler: an operator who slowed the
        // cadence down to spare the CPU meant the app page too.
        let sampler = Duration::from_millis(self.0.monitor.settings().interval_ms);
        let min_interval = Duration::from_secs(req.min_interval_secs.max(1) as u64).max(sampler);
        let state = Arc::clone(&self.0);

        struct StreamState {
            state: Arc<ApiState>,
            ctx: UserContext,
            ids: Vec<String>,
            min_interval: Duration,
            queue: std::collections::VecDeque<pb::AppStatsSample>,
            first: bool,
        }

        let seed = StreamState {
            state,
            ctx,
            ids: req.ids,
            min_interval,
            queue: std::collections::VecDeque::new(),
            first: true,
        };

        // Polling, not a shared sampler (unlike StreamSystemMetrics): each
        // subscriber runs its own `stats_for` on a timer. Simpler than a
        // fan-out hub, at the cost of one sampling window per subscriber
        // instead of one per app — acceptable while StreamAppStats has few
        // concurrent callers; a shared per-app sampler is the natural
        // follow-up if that stops being true.
        let stream = futures_util::stream::unfold(seed, |mut s| async move {
            loop {
                if let Some(sample) = s.queue.pop_front() {
                    return Some((Ok(sample), s));
                }
                if !s.first {
                    tokio::time::sleep(s.min_interval).await;
                }
                s.first = false;
                match s.state.stats_for(s.ctx.clone(), s.ids.clone()).await {
                    Ok(apps) => {
                        s.queue.extend(apps.iter().map(app_stats_to_pb));
                        if s.queue.is_empty() {
                            // Nothing to report this tick (e.g. every
                            // requested app was removed) — wait and retry
                            // rather than spinning or ending the stream.
                            continue;
                        }
                    }
                    Err(err) => return Some((Err(to_status(err)), s)),
                }
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_app_ports(
        &self,
        request: Request<pb::ListAppPortsRequest>,
    ) -> Result<Response<pb::ListAppPortsResponse>, Status> {
        let ctx = ctx_of(&request);
        let (_meta, ports) = self
            .0
            .app_ports(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListAppPortsResponse {
            ports: ports
                .into_iter()
                .map(|p| pb::PublishedPort {
                    host: p.host as u32,
                    container: p.container as u32,
                    protocol: port_protocol_to_pb(p.protocol) as i32,
                })
                .collect(),
        }))
    }

    async fn get_app_settings(
        &self,
        request: Request<pb::GetAppSettingsRequest>,
    ) -> Result<Response<pb::GetAppSettingsResponse>, Status> {
        let ctx = ctx_of(&request);
        let (file, values) = self
            .0
            .app_settings(ctx, request.into_inner().id)
            .await
            .map_err(to_status)?;
        let settings_json = file
            .map(|f| serde_json::to_string(&f))
            .transpose()
            .map_err(|e| Status::internal(e.to_string()))?;
        let values_json =
            serde_json::to_string(values.as_map()).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(pb::GetAppSettingsResponse {
            settings_json,
            values_json,
        }))
    }

    async fn set_app_settings(
        &self,
        request: Request<pb::SetAppSettingsRequest>,
    ) -> Result<Response<pb::SetAppSettingsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&req.values_json)
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let restart_required = self
            .0
            .set_app_settings(ctx, req.id, pkg::settings::SettingValues::from_map(map))
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetAppSettingsResponse {
            restart_required,
        }))
    }

    async fn rebuild_app(
        &self,
        request: Request<pb::RebuildAppRequest>,
    ) -> Result<Response<pb::RebuildAppResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let outcome = self
            .0
            .rebuild(ctx, req.id, req.service, req.pull_source)
            .await
            .map_err(to_status)?;
        Ok(Response::new(rebuild_outcome_to_pb(outcome)))
    }

    /// Streamed sibling of `rebuild_app`, mirroring `upgrade_app_stream`;
    /// closing the stream cancels the rebuild — see
    /// `ApiState::rebuild_stream`.
    async fn rebuild_app_stream(
        &self,
        request: Request<pb::RebuildAppRequest>,
    ) -> Result<Response<Self::RebuildAppStreamStream>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let rx = self
            .0
            .rebuild_stream(ctx, req.id, req.service, req.pull_source);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Some(super::RebuildStreamEvent::Line(line)) => Some((
                    Ok(pb::RebuildAppEvent {
                        event: Some(pb::rebuild_app_event::Event::Line(line)),
                    }),
                    rx,
                )),
                Some(super::RebuildStreamEvent::Done(Ok(outcome))) => Some((
                    Ok(pb::RebuildAppEvent {
                        event: Some(pb::rebuild_app_event::Event::Result(rebuild_outcome_to_pb(
                            outcome,
                        ))),
                    }),
                    rx,
                )),
                Some(super::RebuildStreamEvent::Done(Err(err))) => Some((Err(to_status(err)), rx)),
                None => None,
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_app_services(
        &self,
        request: Request<pb::ListAppServicesRequest>,
    ) -> Result<Response<pb::ListAppServicesResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let services = self
            .0
            .list_app_services(ctx, req.id, req.service, req.with_stats)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListAppServicesResponse {
            services: services
                .iter()
                .map(|(info, stats)| service_info_to_pb(info, stats.as_ref()))
                .collect(),
        }))
    }

    async fn control_app_service(
        &self,
        request: Request<pb::ControlAppServiceRequest>,
    ) -> Result<Response<pb::ControlAppServiceResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let action = service_action_from_pb(req.action)?;
        let info = self
            .0
            .control_app_service(ctx, req.id, req.service, action)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ControlAppServiceResponse {
            service: Some(service_info_to_pb(&info, None)),
        }))
    }

    async fn get_app_service_settings(
        &self,
        request: Request<pb::GetAppServiceSettingsRequest>,
    ) -> Result<Response<pb::GetAppServiceSettingsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let settings = self
            .0
            .app_service_settings(ctx, req.id, req.service)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::GetAppServiceSettingsResponse {
            overrides: Some(service_settings_to_pb(&settings.overrides)),
            effective_environment_keys: settings.effective_environment_keys,
            effective_cpus: settings.effective_cpus,
            effective_memory_bytes: settings.effective_memory_bytes,
            effective_restart: settings.effective_restart,
        }))
    }

    async fn set_app_service_settings(
        &self,
        request: Request<pb::SetAppServiceSettingsRequest>,
    ) -> Result<Response<pb::SetAppServiceSettingsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let overrides = service_settings_from_pb(req.overrides.unwrap_or_default());
        let write = self
            .0
            .set_app_service_settings(ctx, req.id, req.service, overrides, req.apply)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetAppServiceSettingsResponse {
            applied: write.applied,
            restart_required: write.restart_required,
        }))
    }
}

fn app_stats_to_pb(s: &crate::daemon::apps::AppStats) -> pb::AppStatsSample {
    pb::AppStatsSample {
        app_id: s.meta.id.clone(),
        cpu_percent: s.cpu_percent,
        memory_bytes: s.memory_bytes,
        disk_read_bytes: s.disk_read_bytes,
        disk_write_bytes: s.disk_write_bytes,
        net_rx_bytes: s.net_rx_bytes,
        net_tx_bytes: s.net_tx_bytes,
        disk_read_rate: s.disk_read_rate,
        disk_write_rate: s.disk_write_rate,
        net_rx_rate: s.net_rx_rate,
        net_tx_rate: s.net_tx_rate,
        disk_bytes: s.disk_bytes,
        quota_disk_bytes: s.quota_disk_bytes,
        uptime_secs: s.uptime_secs,
    }
}

fn port_protocol_to_pb(p: crate::daemon::docker::PortProtocol) -> pb::PortProtocol {
    match p {
        crate::daemon::docker::PortProtocol::Tcp => pb::PortProtocol::Tcp,
        crate::daemon::docker::PortProtocol::Udp => pb::PortProtocol::Udp,
        crate::daemon::docker::PortProtocol::Both => pb::PortProtocol::Both,
    }
}

// ── Registry sources & credentials ──

fn source_to_pb(s: &pkg::sources::Source) -> pb::Source {
    pb::Source {
        name: s.name.clone(),
        url: s.url.clone(),
    }
}

fn source_from_pb(s: pb::Source) -> pkg::sources::Source {
    pkg::sources::Source {
        name: s.name,
        url: s.url,
    }
}

fn credential_kind_to_pb(kind: pkg::auth::Kind) -> pb::CredentialKind {
    match kind {
        pkg::auth::Kind::Repo => pb::CredentialKind::Repo,
        pkg::auth::Kind::Registry => pb::CredentialKind::Registry,
    }
}

fn credential_kind_from_pb(value: i32) -> Result<pkg::auth::Kind, Status> {
    match pb::CredentialKind::try_from(value) {
        Ok(pb::CredentialKind::Repo) => Ok(pkg::auth::Kind::Repo),
        Ok(pb::CredentialKind::Registry) => Ok(pkg::auth::Kind::Registry),
        _ => Err(Status::invalid_argument("kind must be REPO or REGISTRY")),
    }
}

fn credential_to_summary(c: &pkg::auth::Credential) -> pb::CredentialSummary {
    pb::CredentialSummary {
        kind: credential_kind_to_pb(c.kind) as i32,
        pattern: c.pattern.clone(),
        username: c.username.clone(),
        app: c.app.clone(),
        method_label: c.method.label(),
        // Every stored Credential has some Method — Token or SshKey — so a
        // secret is always configured once an entry exists at all.
        has_secret: true,
        managed_by: c.managed_by.clone(),
    }
}

#[tonic::async_trait]
impl SourceService for Grpc {
    async fn list_sources(
        &self,
        _request: Request<pb::ListSourcesRequest>,
    ) -> Result<Response<pb::ListSourcesResponse>, Status> {
        let sources = self.0.list_sources().await.map_err(to_status)?;
        Ok(Response::new(pb::ListSourcesResponse {
            sources: sources.iter().map(source_to_pb).collect(),
        }))
    }

    async fn replace_sources(
        &self,
        request: Request<pb::ReplaceSourcesRequest>,
    ) -> Result<Response<pb::ReplaceSourcesResponse>, Status> {
        let sources = request
            .into_inner()
            .sources
            .into_iter()
            .map(source_from_pb)
            .collect();
        let sources = self.0.replace_sources(sources).await.map_err(to_status)?;
        Ok(Response::new(pb::ReplaceSourcesResponse {
            sources: sources.iter().map(source_to_pb).collect(),
        }))
    }
}

#[tonic::async_trait]
impl CredentialService for Grpc {
    async fn list_credentials(
        &self,
        _request: Request<pb::ListCredentialsRequest>,
    ) -> Result<Response<pb::ListCredentialsResponse>, Status> {
        let credentials = self.0.list_credentials().await.map_err(to_status)?;
        Ok(Response::new(pb::ListCredentialsResponse {
            credentials: credentials.iter().map(credential_to_summary).collect(),
        }))
    }

    async fn upsert_credential(
        &self,
        request: Request<pb::UpsertCredentialRequest>,
    ) -> Result<Response<pb::UpsertCredentialResponse>, Status> {
        let req = request.into_inner();
        let kind = credential_kind_from_pb(req.kind)?;
        let secret = match req.secret {
            Some(pb::upsert_credential_request::Secret::Token(token)) => {
                pkg::auth::CredentialSecret::Token(token)
            }
            Some(pb::upsert_credential_request::Secret::SshPrivateKeyPem(pem)) => {
                pkg::auth::CredentialSecret::SshKeyPem(pem.into_bytes())
            }
            None => {
                return Err(Status::invalid_argument(
                    "token or ssh_private_key_pem is required",
                ));
            }
        };
        let credential = self
            .0
            .upsert_credential(
                kind,
                req.target,
                secret,
                req.username,
                req.app,
                req.managed_by,
            )
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::UpsertCredentialResponse {
            credential: Some(credential_to_summary(&credential)),
        }))
    }

    async fn remove_credential(
        &self,
        request: Request<pb::RemoveCredentialRequest>,
    ) -> Result<Response<pb::RemoveCredentialResponse>, Status> {
        let req = request.into_inner();
        let kind = req.kind.map(credential_kind_from_pb).transpose()?;
        self.0
            .remove_credential(kind, req.target, req.managed_by)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::RemoveCredentialResponse {}))
    }
}

// ── API tokens (see docs/security-tokens.md) ──

/// How the calling request authenticated, stamped by the transport
/// middleware next to the [`UserContext`]. Absent means a middleware bug, and
/// [`tokens::require_primary`] fails closed on `None` — the same posture
/// [`ctx_of`] takes.
fn kind_of<T>(request: &Request<T>) -> Option<tokens::Resolved> {
    request.extensions().get::<tokens::Resolved>().copied()
}

/// Token-management refusals become PERMISSION_DENIED, not INTERNAL: the
/// credential is valid, the operation simply is not open to it.
fn denied_to_status(err: tokens::TokenDenied) -> Status {
    Status::permission_denied(err.reason)
}

#[tonic::async_trait]
impl TokenService for Grpc {
    async fn issue_access_token(
        &self,
        request: Request<pb::IssueAccessTokenRequest>,
    ) -> Result<Response<pb::IssueAccessTokenResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        let req = request.into_inner();
        let ttl = (req.ttl_secs > 0).then(|| Duration::from_secs(u64::from(req.ttl_secs)));
        let (token, expires_at) = self.0.tokens.issue_access(ttl, &req.label);
        Ok(Response::new(pb::IssueAccessTokenResponse {
            token,
            expires_at,
            ttl_secs: tokens::ACCESS_TTL.as_secs() as u32,
        }))
    }

    async fn revoke_access_tokens(
        &self,
        request: Request<pb::RevokeAccessTokensRequest>,
    ) -> Result<Response<pb::RevokeAccessTokensResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        Ok(Response::new(pb::RevokeAccessTokensResponse {
            revoked: self.0.tokens.revoke_all_access() as u32,
        }))
    }

    async fn rotate_primary_token(
        &self,
        request: Request<pb::RotatePrimaryTokenRequest>,
    ) -> Result<Response<pb::RotatePrimaryTokenResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        let grace = request
            .into_inner()
            .grace_secs
            .map_or(tokens::ROTATION_GRACE, |secs| {
                Duration::from_secs(u64::from(secs))
            });
        let path = super::api_token_path();
        let rotation = self
            .0
            .tokens
            .rotate(grace, |token| super::write_token(&path, token))
            .map_err(to_status)?;
        Ok(Response::new(pb::RotatePrimaryTokenResponse {
            token: rotation.token,
            rotated_at: rotation.rotated_at,
            grace_until: rotation.grace_until.unwrap_or_default(),
            revoked_access_tokens: rotation.revoked as u32,
        }))
    }

    async fn commit_primary_token_rotation(
        &self,
        request: Request<pb::CommitPrimaryTokenRotationRequest>,
    ) -> Result<Response<pb::CommitPrimaryTokenRotationResponse>, Status> {
        let ctx = ctx_of(&request);
        let resolved = kind_of(&request);
        tokens::require_primary(resolved, &ctx).map_err(denied_to_status)?;
        // Confirming with the token the rotation replaced would prove nothing
        // about whether the new one was stored.
        tokens::reject_grace(resolved).map_err(denied_to_status)?;
        self.0.tokens.commit_rotation();
        Ok(Response::new(pb::CommitPrimaryTokenRotationResponse {}))
    }

    async fn get_token_status(
        &self,
        request: Request<pb::GetTokenStatusRequest>,
    ) -> Result<Response<pb::GetTokenStatusResponse>, Status> {
        // Open to every kind of caller, so the response never carries token
        // material — the primary appears only as a truncated digest.
        let resolved = kind_of(&request).unwrap_or_else(tokens::Resolved::local_peer);
        let status = self.0.tokens.status(resolved);
        Ok(Response::new(pb::GetTokenStatusResponse {
            kind: match status.kind {
                tokens::TokenKind::Primary => pb::DaemonTokenKind::Primary,
                tokens::TokenKind::Access => pb::DaemonTokenKind::Access,
                tokens::TokenKind::LocalPeer => pb::DaemonTokenKind::Local,
            } as i32,
            expires_at: status.expires_at.unwrap_or_default(),
            access_tokens_live: status.access_tokens_live as u32,
            primary_digest: status.primary_digest,
            rotation_pending: status.rotation_pending,
            grace_until: status.grace_until.unwrap_or_default(),
            ttl_default_secs: status.ttl_default_secs as u32,
        }))
    }

    async fn set_api_certificate(
        &self,
        request: Request<pb::SetApiCertificateRequest>,
    ) -> Result<Response<pb::SetApiCertificateResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        crate::daemon::users::require_root(&ctx).map_err(|err| to_status(err.into()))?;
        let req = request.into_inner();
        if req.certificate_pem.trim().is_empty() || req.private_key_pem.trim().is_empty() {
            return Err(Status::invalid_argument(
                "both the certificate and the private key are required",
            ));
        }
        let materials = tokio::task::spawn_blocking(move || {
            // Re-read from disk: the in-memory copy is the one the daemon
            // started with, and saving it would undo later CLI changes.
            let mut config = crate::daemon::config::Config::load()?;
            let domain = (!req.domain.trim().is_empty()).then_some(req.domain.as_str());
            super::tls::install_custom(
                &mut config,
                &req.certificate_pem,
                &req.private_key_pem,
                domain,
            )
        })
        .await
        .map_err(|err| Status::internal(format!("worker panicked: {err}")))?
        .map_err(|err| {
            let msg = format!("{err:#}");
            if msg.contains("parse")
                || msg.contains("do not match")
                || msg.contains("no certificate")
            {
                Status::invalid_argument(msg)
            } else {
                Status::internal(msg)
            }
        })?;
        // A running TLS listener switches now; a plain one on the next start.
        let restart_required = self.0.api_tls.get().is_none();
        if !restart_required {
            self.0.api_tls.set(materials.config);
        }
        Ok(Response::new(pb::SetApiCertificateResponse {
            fingerprint: materials.fingerprint,
            restart_required,
        }))
    }

    async fn set_api_proxy(
        &self,
        request: Request<pb::SetApiProxyRequest>,
    ) -> Result<Response<pb::SetApiProxyResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        let req = request.into_inner();
        let domain = req.domain.trim().to_ascii_lowercase();
        if crate::daemon::webserver::model::validate_server_name(&domain).is_err()
            || domain.starts_with("*.")
        {
            return Err(Status::invalid_argument("domain must be a plain host name"));
        }
        let certificate = match (
            req.certificate_pem.trim().is_empty(),
            req.private_key_pem.trim().is_empty(),
        ) {
            (true, true) => None,
            (false, false) => {
                // Refuse a broken pair here rather than as an nginx -t failure.
                super::tls::materials_from_pem(&req.certificate_pem, &req.private_key_pem)
                    .map_err(|err| Status::invalid_argument(format!("{err:#}")))?;
                Some((req.certificate_pem, req.private_key_pem))
            }
            _ => {
                return Err(Status::invalid_argument(
                    "a certificate needs both the certificate and the private key",
                ));
            }
        };
        let (view, upstream) = self
            .0
            .set_api_proxy(&ctx, domain, certificate)
            .await
            .map_err(|err| {
                let msg = format!("{err:#}");
                if msg.contains("not installed") {
                    Status::failed_precondition(msg)
                } else {
                    to_status(err)
                }
            })?;
        Ok(Response::new(pb::SetApiProxyResponse {
            site: Some(super::webserver::api_site_to_pb(view)),
            upstream,
        }))
    }

    async fn remove_api_proxy(
        &self,
        request: Request<pb::RemoveApiProxyRequest>,
    ) -> Result<Response<pb::RemoveApiProxyResponse>, Status> {
        let ctx = ctx_of(&request);
        tokens::require_primary(kind_of(&request), &ctx).map_err(denied_to_status)?;
        let removed = self.0.remove_api_proxy(&ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::RemoveApiProxyResponse { removed }))
    }
}

// ── Files — see docs/files.md ──

fn file_kind_to_pb(kind: files::FileKind) -> pb::FileKind {
    match kind {
        files::FileKind::File => pb::FileKind::File,
        files::FileKind::Directory => pb::FileKind::Directory,
        files::FileKind::Symlink => pb::FileKind::Symlink,
        files::FileKind::Other => pb::FileKind::Other,
    }
}

fn file_entry_to_pb(entry: &files::FileEntry) -> pb::FileEntry {
    pb::FileEntry {
        name: entry.name.clone(),
        kind: file_kind_to_pb(entry.kind) as i32,
        size: entry.size,
        modified_at: entry.modified_at,
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        owner: entry.owner.clone(),
        group: entry.group.clone(),
        is_symlink: entry.is_symlink,
        symlink_target: entry.symlink_target.clone(),
        target_kind: entry.target_kind.map(|k| file_kind_to_pb(k) as i32),
    }
}

fn archive_format_from_pb(value: i32) -> Result<files::ArchiveFormat, Status> {
    match pb::ArchiveFormat::try_from(value) {
        Ok(pb::ArchiveFormat::Unspecified) | Ok(pb::ArchiveFormat::TarGz) => {
            Ok(files::ArchiveFormat::TarGz)
        }
        // Reserved in the contract, not implemented yet (see docs/files.md):
        // adding a zip encoder is not worth the dependency weight today.
        Ok(pb::ArchiveFormat::Zip) => Err(Status::unimplemented(
            "zip archives are not supported yet; use tar.gz",
        )),
        Err(_) => Err(Status::invalid_argument("invalid archive format")),
    }
}

#[tonic::async_trait]
impl FileService for Grpc {
    type ReadFileStream = Pin<Box<dyn Stream<Item = Result<pb::FileChunk, Status>> + Send>>;

    async fn list_directory(
        &self,
        request: Request<pb::ListDirectoryRequest>,
    ) -> Result<Response<pb::ListDirectoryResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let listing = self
            .0
            .list_directory(ctx, req.app_id, req.path, req.include_hidden)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListDirectoryResponse {
            path: listing.path,
            entries: listing.entries.iter().map(file_entry_to_pb).collect(),
            truncated: listing.truncated,
            total_entries: listing.total_entries,
        }))
    }

    async fn stat_path(
        &self,
        request: Request<pb::StatPathRequest>,
    ) -> Result<Response<pb::StatPathResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let (entry, parent) = self
            .0
            .stat_path(ctx, req.app_id, req.path)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::StatPathResponse {
            entry: Some(file_entry_to_pb(&entry)),
            parent,
        }))
    }

    async fn create_directory(
        &self,
        request: Request<pb::CreateDirectoryRequest>,
    ) -> Result<Response<pb::CreateDirectoryResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let entry = self
            .0
            .create_directory(ctx, req.app_id, req.path, req.parents)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::CreateDirectoryResponse {
            entry: Some(file_entry_to_pb(&entry)),
        }))
    }

    async fn create_link(
        &self,
        request: Request<pb::CreateLinkRequest>,
    ) -> Result<Response<pb::CreateLinkResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let kind = match pb::LinkKind::try_from(req.kind) {
            Ok(pb::LinkKind::Symbolic) => files::LinkKind::Symbolic,
            Ok(pb::LinkKind::Hard) => files::LinkKind::Hard,
            _ => return Err(Status::invalid_argument("kind must be SYMBOLIC or HARD")),
        };
        let entry = self
            .0
            .create_link(ctx, req.app_id, req.path, req.target, kind)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::CreateLinkResponse {
            entry: Some(file_entry_to_pb(&entry)),
        }))
    }

    async fn move_path(
        &self,
        request: Request<pb::MovePathRequest>,
    ) -> Result<Response<pb::MovePathResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let entry = self
            .0
            .move_path(ctx, req.app_id, req.source, req.destination, req.overwrite)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::MovePathResponse {
            entry: Some(file_entry_to_pb(&entry)),
        }))
    }

    async fn copy_path(
        &self,
        request: Request<pb::CopyPathRequest>,
    ) -> Result<Response<pb::CopyPathResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let (entry, bytes, files) = self
            .0
            .copy_path(ctx, req.app_id, req.source, req.destination, req.overwrite)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::CopyPathResponse {
            entry: Some(file_entry_to_pb(&entry)),
            bytes_copied: bytes,
            files_copied: files,
        }))
    }

    async fn delete_paths(
        &self,
        request: Request<pb::DeletePathsRequest>,
    ) -> Result<Response<pb::DeletePathsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let (deleted, failures) = self
            .0
            .delete_paths(ctx, req.app_id, req.paths, req.recursive)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::DeletePathsResponse {
            deleted,
            failures: failures
                .into_iter()
                .map(|(path, error)| pb::DeleteFailure { path, error })
                .collect(),
        }))
    }

    async fn create_archive(
        &self,
        request: Request<pb::CreateArchiveRequest>,
    ) -> Result<Response<pb::CreateArchiveResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let format = archive_format_from_pb(req.format)?;
        let (entry, bytes, file_count) = self
            .0
            .create_archive(
                ctx,
                req.app_id,
                req.directory,
                req.names,
                req.archive_path,
                format,
            )
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::CreateArchiveResponse {
            entry: Some(file_entry_to_pb(&entry)),
            bytes,
            files: file_count,
        }))
    }

    async fn extract_archive(
        &self,
        request: Request<pb::ExtractArchiveRequest>,
    ) -> Result<Response<pb::ExtractArchiveResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let (entry, bytes, files) = self
            .0
            .extract_archive(ctx, req.app_id, req.archive_path, req.destination_directory)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ExtractArchiveResponse {
            entry: Some(file_entry_to_pb(&entry)),
            bytes,
            files,
        }))
    }

    async fn read_file(
        &self,
        request: Request<pb::ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let (size, rx) = self
            .0
            .open_file_read(ctx, req.app_id, req.path, req.offset)
            .await
            .map_err(to_status)?;
        let stream =
            futures_util::stream::unfold((rx, true, size), |(mut rx, first, size)| async move {
                match rx.recv().await {
                    Some(Ok(data)) => {
                        let total_size = first.then_some(size);
                        Some((Ok(pb::FileChunk { data, total_size }), (rx, false, size)))
                    }
                    Some(Err(err)) => {
                        Some((Err(Status::internal(err.to_string())), (rx, first, size)))
                    }
                    None => None,
                }
            });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn set_path_attributes(
        &self,
        request: Request<pb::SetPathAttributesRequest>,
    ) -> Result<Response<pb::SetPathAttributesResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let entry = self
            .0
            .set_file_attributes(ctx, req.app_id, req.path, req.mode, req.owner, req.group)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetPathAttributesResponse {
            entry: Some(file_entry_to_pb(&entry)),
        }))
    }

    async fn list_system_identities(
        &self,
        request: Request<pb::ListSystemIdentitiesRequest>,
    ) -> Result<Response<pb::ListSystemIdentitiesResponse>, Status> {
        let ctx = ctx_of(&request);
        let (users, groups) = self
            .0
            .list_system_identities(ctx)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListSystemIdentitiesResponse {
            users: users
                .into_iter()
                .map(|u| pb::SystemUser {
                    name: u.name,
                    uid: u.uid,
                    home: u.home,
                })
                .collect(),
            groups: groups
                .into_iter()
                .map(|g| pb::SystemGroup {
                    name: g.name,
                    gid: g.gid,
                })
                .collect(),
        }))
    }

    async fn write_file(
        &self,
        request: Request<tonic::Streaming<pb::WriteFileRequest>>,
    ) -> Result<Response<pb::WriteFileResponse>, Status> {
        let ctx = ctx_of(&request);
        let mut stream = request.into_inner();
        let first = stream
            .message()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::invalid_argument("empty upload stream"))?;
        let header_pb = first
            .header
            .ok_or_else(|| Status::invalid_argument("the first message must carry the header"))?;
        let app_id = header_pb.app_id.clone();
        let header = files::WriteHeader {
            directory: header_pb.directory,
            name: header_pb.name,
            overwrite: header_pb.overwrite,
            mode: header_pb.mode,
        };
        let (tx, join) = self
            .0
            .open_file_write(ctx, app_id, header)
            .await
            .map_err(to_status)?;
        // The first message may also carry a data chunk alongside the header.
        if !first.data.is_empty() && tx.send(first.data).await.is_err() {
            return Err(Status::aborted("upload sink closed early"));
        }
        while let Some(msg) = stream
            .message()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        {
            if !msg.data.is_empty() && tx.send(msg.data).await.is_err() {
                break;
            }
        }
        drop(tx);
        let entry = join
            .await
            .map_err(|_| Status::internal("upload worker panicked"))?
            .map_err(to_status)?;
        Ok(Response::new(pb::WriteFileResponse {
            bytes_written: entry.size,
            entry: Some(file_entry_to_pb(&entry)),
        }))
    }
}

fn managed_user_to_pb(u: users::ManagedUser) -> pb::ManagedUser {
    pb::ManagedUser {
        name: u.name,
        uid: u.uid,
        gid: u.gid,
        home: u.home,
        shell: u.shell,
        locked: u.locked,
        is_system: u.is_system,
        groups: u.groups,
    }
}

fn authorized_key_to_pb(k: users::AuthorizedKey) -> pb::AuthorizedKey {
    pb::AuthorizedKey {
        fingerprint: k.fingerprint,
        key_type: k.key_type,
        comment: k.comment,
    }
}

/// Local Linux account management (see docs/user-management.md):
/// every method is root-gated, mirroring `FileService` above — whole-machine
/// account administration, not scoped per calling user.
#[tonic::async_trait]
impl UserService for Grpc {
    async fn list_users(
        &self,
        request: Request<pb::ListUsersRequest>,
    ) -> Result<Response<pb::ListUsersResponse>, Status> {
        let ctx = ctx_of(&request);
        let accounts = self.0.list_users(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::ListUsersResponse {
            users: accounts.into_iter().map(managed_user_to_pb).collect(),
        }))
    }

    async fn create_user(
        &self,
        request: Request<pb::CreateUserRequest>,
    ) -> Result<Response<pb::CreateUserResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let user = self
            .0
            .create_user(
                ctx,
                req.name,
                req.home,
                req.shell,
                req.create_home,
                req.groups,
            )
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::CreateUserResponse {
            user: Some(managed_user_to_pb(user)),
        }))
    }

    async fn delete_user(
        &self,
        request: Request<pb::DeleteUserRequest>,
    ) -> Result<Response<pb::DeleteUserResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        self.0
            .delete_user(ctx, req.name, req.remove_home)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::DeleteUserResponse {}))
    }

    async fn set_user_locked(
        &self,
        request: Request<pb::SetUserLockedRequest>,
    ) -> Result<Response<pb::SetUserLockedResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let user = self
            .0
            .set_user_locked(ctx, req.name, req.locked)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetUserLockedResponse {
            user: Some(managed_user_to_pb(user)),
        }))
    }

    async fn set_user_shell(
        &self,
        request: Request<pb::SetUserShellRequest>,
    ) -> Result<Response<pb::SetUserShellResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let user = self
            .0
            .set_user_shell(ctx, req.name, req.shell)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetUserShellResponse {
            user: Some(managed_user_to_pb(user)),
        }))
    }

    async fn set_user_groups(
        &self,
        request: Request<pb::SetUserGroupsRequest>,
    ) -> Result<Response<pb::SetUserGroupsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let user = self
            .0
            .set_user_groups(ctx, req.name, req.groups)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::SetUserGroupsResponse {
            user: Some(managed_user_to_pb(user)),
        }))
    }

    async fn list_authorized_keys(
        &self,
        request: Request<pb::ListAuthorizedKeysRequest>,
    ) -> Result<Response<pb::ListAuthorizedKeysResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let keys = self
            .0
            .list_authorized_keys(ctx, req.user)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListAuthorizedKeysResponse {
            keys: keys.into_iter().map(authorized_key_to_pb).collect(),
        }))
    }

    async fn add_authorized_key(
        &self,
        request: Request<pb::AddAuthorizedKeyRequest>,
    ) -> Result<Response<pb::AddAuthorizedKeyResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let key = self
            .0
            .add_authorized_key(ctx, req.user, req.public_key)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::AddAuthorizedKeyResponse {
            key: Some(authorized_key_to_pb(key)),
        }))
    }

    async fn remove_authorized_key(
        &self,
        request: Request<pb::RemoveAuthorizedKeyRequest>,
    ) -> Result<Response<pb::RemoveAuthorizedKeyResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        self.0
            .remove_authorized_key(ctx, req.user, req.fingerprint)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::RemoveAuthorizedKeyResponse {}))
    }
}
/// Docker host inventory (see docs/app-management.md): the
/// whole Engine, not just ASC's own containers. Root-only — the service
/// layer enforces it, the same way FileService/UserService do.
#[tonic::async_trait]
impl DockerService for Grpc {
    async fn list_containers(
        &self,
        request: Request<pb::ListContainersRequest>,
    ) -> Result<Response<pb::ListContainersResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let rows = self
            .0
            .list_containers(ctx, req.all, req.with_size)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListContainersResponse {
            containers: rows.iter().map(container_to_pb).collect(),
        }))
    }

    async fn list_container_stats(
        &self,
        request: Request<pb::ListContainerStatsRequest>,
    ) -> Result<Response<pb::ListContainerStatsResponse>, Status> {
        let ctx = ctx_of(&request);
        let rows = self
            .0
            .list_container_stats(ctx, request.into_inner().ids)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ListContainerStatsResponse {
            stats: rows.iter().map(container_stats_to_pb).collect(),
        }))
    }

    async fn list_images(
        &self,
        request: Request<pb::ListImagesRequest>,
    ) -> Result<Response<pb::ListImagesResponse>, Status> {
        let ctx = ctx_of(&request);
        let rows = self.0.list_images(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::ListImagesResponse {
            images: rows.iter().map(docker_image_to_pb).collect(),
        }))
    }

    async fn list_volumes(
        &self,
        request: Request<pb::ListVolumesRequest>,
    ) -> Result<Response<pb::ListVolumesResponse>, Status> {
        let ctx = ctx_of(&request);
        let rows = self.0.list_volumes(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::ListVolumesResponse {
            volumes: rows.iter().map(docker_volume_to_pb).collect(),
        }))
    }

    async fn list_networks(
        &self,
        request: Request<pb::ListNetworksRequest>,
    ) -> Result<Response<pb::ListNetworksResponse>, Status> {
        let ctx = ctx_of(&request);
        let rows = self.0.list_networks(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::ListNetworksResponse {
            networks: rows.iter().map(docker_network_to_pb).collect(),
        }))
    }

    async fn get_docker_disk_usage(
        &self,
        request: Request<pb::GetDockerDiskUsageRequest>,
    ) -> Result<Response<pb::GetDockerDiskUsageResponse>, Status> {
        let ctx = ctx_of(&request);
        let usage = self.0.docker_disk_usage(ctx).await.map_err(to_status)?;
        Ok(Response::new(pb::GetDockerDiskUsageResponse {
            images: Some(disk_usage_group_to_pb(&usage.images)),
            containers: Some(disk_usage_group_to_pb(&usage.containers)),
            volumes: Some(disk_usage_group_to_pb(&usage.volumes)),
            build_cache: Some(disk_usage_group_to_pb(&usage.build_cache)),
        }))
    }

    async fn prune_docker(
        &self,
        request: Request<pb::PruneDockerRequest>,
    ) -> Result<Response<pb::PruneDockerResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let target = prune_target_from_pb(req.target)?;
        let row = self
            .0
            .prune_docker(ctx, target, req.dry_run, req.dangling_only)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::PruneDockerResponse {
            removed: row.removed,
            reclaimed_bytes: row.reclaimed_bytes,
            skipped: row
                .skipped
                .iter()
                .map(|s| pb::PruneSkip {
                    name: s.name.clone(),
                    reason: s.reason.clone(),
                })
                .collect(),
        }))
    }

    async fn control_container(
        &self,
        request: Request<pb::ControlContainerRequest>,
    ) -> Result<Response<pb::ControlContainerResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let action = container_action_from_pb(req.action)?;
        let target = match req.target {
            Some(pb::control_container_request::Target::Container(id)) => {
                super::ContainerTarget::Container(id)
            }
            Some(pb::control_container_request::Target::ComposeProject(project)) => {
                super::ContainerTarget::ComposeProject(project)
            }
            None => return Err(Status::invalid_argument("target must be set")),
        };
        let affected = self
            .0
            .control_container(ctx, target, action)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::ControlContainerResponse { affected }))
    }

    async fn get_container_logs(
        &self,
        request: Request<pb::GetContainerLogsRequest>,
    ) -> Result<Response<pb::GetContainerLogsResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let tail = if req.tail == 0 {
            100
        } else {
            req.tail as usize
        };
        let logs = self
            .0
            .container_logs(ctx, req.container, tail, req.timestamps)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::GetContainerLogsResponse { logs }))
    }

    async fn issue_container_console_token(
        &self,
        request: Request<pb::IssueContainerConsoleTokenRequest>,
    ) -> Result<Response<pb::IssueContainerConsoleTokenResponse>, Status> {
        let ctx = ctx_of(&request);
        let req = request.into_inner();
        let session = match pb::ConsoleSessionType::try_from(req.session) {
            Ok(pb::ConsoleSessionType::Logs) => SessionType::Logs,
            Ok(pb::ConsoleSessionType::Exec) => SessionType::Exec,
            _ => return Err(Status::invalid_argument("session must be LOGS or EXEC")),
        };
        let (token, expires_at) = self
            .0
            .issue_container_console_token(ctx, req.container, session, req.command)
            .await
            .map_err(to_status)?;
        Ok(Response::new(pb::IssueContainerConsoleTokenResponse {
            token,
            expires_at,
        }))
    }
}

/// `pb::ContainerAction` -> `super::ContainerAction`, refusing the zero value.
fn container_action_from_pb(action: i32) -> Result<super::ContainerAction, Status> {
    use super::ContainerAction as A;
    match pb::ContainerAction::try_from(action) {
        Ok(pb::ContainerAction::Start) => Ok(A::Start),
        Ok(pb::ContainerAction::Stop) => Ok(A::Stop),
        Ok(pb::ContainerAction::Restart) => Ok(A::Restart),
        Ok(pb::ContainerAction::Pause) => Ok(A::Pause),
        Ok(pb::ContainerAction::Unpause) => Ok(A::Unpause),
        Ok(pb::ContainerAction::Remove) => Ok(A::Remove),
        _ => Err(Status::invalid_argument("action must be set")),
    }
}

fn docker_image_to_pb(row: &super::DockerImageRow) -> pb::DockerImage {
    pb::DockerImage {
        id: row.id.clone(),
        tags: row.tags.clone(),
        size_bytes: row.size_bytes,
        created: row.created,
        labels: row.labels.clone(),
        dangling: row.dangling,
        asc_protected: row.asc_protected,
        protected_reason: row.protected_reason.clone(),
    }
}

fn docker_volume_to_pb(row: &super::DockerVolumeRow) -> pb::DockerVolume {
    pb::DockerVolume {
        name: row.name.clone(),
        driver: row.driver.clone(),
        mountpoint: row.mountpoint.clone(),
        created_at: row.created_at,
        labels: row.labels.clone(),
        ref_count: row.ref_count,
        size_bytes: row.size_bytes,
        asc_protected: row.asc_protected,
        protected_reason: row.protected_reason.clone(),
    }
}

fn docker_network_to_pb(row: &super::DockerNetworkRow) -> pb::DockerNetwork {
    pb::DockerNetwork {
        id: row.id.clone(),
        name: row.name.clone(),
        driver: row.driver.clone(),
        scope: row.scope.clone(),
        internal: row.internal,
        created: row.created,
        labels: row.labels.clone(),
    }
}

fn disk_usage_group_to_pb(group: &super::DiskUsageGroupRow) -> pb::DiskUsageGroup {
    pb::DiskUsageGroup {
        active_count: group.active_count,
        total_count: group.total_count,
        size_bytes: group.size_bytes,
        reclaimable_bytes: group.reclaimable_bytes,
    }
}

/// `pb::PruneTarget` -> `super::PruneTarget`, refusing the zero value: there
/// is no sensible default prune target, so a caller must say which one.
fn prune_target_from_pb(target: i32) -> Result<super::PruneTarget, Status> {
    match pb::PruneTarget::try_from(target) {
        Ok(pb::PruneTarget::Images) => Ok(super::PruneTarget::Images),
        Ok(pb::PruneTarget::Volumes) => Ok(super::PruneTarget::Volumes),
        Ok(pb::PruneTarget::BuildCache) => Ok(super::PruneTarget::BuildCache),
        _ => Err(Status::invalid_argument("target must be set")),
    }
}

fn container_to_pb(row: &super::ContainerRow) -> pb::Container {
    let info = &row.info;
    pb::Container {
        id: info.id.clone(),
        names: info.names.clone(),
        image: info.image.clone(),
        image_id: info.image_id.clone(),
        state: info.state.clone(),
        status: info.status.clone(),
        created: info.created,
        ports: info
            .ports
            .iter()
            .map(|port| pb::ContainerPort {
                private_port: port.private as u32,
                public_port: port.public.map(u32::from),
                protocol: port.protocol.clone(),
                ip: port.ip.clone(),
            })
            .collect(),
        labels: info.labels.clone(),
        app_id: row.app_id.clone(),
        app_uuid: row.app_uuid.clone(),
        compose_project: info.compose_project.clone(),
        compose_service: info.compose_service.clone(),
        size_rw: info.size_rw,
        size_root_fs: info.size_root_fs,
        networks: info.networks.clone(),
        mounts: info
            .mounts
            .iter()
            .map(|mount| pb::ContainerMount {
                r#type: mount.kind.clone(),
                name: mount.name.clone(),
                source: mount.source.clone(),
                destination: mount.destination.clone(),
                rw: mount.rw,
            })
            .collect(),
    }
}

fn container_stats_to_pb(row: &super::ContainerStatsRow) -> pb::ContainerStats {
    pb::ContainerStats {
        id: row.id.clone(),
        cpu_percent: row.cpu_percent,
        memory_bytes: row.memory_bytes,
        // A container without a limit reports 0 here; the proto comment says
        // so, and the platform renders it as "no limit" rather than "0 bytes".
        memory_limit_bytes: row.memory_limit_bytes.unwrap_or(0),
        network_rx_bytes: row.net_rx_bytes.unwrap_or(0),
        network_tx_bytes: row.net_tx_bytes.unwrap_or(0),
        block_read_bytes: row.block_read_bytes.unwrap_or(0),
        block_write_bytes: row.block_write_bytes.unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_required_reports_the_matching_transport_and_pattern() {
        let https = pkg::auth::AuthRequired {
            url: "https://github.com/Acme/private-app.git".into(),
        };
        let detail = auth_required_to_pb(&https);
        assert_eq!(detail.url, "https://github.com/Acme/private-app.git");
        assert_eq!(detail.pattern, "github.com/acme/private-app");
        assert_eq!(detail.transport, "https");

        let ssh = pkg::auth::AuthRequired {
            url: "git@github.com:acme/private-app.git".into(),
        };
        assert_eq!(auth_required_to_pb(&ssh).transport, "ssh");
    }

    /// Previously `to_status` had no branch for `pkg::auth::AuthRequired`
    /// and this fell through to a bare `Status::internal` — the exact bug the
    /// non-error `auth_required` field exists to fix.
    #[test]
    fn rejected_credential_is_an_explicit_permission_denied() {
        let err = anyhow::Error::new(pkg::auth::AuthRejected {
            url: "https://github.com/org/private".into(),
            method: "ssh-key /etc/asc/keys/id".into(),
            detail: "git@github.com: Permission denied (publickey).".into(),
        });
        let status = to_status(err);
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert!(status.message().contains("Permission denied (publickey)"));
        assert!(status.message().contains("github.com/org/private"));
    }

    #[test]
    fn git_failures_are_not_internal_errors() {
        let status = to_status(anyhow::anyhow!(
            "git clone failed: ERROR: Repository not found."
        ));
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    }

    #[test]
    fn install_error_to_pb_renders_auth_required_instead_of_a_grpc_error() {
        let err = anyhow::Error::new(pkg::auth::AuthRequired {
            url: "https://github.com/acme/private-app".into(),
        });
        let response = install_error_to_pb(err).expect("must not become a Status");
        let detail = response.auth_required.expect("auth_required must be set");
        assert_eq!(detail.pattern, "github.com/acme/private-app");
        assert!(response.license_required.is_none());
        assert!(response.requirements_not_met.is_none());
    }

    #[test]
    fn install_error_to_pb_still_maps_other_errors_to_a_status() {
        let err = anyhow::anyhow!("boom");
        assert!(install_error_to_pb(err).is_err());
    }
}
