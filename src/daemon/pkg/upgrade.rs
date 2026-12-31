//! Upgrade flow: versions are git tags, upgrading checks out a
//! new tag. The package is resolved again, the requested (or latest) tag is
//! cloned **next to** the current repository, the manifest is validated, and
//! only then the repository is swapped and the runtime re-provisioned — any
//! failure before the swap leaves the installed app untouched, and a
//! provisioning failure rolls back to the previous version.
//!
//! Where the new version is fetched from depends on how the app was
//! installed: a registry app resolves its package through the
//! registries again, while an app installed straight from a repository URL
//! (`asc install <url>`) is re-resolved from that URL — it was never
//! in any registry index, and `meta.source` (`"git:<url>"`) is the only
//! origin it has. Such an app moves tag by tag like any other, unless it
//! tracks a branch (`--branch`, recorded in `meta.branch`) or its repository
//! is untagged — then the upgrade re-clones that moving ref and stops early
//! when it still points at the commit already installed.
//!
//! Whatever the version moves from and to, the outcome also carries the two
//! repository commits — the one that was installed and the one that now is
//! — so a branch-tracking upgrade, where both versions read `dev`,
//! still says exactly what changed.
//!
//! A docker compose app is the one exception to "clone beside and swap":
//! its project runs from inside `repository/`, where relative bind mounts
//! keep its data, so it is updated in place while it keeps running — see
//! [`super::compose_update`].

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use super::dockerfile;
use super::gitref::{head_commit, ls_remote, short_commit};
use super::install::git_clone;
use super::install::{
    RemoveOnDrop, VersionSpec, clone_repository, enforce_install_policy, load_quota,
    locate_manifest, parse_spec, provision,
};
use super::manifest::Manifest;
use super::registry::RegistryClient;
use super::settings::{SettingValues, SettingsFile};
use crate::daemon::apps::layout;
use crate::daemon::apps::meta::{AppMeta, InstallMethod as StoredInstallMethod, Runtime};
use crate::daemon::apps::{AppManager, RuntimeState, UserContext};
use crate::daemon::config::Config;
use crate::daemon::docker;
use crate::daemon::exec;
use crate::daemon::i18n::{Msg, t, tf, tf2};
use crate::daemon::progress::InstallReporter;

#[derive(Debug)]
pub enum UpgradeOutcome {
    Upgraded {
        id: String,
        from: Option<String>,
        to: String,
        /// Full commit sha the repository was checked out at before and after
        /// the upgrade — the version alone does not identify what
        /// was actually installed for an app that follows a branch, and a
        /// re-tagged release moves a tag onto another commit. `None` when the
        /// commit cannot be read (the directory is not a git repository).
        from_commit: Option<String>,
        to_commit: Option<String>,
    },
    UpToDate {
        id: String,
        version: String,
    },
}

/// Which parts of the installation to apply after resolving the Git ref.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpgradeMode {
    #[default]
    Full,
    PullOnly,
    Services(Vec<String>),
}

/// Source updates can move HEAD without applying it to every container.
/// Keep this outside the checkout so it survives a daemon restart or swap.
pub(super) fn pending(app_dir: &Path) -> std::path::PathBuf {
    layout::state_dir(app_dir).join("upgrade-pending")
}

pub(super) fn mark_pending(app_dir: &Path) -> Result<()> {
    layout::ensure_state_dir(app_dir)?;
    let path = pending(app_dir);
    if let Err(err) = fs::File::create_new(&path)
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err).with_context(|| format!("cannot create {}", path.display()));
    }
    Ok(())
}

pub(super) fn clear_pending(app_dir: &Path) {
    if let Err(err) = fs::remove_file(pending(app_dir))
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(app_dir = %app_dir.display(), error = %err, "cannot clear pending upgrade");
    }
}

/// What an upgrade moves the app to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpgradeRef {
    /// Whatever the spec says: `@version` pins a tag for this one upgrade,
    /// otherwise the tracked branch, otherwise the newest tag.
    #[default]
    Spec,
    /// Switch to following `branch`: it is checked out now and recorded in
    /// `meta.branch`, so later upgrades keep pulling it.
    Branch(String),
    /// Pin to `tag`: unlike `@version`, this also drops the tracked branch,
    /// so later upgrades do not jump back onto it.
    Tag(String),
}

