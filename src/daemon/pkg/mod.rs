//! Package manager: `asc.yaml` manifests, registries (apt-style
//! sources), install by cloning the package repository (versions = git tags).

pub mod auth;
pub mod clone;
pub mod compose;
mod compose_update;
pub mod detect;
pub mod dockerfile;
pub mod gitref;
pub mod gpus;
pub mod image;
pub mod inspect;
pub mod install;
pub mod manifest;
pub mod rebuild;
pub mod refresh;
pub mod registry;
pub mod resources;
pub mod settings;
pub mod sources;
mod sparse;
pub mod upgrade;

pub use clone::{clone_app, clone_app_cancellable};
pub use detect::{DetectedMethod, InstallMethod};
pub use gitref::short_commit;
pub use inspect::{PackageInfo, PackageKind, StackAppInfo, inspect_git};
pub use install::{
    AmbiguousPackage, AppDockerFootprint, GitRef, ImageChoiceRequired, InstallOutcome,
    InstallReport, LicenseRequired, StackPackage, VersionChoiceRequired, docker_footprint, install,
    install_from_git, instance_id, is_git_url, repo_name,
};
pub(crate) use install::{VolumeKind, classify_volume, effective_image_ref, runtime_inputs};
pub use rebuild::{NotRebuildable, RebuildOutcome, rebuild};
pub use registry::RegistryClient;
pub use resources::{RequirementsNotMet, Shortage};
pub use sources::SourceList;
pub use upgrade::{UpgradeMode, UpgradeOutcome, UpgradeRef, upgrade, upgrade_scoped, upgrade_to};