impl UpgradeRef {
    /// Reject invalid refs before a branch name reaches clone or fetch.
    fn name(&self) -> Result<Option<&str>> {
        let name = match self {
            Self::Spec => return Ok(None),
            Self::Branch(name) | Self::Tag(name) => name.as_str(),
        };
        if name.is_empty()
            || matches!(self, Self::Branch(_))
                && (name.ends_with('.')
                    || name.contains("..")
                    || name.contains("@{")
                    || name.contains(['~', '^', ':', '?', '*', '[', '\\'])
                    || name.split('/').any(|part| {
                        part.is_empty() || part.starts_with('.') || part.ends_with(".lock")
                    }))
            || name.starts_with('-')
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            bail!("invalid git ref '{name}'");
        }
        Ok(Some(name))
    }
}

/// Upgrade `name` (to the registry's latest tag) or `name@version`; the app
/// is referenced by id or custom name. The app must be stopped — unless it
/// is a docker compose app, which is upgraded while it runs.
pub fn upgrade(
    config: &Config,
    ctx: &UserContext,
    spec: &str,
    report: Option<&dyn InstallReporter>,
) -> Result<UpgradeOutcome> {
    upgrade_to(config, ctx, spec, &UpgradeRef::Spec, report)
}

/// [`upgrade`] with an explicit branch or tag to move to.
///
/// Holds the app's operation lock ([`crate::daemon::apps::oplock`]) for the
/// whole run, so an upgrade never interleaves with another upgrade or a
/// rebuild of the same app.
pub fn upgrade_to(
    config: &Config,
    ctx: &UserContext,
    spec: &str,
    target: &UpgradeRef,
    report: Option<&dyn InstallReporter>,
) -> Result<UpgradeOutcome> {
    upgrade_scoped(config, ctx, spec, target, &UpgradeMode::Full, report)
}

/// Resolve the requested source and apply it under one operation lock.
pub fn upgrade_scoped(
    config: &Config,
    ctx: &UserContext,
    spec: &str,
    target: &UpgradeRef,
    mode: &UpgradeMode,
    report: Option<&dyn InstallReporter>,
) -> Result<UpgradeOutcome> {
    let (reference, requested_version) = parse_spec(spec);
    let explicit_ref = target.name()?;
    if explicit_ref.is_some() && matches!(requested_version, VersionSpec::Exact(_)) {
        bail!("give either a branch/tag or an @version, not both");
    }
    let manager = AppManager::new(config);
    let id = manager.get_authorized(ctx, reference)?.id;
    let app_dir = manager.store().app_dir(&id)?;
    let _lock = crate::daemon::apps::oplock::acquire(&app_dir, &id)?;
    // A previous operation may have changed the tracked ref while we waited.
    let meta = manager.get_authorized(ctx, &id)?;
    if let UpgradeMode::Services(names) = mode {
        if !matches!(meta.runtime, Runtime::Compose { .. }) {
            return Err(exec::invalid(t(Msg::UpgradeServiceComposeOnly)));
        }
        if names.is_empty() {
            return Err(exec::invalid(tf(Msg::UpgradeInvalidService, "")));
        }
        for name in names {
            if name.trim().is_empty() || name.starts_with('-') || name.chars().any(char::is_control)
            {
                return Err(exec::invalid(tf(Msg::UpgradeInvalidService, name)));
            }
        }
    }
    if *mode == UpgradeMode::PullOnly
        && !meta
            .source
            .as_deref()
            .is_some_and(|s| s.starts_with("git:"))
    {
        return Err(exec::invalid(t(Msg::UpgradePullGitOnly)));
    }
    let request = UpgradeRequest {
        ctx,
        requested_version,
        target,
        mode,
        report,
    };
    upgrade_locked(config, &manager, meta, request)
}

#[derive(Clone, Copy)]
pub(super) struct UpgradeRequest<'a> {
    pub(super) ctx: &'a UserContext,
    pub(super) requested_version: VersionSpec<'a>,
    pub(super) target: &'a UpgradeRef,
    pub(super) mode: &'a UpgradeMode,
    pub(super) report: Option<&'a dyn InstallReporter>,
}

/// Upgrade while already holding the app's operation lock.
pub(super) fn upgrade_locked(
    config: &Config,
    manager: &AppManager,
    meta: AppMeta,
    request: UpgradeRequest<'_>,
) -> Result<UpgradeOutcome> {
    if matches!(meta.runtime, Runtime::Compose { .. }) || *request.mode == UpgradeMode::PullOnly {
        return super::compose_update::upgrade(config, manager, meta, request);
    }
    let UpgradeRequest {
        ctx,
        requested_version,
        target,
        report,
        ..
    } = request;
    // The canonical id: the caller's reference may have been the app's
    // custom name.
    let id = meta.id.clone();
    // Live state: every other runtime is upgraded only while stopped.
    if manager.status(ctx, &id)?.state == RuntimeState::Running {
        bail!(tf2(Msg::PkgUpgradeStopFirst, &id, &id));
    }

    // Where the new version comes from: the recorded repository URL for a
    // direct install, the registries for everything else.
    let direct_git = meta
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix("git:"))
        .map(str::to_string);
    let (git_url, entry_path, stack_app) = match &direct_git {
        // The manifest's subdirectory inside the repository — a
        // direct install has no registry entry to carry this, so it is
        // recorded on the app itself at install time and just re-read here.
        Some(url) => (url.clone(), meta.repo_path.clone(), None),
        None => {
            // Stack apps record their origin as `stack/app` in meta.package;
            // plain apps resolve by their own id.
            let package_spec = meta.package.clone().unwrap_or_else(|| id.clone());
            let (package, stack_app) = match package_spec.split_once('/') {
                Some((package, app)) => (package.to_string(), Some(app.to_string())),
                None => (package_spec.clone(), None),
            };
            // When several sources provide the package, prefer the one the app
            // was installed from (meta.source = "name:git-url"); fall back to
            // priority.
            let installed_from = meta
                .source
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .map(|(name, _)| name);
            let resolved =
                RegistryClient::new(config)?.resolve_preferring(&package, installed_from)?;
            (
                resolved.entry.source.git.clone(),
                resolved.entry.source.path.clone(),
                stack_app,
            )
        }
    };
    let entry_path = entry_path.as_deref();
    let stack_app = stack_app.as_deref();

    let Resolved {
        checkout,
        tracks_branch,
    } = resolve_target(
        &meta,
        target,
        requested_version,
        &git_url,
        direct_git.is_some(),
        ctx,
    )?;
    let moving_ref = checkout.is_none() || tracks_branch;
    let store = manager.store();
    let app_dir = store.app_dir(&id)?;
    let needs_apply = pending(&app_dir).try_exists()?;
    if !needs_apply && let Some(current) = already_at_tag(&meta, checkout.as_deref(), moving_ref) {
        record_tracking(manager, &meta, target)?;
        return Ok(UpgradeOutcome::UpToDate {
            id,
            version: current,
        });
    }

    let repo_dir = app_dir.join("repository");
    let new_dir = app_dir.join("repository.new");
    let old_dir = app_dir.join("repository.old");
    // Leftovers of an interrupted upgrade must not fail this one.
    let _ = fs::remove_dir_all(&new_dir);
    let _ = fs::remove_dir_all(&old_dir);

    let mut cleanup = RemoveOnDrop {
        path: new_dir.clone(),
        armed: true,
    };
    let cloned_ref = if let UpgradeRef::Branch(branch) = target {
        // git clone --branch also accepts a tag. An explicit branch must
        // produce a local branch of exactly that name, even on a tag collision.
        git_clone(&git_url, Some(branch), &new_dir, ctx, report)?;
        super::gitref::verify_branch(&new_dir, branch)?;
        Some(branch.clone())
    } else {
        clone_repository(&git_url, checkout.as_deref(), &new_dir, ctx, report)?
    };
    // Both commits are read before the swap, while `repo_dir` still holds the
    // installed version: they are reported to the caller and decide
    // whether a moving ref has moved at all.
    let from_commit = head_commit(&repo_dir);
    let to_commit = head_commit(&new_dir);
    // A moving ref has no version to compare, so compare what was actually
    // fetched: the same commit as the installed repository means there is
    // nothing to upgrade to. The clone is dropped by `cleanup`.
    if moving_ref
        && !needs_apply
        && let (Some(installed), Some(fetched)) = (&from_commit, &to_commit)
        && installed == fetched
        && (!matches!(target, UpgradeRef::Branch(_)) || meta.branch == checkout)
    {
        record_tracking(manager, &meta, target)?;
        return Ok(UpgradeOutcome::UpToDate {
            id,
            version: meta
                .version
                .clone()
                .unwrap_or_else(|| short_commit(fetched)),
        });
    }
    let (new_manifest_dir, _) = locate_manifest(&new_dir, entry_path, stack_app)?;
    let (manifest, settings, new_install_method) =
        validate_source(config, ctx, &meta, &new_manifest_dir)?;
    let quota = load_quota(
        settings.as_ref(),
        &crate::daemon::apps::layout::settings_dir(&app_dir),
    )?;

    // Point of no return: swap the repository, keeping the old one around
    // until the new runtime is provisioned.
    fs::rename(&repo_dir, &old_dir)
        .with_context(|| format!("cannot move aside {}", repo_dir.display()))?;
    if let Err(err) = fs::rename(&new_dir, &repo_dir) {
        let _ = fs::rename(&old_dir, &repo_dir);
        return Err(err)
            .with_context(|| format!("cannot move new version into {}", repo_dir.display()));
    }
    cleanup.disarm();

    // Tear down the old runtime (the container name is reused) and build the
    // new one; on failure restore the previous repository and runtime.
    // Keep the app's image-source choice across the upgrade.
    let image_source = match &meta.runtime {
        Runtime::Docker { image_source, .. } => *image_source,
        _ => None,
    };
    teardown_runtime(config, &meta.runtime)?;
    let runtime = match provision(
        &manifest,
        &id,
        meta.uuid.as_deref(),
        &app_dir,
        &locate_manifest(&repo_dir, entry_path, stack_app)?.0,
        &config.docker,
        quota.as_ref(),
        settings.as_ref(),
        image_source,
        report,
    ) {
        Ok(runtime) => runtime,
        Err(err) => {
            rollback(
                config,
                &meta,
                &app_dir,
                &repo_dir,
                &old_dir,
                entry_path,
                stack_app,
                image_source,
            );
            return Err(err.context(format!(
                "upgrade of '{id}' failed, previous version restored"
            )));
        }
    };
    let _ = fs::remove_dir_all(&old_dir);

    // New settings keys get their defaults; values the user chose survive.
    if let Some(settings) = &settings
        && !settings.settings.is_empty()
    {
        let config_dir = crate::daemon::apps::layout::settings_dir(&app_dir);
        let mut values = SettingValues::load(&config_dir).unwrap_or_default();
        values.merge_defaults(&settings.settings);
        if let Err(err) = values.save(&config_dir) {
            warn!(app = %id, error = %format!("{err:#}"), "cannot refresh setting defaults");
        }
    }

    let from = meta.version.clone();
    // The tag that was checked out, or — for a moving ref, which has no tag —
    // the version the new manifest declares, exactly as a direct install
    // records it.
    let to = cloned_ref
        .clone()
        .unwrap_or_else(|| manifest.version.clone());
    let mut meta = meta;
    // The package title may change between versions; the user's custom_name
    // is left untouched and keeps winning in display_name().
    meta.name = manifest.title.clone().unwrap_or_else(|| id.clone());
    // A Dockerfile app with no tag checked out has no meaningful version at
    // all (see the matching install-time comment in pkg::install) — leave it
    // unset rather than show the synthesized manifest's schema placeholder.
    meta.version = if new_install_method.is_some() && cloned_ref.is_none() {
        None
    } else {
        Some(to.clone())
    };
    meta.install_method = new_install_method;
    // Switching to a branch starts following it; pinning a tag stops
    // following one. A plain upgrade leaves the choice as it was.
    meta.branch = tracked_branch(&meta, target);
    meta.quota = quota;
    meta.runtime = runtime;
    store.save(&meta)?;
    clear_pending(&app_dir);
    info!(
        app = %id,
        from = %from.as_deref().unwrap_or("-"),
        to = %to,
        from_commit = %from_commit.as_deref().unwrap_or("-"),
        to_commit = %to_commit.as_deref().unwrap_or("-"),
        "app upgraded"
    );
    Ok(UpgradeOutcome::Upgraded {
        id,
        from,
        to,
        from_commit,
        to_commit,
    })
}

pub(super) fn validate_source(
    config: &Config,
    ctx: &UserContext,
    meta: &AppMeta,
    manifest_dir: &Path,
) -> Result<(Manifest, Option<SettingsFile>, Option<StoredInstallMethod>)> {
    let id = meta.id.as_str();
    // A Dockerfile install re-detects its Dockerfile in the freshly
    // cloned version rather than trusting the old path blindly — the file
    // may have moved or been renamed between versions, same as a repository
    // that changed between inspect and install.
    let (manifest, settings, new_install_method) = match &meta.install_method {
        Some(StoredInstallMethod::Dockerfile { .. }) => {
            let dockerfile_rel = dockerfile::find(manifest_dir)?;
            let (manifest, settings) = dockerfile::synthesize(manifest_dir, id, &dockerfile_rel)?;
            (
                manifest,
                settings,
                Some(StoredInstallMethod::Dockerfile {
                    dockerfile: dockerfile_rel,
                }),
            )
        }
        None => {
            let manifest = Manifest::load(manifest_dir)?;
            let settings = SettingsFile::load_for(manifest_dir, &manifest)?;
            (manifest, settings, None)
        }
    };
    enforce_install_policy(config, ctx, &manifest, id)?;
    Ok((manifest, settings, new_install_method))
}

/// Where an upgrade goes, before anything is fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Resolved {
    /// The tag or branch to check out; `None` — the default branch HEAD of
    /// an untagged repository.
    pub(super) checkout: Option<String>,
    /// `checkout` is a branch the app follows (or starts following), not a
    /// tag: its commit, not its name, says whether there is anything new.
    pub(super) tracks_branch: bool,
}

/// The version comes from the repository's tags: an explicit branch/tag or
/// `@version` wins, otherwise the tracked branch, otherwise the newest tag.
/// `checkout: None` means there is no tag to move to and the app follows a
/// moving ref instead — the default branch of an untagged repository. Only a
/// direct install (`direct_git`) can end up there; a registry package without
/// tags is a broken package. Shared by every runtime: a compose app fetches
/// the same ref in place that any other app clones beside itself.
pub(super) fn resolve_target(
    meta: &AppMeta,
    target: &UpgradeRef,
    requested_version: VersionSpec<'_>,
    git_url: &str,
    direct_git: bool,
    ctx: &UserContext,
) -> Result<Resolved> {
    let id = &meta.id;
    let checkout: Option<String> = match (target.name()?, requested_version) {
        (Some(name), _) => Some(name.to_string()),
        (None, VersionSpec::Exact(v)) => Some(v.to_string()),
        (None, VersionSpec::Latest | VersionSpec::Pick) => match &meta.branch {
            Some(branch) => Some(branch.clone()),
            None => match ls_remote(git_url, ctx)?.latest_tag() {
                Some(tag) => Some(tag.to_string()),
                None if direct_git => None,
                None => {
                    bail!("repository for '{id}' has no tags; run: asc app upgrade {id}@<version>")
                }
            },
        },
    };
    // A tracked branch and a default-branch checkout carry no version to
    // compare — their commit is compared after the fetch instead. An
    // explicit `@version` always means a tag, even for a branch-tracking
    // app: that is the user pinning it.
    let tracks_branch = match target {
        UpgradeRef::Branch(_) => true,
        UpgradeRef::Tag(_) => false,
        UpgradeRef::Spec => {
            meta.branch.is_some() && !matches!(requested_version, VersionSpec::Exact(_))
        }
    };
    Ok(Resolved {
        checkout,
        tracks_branch,
    })
}

/// The installed version when it already is the tag `checkout` names —
/// `1.2.0` or `v1.2.0`, whichever spelling was actually checked out — and
/// there is therefore nothing to fetch. Never for a moving ref.
pub(super) fn already_at_tag(
    meta: &AppMeta,
    checkout: Option<&str>,
    moving_ref: bool,
) -> Option<String> {
    let (version, current) = (checkout?, meta.version.as_ref()?);
    (!moving_ref && (current == version || *current == format!("v{version}")))
        .then(|| current.clone())
}

/// The branch the app follows after an upgrade to `target`:
/// switching to a branch starts following it, pinning a tag stops following
/// one, and a plain upgrade leaves the choice as it was.
pub(super) fn tracked_branch(meta: &AppMeta, target: &UpgradeRef) -> Option<String> {
    match target {
        UpgradeRef::Branch(branch) => Some(branch.clone()),
        UpgradeRef::Tag(_) => None,
        UpgradeRef::Spec => meta.branch.clone(),
    }
}

/// An upgrade that finds nothing to move still has to honour the choice of
/// ref: switching to a branch that sits on the installed commit, or pinning
/// the tag the app is already on, only changes what the app follows.
pub(super) fn record_tracking(
    manager: &AppManager,
    meta: &AppMeta,
    target: &UpgradeRef,
) -> Result<()> {
    let branch = tracked_branch(meta, target);
    if branch != meta.branch {
        let mut meta = meta.clone();
        meta.branch = branch;
        manager.store().save(&meta)?;
    }
    Ok(())
}

/// Remove the runtime objects the previous version created. Process apps
/// have nothing to tear down; systemd/docker units are recreated by
/// `provision` from the new manifest.
fn teardown_runtime(config: &Config, runtime: &Runtime) -> Result<()> {
    match runtime {
        Runtime::Docker { container, .. } => docker::remove(&config.docker, container)
            .context("cannot remove the old container before upgrade"),
        // A compose app is upgraded in place by `compose_update` and never
        // reaches here — kept exhaustive rather than `unreachable!()`.
        Runtime::Systemd { .. } | Runtime::Process { .. } | Runtime::Compose { .. } => Ok(()),
    }
}

/// Best-effort restore after a failed provisioning: put the old repository
/// back and re-provision the previous runtime from its manifest.
#[allow(clippy::too_many_arguments)]
fn rollback(
    config: &Config,
    meta: &AppMeta,
    app_dir: &Path,
    repo_dir: &Path,
    old_dir: &Path,
    entry_path: Option<&str>,
    stack_app: Option<&str>,
    image_source: Option<crate::daemon::apps::meta::ImageSource>,
) {
    let id = meta.id.as_str();
    let _ = fs::remove_dir_all(repo_dir);
    if let Err(err) = fs::rename(old_dir, repo_dir) {
        warn!(app = id, error = %err, "rollback: cannot restore the previous repository");
        return;
    }
    // The old repository is back, at its old install_method — resynthesize
    // the same way `dockerfile::resolve_installed` always does rather than
    // `Manifest::load`, which would fail outright for a Dockerfile install.
    let restore = locate_manifest(repo_dir, entry_path, stack_app).and_then(|(dir, _)| {
        let (manifest, settings) = dockerfile::resolve_installed(meta, &dir)?;
        let quota = load_quota(
            settings.as_ref(),
            &crate::daemon::apps::layout::settings_dir(app_dir),
        )?;
        provision(
            &manifest,
            id,
            // Rollback recreates the runtime the app had before the upgrade;
            // reuse the same image source. A prebuilt image is
            // already on the host, and a built one is rebuilt from the
            // restored repository.
            None,
            app_dir,
            &dir,
            &config.docker,
            quota.as_ref(),
            settings.as_ref(),
            image_source,
            None,
        )
    });
    if let Err(err) = restore {
        warn!(app = id, error = %format!("{err:#}"), "rollback: cannot re-provision the previous version");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_branches_reject_refspecs_and_invalid_components() {
        for name in [
            "",
            "-dry-run",
            "foo..bar",
            "main:other",
            "x//y",
            ".hidden",
            "a/.x",
            "foo.lock",
            "foo/",
            "a@{b",
            "foo*",
            "a?",
            "a b",
            "a^b",
        ] {
            assert!(UpgradeRef::Branch(name.into()).name().is_err(), "{name}");
        }
        let branch = UpgradeRef::Branch("feature/web-2.0".into());
        assert_eq!(branch.name().unwrap(), Some("feature/web-2.0"));
    }
}
