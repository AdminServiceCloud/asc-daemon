//! Translations for user-facing CLI output (EN default + RU).
//!
//! Every message shown to the user goes through [`t`] / [`tf`] with a [`Msg`]
//! key, so adding a language means extending one match. Debug and log
//! messages are English-only and bypass this module entirely.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

/// CLI output language. Stored in config.toml as the `language` setting.
///
/// `ValueEnum` is what lets `asc config lang <TAB>` and `--help` enumerate the
/// languages instead of only [`FromStr`] rejecting the wrong ones after the
/// fact; the two parse the same spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    En,
    Ru,
}

impl FromStr for Lang {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "en" => Ok(Lang::En),
            "ru" => Ok(Lang::Ru),
            other => Err(format!("unknown language '{other}', expected 'en' or 'ru'")),
        }
    }
}

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Lang::En => "en",
            Lang::Ru => "ru",
        })
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

/// Set the process-wide output language (normally once at startup, from config).
pub fn set_lang(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Current output language.
pub fn lang() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Ru,
        _ => Lang::En,
    }
}

/// Keys of all translatable CLI messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    BannerHelpHint,
    MoreInfo,
    ServiceInstalled,
    ServiceUninstalled,
    ServiceStarted,
    ServiceStopped,
    ServiceRestarted,
    StatusService,
    StateActive,
    StateInactive,
    StateNotInstalled,
    ConfigLangCurrent,
    ConfigLangSet,
    ConfigDebugCurrent,
    ConfigDebugSet,
    ConfigDebugDaemonHint,
    AppNotFound,
    AppStarted,
    AppAlreadyRunning,
    AppStopped,
    AppKilled,
    AppNotRunning,
    AppRestarted,
    AppCloned,
    AppRemoved,
    AppRemoveNeedsYes,
    AppListEmpty,
    StacksEmpty,
    PortsNone,
    DockerNoContainers,
    DockerRootRequired,
    DockerUnsupportedByDaemon,
    PortsListeningEmpty,
    PortsListeningUnsupportedByDaemon,
    DockerInventoryUnsupportedByDaemon,
    DockerNoImages,
    DockerNoVolumes,
    DockerNoNetworks,
    DockerPruneProtectedByApp,
    DockerPruneNothingToDo,
    DockerBuildCacheInUse,
    AppNameAmbiguous,
    AttachHint,
    AttachDockerOnly,
    AttachStartFirst,
    PkgInstalled,
    PkgNotFound,
    PkgAmbiguous,
    PkgNotInSource,
    PkgPickSource,
    PkgNotAStack,
    PkgSetupIncomplete,
    PkgStackNoApp,
    PkgStackInstalled,
    PkgStackAppSkipped,
    PkgStartHint,
    PkgPromptName,
    PkgPromptStackName,
    PkgNameInvalid,
    PkgNameTaken,
    PkgPolicyDockerOnly,
    PkgUpgraded,
    PkgUpgradedCommit,
    PkgUpToDate,
    PkgUpgradeStopFirst,
    UpgradeServiceWithPullOnly,
    UpgradeServiceComposeOnly,
    UpgradePullGitOnly,
    UpgradeInvalidService,
    UpgradeBranchWithVersion,
    UpgradePulled,
    UpgradeServices,
    UpgradeScopedUnsupported,
    AppOperationInProgress,
    AppNotRebuildable,
    RebuildServiceWithPull,
    AppRebuilt,
    AppRebuiltStopped,
    AppServicesComposeOnly,
    AppServiceNotFound,
    AppServiceBadEnvName,
    AppServiceBadCpus,
    AppServiceBadMemory,
    AppServiceBadRestart,
    AppServiceStarted,
    AppServiceStopped,
    AppServiceRestarted,
    AppServiceKilled,
    AppServicesEmpty,
    ConsoleAttachService,
    ConsoleExecNeedsService,
    ConsoleServiceNotRunning,
    PkgAuthRequired,
    PkgAuthRejected,
    PkgLicenseRequired,
    PkgLicenseNotice,
    PkgLicensePrompt,
    PkgLicenseAutoAccepted,
    AppLowResources,
    AppStartRiskPrompt,
    AppStartDeclined,
    AppSetupForcePrompt,
    PkgResourcesInsufficient,
    PkgInstallRiskPrompt,
    PkgInstallDeclined,
    PkgSshHostKey,
    AuthPromptConfigure,
    AuthPromptToken,
    AuthPromptMethod,
    AuthPromptKey,
    AuthNoKeys,
    AuthSaved,
    AuthRetrying,
    AuthEmpty,
    AuthRemoved,
    AuthNeedMethod,
    AuthRegistryNeedsToken,
    AuthRegistryNeedsUsername,
    AuthInvalidChoice,
    PkgPickVersion,
    PkgPickVersionHint,
    PkgNoRefs,
    PkgTagsHeader,
    PkgBranchesHeader,
    PkgPickImage,
    PkgImageOptionPrebuilt,
    PkgImageOptionBuild,
    PkgImageChoiceHint,
    PkgPickMethod,
    PkgMethodAuto,
    PkgMethodManifest,
    PkgMethodStack,
    SelectHint,
    SourceAdded,
    SourceRemoved,
    SourcesEmpty,
    SourceSystemNeedsRoot,
    UpdateSourceDone,
    UpdateDone,
    SearchNoResults,
    ErrGitNotFound,
    OwnerLabel,
    StatusApps,
    StatusCpu,
    StatusMemory,
    StatusDisk,
    StatusGpu,
    HwMachine,
    HwMachineBareMetal,
    HwMachineVirtual,
    HwMachineContainer,
    HwMachineUnknown,
    HwCpu,
    HwCpuTopology,
    HwBoard,
    HwMemory,
    HwMemoryHidden,
    HwDisks,
    HwGpus,
    HwNone,
    HwHidden,
    HwAttachable,
    HwNotAttachable,
    HwHintDriver,
    HwHintToolkit,
    HwHintRender,
    HwHintVendor,
    HwSensors,
    HwNoSensors,
    HwFans,
    SettingsGpuNone,
    SettingsGpuToggle,
    NoLogs,
    ErrRootRequired,
    ErrNoSystemd,
    ErrUnsupportedOs,
    ErrDockerNotFound,
    ErrDockerUnreachable,
    ErrImagePull,
    ErrImageBuild,
    ErrCurlNotFound,
    UpdSettingsHeader,
    UpdSettingLanguage,
    UpdSettingAuto,
    UpdSettingChannel,
    UpdSettingSchedule,
    UpdSettingDir,
    UpdConfirmDefaults,
    UpdAborted,
    PlatformRegistered,
    PlatformRegisterFailed,
    PlatformRetryHint,
    PlatformNotConnected,
    PlatformStatus,
    PlatformInsecureUrl,
    PlatformSshGranted,
    PlatformSshFailed,
    PlatformDirectEnabled,
    TokenPrimaryLabel,
    TokenAccessLive,
    TokenRotationPending,
    TokenRotationNone,
    TokenIssued,
    TokenIssuedExpiry,
    TokenRevoked,
    TokenRotated,
    TokenRotatedGrace,
    TokenRotatedWarning,
    TokenNeedsDaemon,
    ApiTlsSet,
    ApiListenSet,
    ApiListenInsecure,
    ApiRestartHint,
    UpdPromptLanguage,
    UpdPromptAuto,
    UpdPromptChannel,
    UpdPromptSchedule,
    UpdPromptDir,
    WordEnabled,
    WordDisabled,
    UpdDownloading,
    UpdInstalled,
    UpdUpToDate,
    UpdUpdated,
    UpdRolledBack,
    UpdNoPrevious,
    UpdAutoEnabled,
    UpdAutoDisabled,
    UpdChannelSet,
    UpdStatusInstalled,
    UpdStatusAvailable,
    UpdNoBuildForPlatform,
    UpdNotInstalled,
    SettingsNone,
    SettingsHeader,
    SettingsPromptSelect,
    SettingsPromptCategory,
    SettingsCategoryEmpty,
    SettingsPromptValue,
    SettingsValueOrReset,
    SettingsSaved,
    SettingsReset,
    SettingsRestartHint,
    ErrSettingNumber,
    ErrSettingRange,
    ErrSettingBool,
    ErrSettingEnum,
    HintEnumCustom,
    ErrSettingLength,
    ErrSettingPort,
    ErrSettingPortCount,
    ErrSettingVolume,
    ErrQuotaSize,
    ErrQuotaCpu,
    BackupCreated,
    BackupRestored,
    BackupRestoreStopFirst,
    BackupListEmpty,
    BackupPruned,
    BackupStorageAdded,
    BackupStorageRemoved,
    BackupStorageMissingField,
    BackupPolicyStorageToggle,
    BackupPolicyKeepPrompt,
    BackupPolicySchedulePrompt,
    ErrBackupSchedule,
    ScheduleListEmpty,
    ScheduleAdded,
    ScheduleExists,
    ScheduleRemoved,
    ScheduleNotFound,
    ScheduleEnabled,
    ScheduleDisabled,
    ScheduleRunOk,
    ScheduleRunFailed,
    ScheduleRunsEmpty,
    ScheduleMissingOption,
    ScheduleBadHeader,
    ScheduleManagedWarning,
    Processing,
    DaemonUnreachable,
    DaemonDirectFallback,
    DbRootOnly,
    DbDisabled,
    DbNever,
    DbAgo,
    DbStatusPath,
    DbStatusRoot,
    DbStatusSchema,
    DbStatusContents,
    DbStatusSize,
    DbStatusRebuilt,
    DbStatusVerified,
    DbStatusWatcher,
    DbStatusMirrorLimit,
    DbVerified,
    DbRebuilt,
    DbRebuildSkipped,
    WebRootRequired,
    WebNotInstalled,
    WebInstalled,
    WebUninstalled,
    WebTestOk,
    WebTestFailed,
    WebReloaded,
    WebSiteListEmpty,
    WebSiteSaved,
    WebSiteRemoved,
    WebSiteNotFound,
    WebSiteTargetRequired,
    WebInstalling,
    FirewallDaemonRequired,
    FirewallNftMissing,
    FirewallInstalling,
    FirewallInstalled,
    FirewallOffNote,
    FirewallApplied,
    FirewallConfirmHint,
    FirewallConfirmPrompt,
    FirewallConfirmed,
    FirewallRolledBack,
    FirewallNoAnswer,
    FirewallDisabled,
    FirewallRuleSaved,
    FirewallRuleRemoved,
    FirewallRuleNotFound,
    FirewallNoRules,
    FirewallStoredNote,
    FirewallUnapplied,
    FirewallPending,
    FirewallSetAdded,
    FirewallSetRemoved,
    FirewallSetNotFound,
    FirewallSetEmpty,
    FirewallSettingsSaved,
    FirewallRiskRequired,
    FirewallRulesetUnchanged,
    FirewallBadSpec,
    FirewallRuleNeedsTarget,
    FirewallBadTtl,
    Fail2banDaemonRequired,
    Fail2banNotInstalled,
    Fail2banInstalling,
    Fail2banInstalled,
    Fail2banUninstalled,
    Fail2banSettingsSaved,
    Fail2banJailSaved,
    Fail2banBanned,
    Fail2banUnbanned,
    Fail2banNotBanned,
    Fail2banNoBans,
    Fail2banNothingToChange,
    WgDaemonRequired,
    WgNotInstalled,
    WgInstalling,
    WgInstalled,
    WgUninstalled,
    WgSaved,
    WgRemoved,
    WgUp,
    WgDown,
    WgImported,
    WgImportNeedsName,
    WgPeerAdded,
    WgPeerSaved,
    WgPeerRemoved,
    WgNothingToChange,
    WgNoInterfaces,
    WgUnmanagedHeader,
    WgKeyShownOnce,
    WgNoClientConfig,
    WgConfigSaved,
}

/// Translate a message key using the current language.
pub fn t(msg: Msg) -> &'static str {
    let (en, ru) = match msg {
        Msg::BannerHelpHint => (
            "Run 'asc --help' to see the list of commands.",
            "Запустите 'asc --help', чтобы увидеть список команд.",
        ),
        Msg::MoreInfo => ("More info", "Больше информации"),
        Msg::ServiceInstalled => (
            "Service installed and enabled (systemd unit 'asc'). Start it with: asc service start",
            "Сервис установлен и добавлен в автозапуск (systemd-юнит 'asc'). Запуск: asc service start",
        ),
        Msg::ServiceUninstalled => (
            "Service stopped, disabled and removed",
            "Сервис остановлен, убран из автозапуска и удалён",
        ),
        Msg::ServiceStarted => ("Service started", "Сервис запущен"),
        Msg::ServiceStopped => ("Service stopped", "Сервис остановлен"),
        Msg::ServiceRestarted => ("Service restarted", "Сервис перезапущен"),
        Msg::StatusService => ("Service: {}", "Сервис: {}"),
        Msg::StateActive => ("running", "работает"),
        Msg::StateInactive => ("stopped", "остановлен"),
        Msg::StateNotInstalled => (
            "not installed (run: asc service install)",
            "не установлен (выполните: asc service install)",
        ),
        Msg::ConfigLangCurrent => ("Current language: {}", "Текущий язык: {}"),
        Msg::ConfigLangSet => ("Language set to {}", "Язык переключён на {}"),
        Msg::ConfigDebugCurrent => ("Debug logging: {}", "Отладочные логи: {}"),
        Msg::ConfigDebugSet => ("Debug logging set to {}", "Отладочные логи переключены: {}"),
        // This setting is per-config-file, and the daemon has its own: work
        // done through the daemon (installs, image builds, backups) logs at
        // the level /etc/asc/config.toml had when the service started.
        Msg::ConfigDebugDaemonHint => (
            "This applies to the CLI. For the daemon's own logs: sudo asc config debug {}, \
             sudo asc service restart — then watch journalctl -u asc -f",
            "Это относится к CLI. Для логов самого демона: sudo asc config debug {}, \
             sudo asc service restart — и смотрите journalctl -u asc -f",
        ),
        Msg::AppNotFound => ("app '{}' not found", "приложение '{}' не найдено"),
        Msg::AppStarted => ("App '{}' started", "Приложение '{}' запущено"),
        Msg::AppAlreadyRunning => (
            "App '{}' is already running",
            "Приложение '{}' уже запущено",
        ),
        Msg::AppStopped => ("App '{}' stopped", "Приложение '{}' остановлено"),
        Msg::AppKilled => (
            "App '{}' killed",
            "Приложение '{}' принудительно остановлено",
        ),
        Msg::AppNotRunning => (
            "App '{}' is not running",
            "Приложение '{}' и так остановлено",
        ),
        Msg::AppRestarted => ("App '{}' restarted", "Приложение '{}' перезапущено"),
        Msg::AttachHint => (
            "Attached to '{}' — press Ctrl+C to detach (the app keeps running)",
            "Подключено к '{}' — Ctrl+C для отключения (приложение продолжит работать)",
        ),
        Msg::AttachDockerOnly => (
            "attach is available for Docker apps only ('{}' is a {} app)",
            "attach доступен только для Docker-приложений ('{}' — приложение типа {})",
        ),
        Msg::AttachStartFirst => (
            "app '{}' is not running — start it first: asc app start {}",
            "приложение '{}' не запущено — сначала запустите: asc app start {}",
        ),
        Msg::AppCloned => (
            "App '{}' cloned as '{}'",
            "Приложение '{}' склонировано в '{}'",
        ),
        Msg::AppRemoved => ("App '{}' removed", "Приложение '{}' удалено"),
        Msg::AppRemoveNeedsYes => (
            "removing app '{}' will delete all its data; re-run with --yes to confirm",
            "удаление приложения '{}' сотрёт все его данные; для подтверждения повторите команду с --yes",
        ),
        Msg::AppListEmpty => ("No apps installed", "Приложения не установлены"),
        Msg::StacksEmpty => (
            "No stacks installed (apps installed on their own don't count — see 'asc ls')",
            "Стеки не установлены (отдельно установленные приложения не в счёт — см. 'asc ls')",
        ),
        Msg::PortsNone => ("no published ports", "нет опубликованных портов"),
        Msg::DockerNoContainers => ("no containers", "контейнеров нет"),
        Msg::DockerRootRequired => (
            "root is required: listing every container on the host is a node-admin operation",
            "требуются права root: список всех контейнеров хоста — операция администратора ноды",
        ),
        Msg::DockerUnsupportedByDaemon => (
            "the daemon on this host is too old to list containers — update it (asc-updater)",
            "демон на этом хосте слишком старый, чтобы показать контейнеры — обновите его (asc-updater)",
        ),
        Msg::PortsListeningEmpty => ("no listening ports", "занятых портов нет"),
        Msg::PortsListeningUnsupportedByDaemon => (
            "the daemon on this host is too old to list listening ports — update it (asc-updater)",
            "демон на этом хосте слишком старый, чтобы показать занятые порты — обновите его (asc-updater)",
        ),
        Msg::DockerInventoryUnsupportedByDaemon => (
            "the daemon on this host is too old for Docker inventory/cleanup — update it (asc-updater)",
            "демон на этом хосте слишком старый для инвентаря и очистки Docker — обновите его (asc-updater)",
        ),
        Msg::DockerNoImages => ("no images", "образов нет"),
        Msg::DockerNoVolumes => ("no volumes", "томов нет"),
        Msg::DockerNoNetworks => ("no networks", "сетей нет"),
        Msg::DockerPruneProtectedByApp => (
            "in use by the installed app '{}'",
            "используется установленным приложением '{}'",
        ),
        Msg::DockerPruneNothingToDo => ("nothing to remove", "нечего удалять"),
        Msg::DockerBuildCacheInUse => {
            ("in use by an active build", "используется активной сборкой")
        }
        Msg::AppNameAmbiguous => (
            "several apps are named '{}' — use the app id instead",
            "названию '{}' соответствует несколько приложений — используйте id",
        ),
        Msg::PkgInstalled => ("Installed '{}' version {}", "Установлено '{}' версии {}"),
        Msg::PkgNotFound => (
            "package '{}' not found in any registry (refresh indexes: asc update)",
            "пакет '{}' не найден ни в одном реестре (обновить индексы: asc update)",
        ),
        Msg::PkgAmbiguous => (
            "package '{}' is available from several sources: {} — re-run with --source <name>",
            "пакет '{}' доступен из нескольких источников: {} — повторите с --source <имя>",
        ),
        Msg::PkgNotInSource => (
            "package '{}' not found in source '{}'",
            "пакет '{}' не найден в источнике '{}'",
        ),
        Msg::PkgPickSource => (
            "Package '{}' is available from several sources — pick one:",
            "Пакет '{}' доступен из нескольких источников — выберите один:",
        ),
        Msg::PkgSetupIncomplete => (
            "app '{}' needs its first-time setup before it can start — answer: {} (asc app settings), or start it without the answers: --force",
            "приложению '{}' нужна первичная настройка перед запуском — ответьте на: {} (asc app settings) или запустите без ответов: --force",
        ),
        Msg::PkgNotAStack => (
            "package '{}' is not a stack — install it as a whole: asc install {}",
            "пакет '{}' — не стек, устанавливается целиком: asc install {}",
        ),
        Msg::PkgStackNoApp => (
            "stack '{}' has no app '{}'",
            "в стеке '{}' нет приложения '{}'",
        ),
        Msg::PkgStackInstalled => (
            "Stack '{}' installed ({} apps)",
            "Стек '{}' установлен (приложений: {})",
        ),
        Msg::PkgStackAppSkipped => (
            "App '{}' is already installed — skipped",
            "Приложение '{}' уже установлено — пропущено",
        ),
        Msg::PkgStartHint => ("Start it: asc app start {}", "Запуск: asc app start {}"),
        Msg::PkgPromptName => (
            "App name [{}] — Enter keeps the default: ",
            "Название приложения [{}] — Enter оставит по умолчанию: ",
        ),
        Msg::PkgPromptStackName => (
            "Stack name prefix (apps become '<prefix>-<app>') [{}] — Enter keeps the defaults: ",
            "Префикс названий стека (приложения получат '<префикс>-<приложение>') [{}] — Enter оставит по умолчанию: ",
        ),
        Msg::PkgNameInvalid => (
            "invalid app name '{}': 1-64 printable characters, no leading/trailing spaces",
            "недопустимое название '{}': 1-64 печатных символа, без пробелов по краям",
        ),
        Msg::PkgNameTaken => (
            "name '{}' is already used by another app",
            "название '{}' уже занято другим приложением",
        ),
        Msg::PkgUpgraded => (
            "App '{}' upgraded: {} → {}",
            "Приложение '{}' обновлено: {} → {}",
        ),
        Msg::PkgUpgradedCommit => ("  commit: {} → {}", "  коммит: {} → {}"),
        Msg::PkgUpToDate => (
            "App '{}' is already up to date ({})",
            "Приложение '{}' уже актуально ({})",
        ),
        Msg::UpgradeServiceWithPullOnly => (
            "--service and --pull-only cannot be combined",
            "--service и --pull-only нельзя использовать вместе",
        ),
        Msg::UpgradeServiceComposeOnly => (
            "--service requires a Docker Compose app",
            "--service доступен только для приложений Docker Compose",
        ),
        Msg::UpgradePullGitOnly => (
            "--pull-only requires an app with a Git source",
            "для --pull-only нужен Git-репозиторий с исходниками приложения",
        ),
        Msg::UpgradeInvalidService => (
            "invalid or unknown Compose service '{}'",
            "недопустимое или неизвестное имя сервиса Compose '{}'",
        ),
        Msg::UpgradeBranchWithVersion => (
            "--branch cannot be combined with @version",
            "--branch и @version нельзя использовать вместе",
        ),
        Msg::UpgradePulled => (
            "Source for '{}' updated: {} → {}. Containers were left untouched.",
            "Исходники приложения '{}' обновлены: {} → {}. Контейнеры остались без изменений.",
        ),
        Msg::UpgradeServices => (
            "Updated services of '{}': {}",
            "Обновлены сервисы приложения '{}': {}",
        ),
        Msg::UpgradeScopedUnsupported => (
            "the daemon does not support these upgrade options — update the daemon",
            "демон не поддерживает эти параметры обновления — обновите демон",
        ),
        Msg::PkgUpgradeStopFirst => (
            "app '{}' is running — stop it before upgrading: asc app stop {}",
            "приложение '{}' запущено — перед обновлением остановите его: asc app stop {}",
        ),
        Msg::AppOperationInProgress => (
            "another upgrade or rebuild of app '{}' is in progress — try again once it has finished",
            "над приложением '{}' уже идёт обновление или пересборка — повторите, когда она закончится",
        ),
        Msg::AppNotRebuildable => (
            "app '{}' cannot be rebuilt: a {} app has no image — only docker and docker compose apps are rebuilt",
            "приложение '{}' нельзя пересобрать: у приложения типа {} нет образа — пересобираются только docker- и docker compose-приложения",
        ),
        Msg::RebuildServiceWithPull => (
            "a single service is rebuilt from the source the app already has — rebuild it with --no-pull, or rebuild the whole app",
            "один сервис пересобирается из уже имеющихся исходников приложения — пересоберите его с --no-pull или пересоберите приложение целиком",
        ),
        Msg::AppRebuilt => ("App '{}' rebuilt: {}", "Приложение '{}' пересобрано: {}"),
        Msg::AppRebuiltStopped => (
            "  the app is stopped: its containers were recreated, not started",
            "  приложение остановлено: контейнеры пересозданы, но не запущены",
        ),
        Msg::AppServicesComposeOnly => (
            "app '{}' is a {} app — only docker compose apps have services",
            "приложение '{}' — типа {}; сервисы есть только у docker compose-приложений",
        ),
        Msg::AppServiceNotFound => (
            "service '{}' not found in app '{}'",
            "сервис '{}' не найден в приложении '{}'",
        ),
        Msg::AppServiceBadEnvName => (
            "invalid environment variable name '{}': use letters, digits and _, not starting with a digit",
            "недопустимое имя переменной окружения '{}': буквы, цифры и _, не с цифры",
        ),
        Msg::AppServiceBadCpus => (
            "invalid CPU limit {}: it must be above 0 and at most the host's {} cores",
            "недопустимый лимит CPU {}: больше 0 и не больше {} ядер хоста",
        ),
        Msg::AppServiceBadMemory => (
            "invalid memory limit of {} bytes: the minimum is 6 MiB",
            "недопустимый лимит памяти {} байт: минимум 6 МиБ",
        ),
        Msg::AppServiceBadRestart => (
            "invalid restart policy '{}': use no, always, on-failure[:N] or unless-stopped",
            "недопустимая политика перезапуска '{}': no, always, on-failure[:N] или unless-stopped",
        ),
        Msg::AppServiceStarted => (
            "Service '{}' of '{}' started",
            "Сервис '{}' приложения '{}' запущен",
        ),
        Msg::AppServiceStopped => (
            "Service '{}' of '{}' stopped (the next start of the app brings it back)",
            "Сервис '{}' приложения '{}' остановлен (следующий старт приложения поднимет его снова)",
        ),
        Msg::AppServiceRestarted => (
            "Service '{}' of '{}' restarted",
            "Сервис '{}' приложения '{}' перезапущен",
        ),
        Msg::AppServiceKilled => (
            "Service '{}' of '{}' killed",
            "Сервис '{}' приложения '{}' принудительно остановлен",
        ),
        Msg::AppServicesEmpty => ("App '{}' has no services", "У приложения '{}' нет сервисов"),
        Msg::ConsoleAttachService => (
            "attach is not available for a single service — open its shell (exec) or its logs instead",
            "attach недоступен для отдельного сервиса — откройте его shell (exec) или логи",
        ),
        Msg::ConsoleExecNeedsService => (
            "a docker compose app has no single container — choose a service to open a shell in",
            "у docker compose-приложения нет одного контейнера — выберите сервис, в котором открыть shell",
        ),
        Msg::ConsoleServiceNotRunning => (
            "service '{}' of '{}' is not running",
            "сервис '{}' приложения '{}' не запущен",
        ),
        Msg::PkgAuthRejected => (
            "access to repository {} was denied with the configured credential ({}) — check that the key/token is valid and has access (for SSH: the key is added as a deploy key and github.com is in root's known_hosts); git said: {}",
            "доступ к репозиторию {} отклонён: настроенные учётные данные ({}) не подошли — проверьте, что ключ/токен действителен и имеет доступ (для SSH: ключ добавлен в Deploy keys, github.com есть в known_hosts root); ответ git: {}",
        ),
        Msg::PkgAuthRequired => (
            "repository {} looks private and no authorization is configured — set it up: asc auth add <host> --token <token> (https) or asc auth add <host> --ssh-key (git@/ssh)",
            "репозиторий {} похож на приватный, авторизация не настроена — настройте: asc auth add <хост> --token <токен> (https) или asc auth add <хост> --ssh-key (git@/ssh)",
        ),
        Msg::PkgLicenseRequired => (
            "installing '{}' from source '{}' ({}) requires accepting the repository license",
            "установка '{}' из источника '{}' ({}) требует принятия лицензии репозитория",
        ),
        Msg::PkgLicenseNotice => (
            "Installing '{}' from registry source '{}' — repository {}. The repository license:",
            "Установка '{}' из источника реестра '{}' — репозиторий {}. Лицензия репозитория:",
        ),
        Msg::PkgLicensePrompt => ("Accept the license? [y/N] ", "Принимаете лицензию? [y/N] "),
        Msg::PkgLicenseAutoAccepted => (
            "License accepted automatically (non-interactive input); the full text is in the repository's LICENSE file",
            "Лицензия принята автоматически (неинтерактивный ввод); полный текст — в файле LICENSE репозитория",
        ),
        Msg::AppLowResources => (
            "warning: the host may not have enough resources for '{}': {}",
            "внимание: хосту может не хватить ресурсов для '{}': {}",
        ),
        Msg::AppStartRiskPrompt => (
            "Start anyway at your own risk? [y/N] ",
            "Всё равно запустить на свой страх и риск? [y/N] ",
        ),
        Msg::AppStartDeclined => ("start of '{}' cancelled", "запуск '{}' отменён"),
        Msg::AppSetupForcePrompt => (
            "Start it anyway, without the answers? [y/N] ",
            "Всё равно запустить, без ответов? [y/N] ",
        ),
        Msg::PkgResourcesInsufficient => (
            "installing '{}' needs more than the host has right now: {}",
            "для установки '{}' сейчас не хватает: {}",
        ),
        Msg::PkgInstallRiskPrompt => (
            "Install anyway at your own risk? [y/N] ",
            "Всё равно установить на свой страх и риск? [y/N] ",
        ),
        Msg::PkgInstallDeclined => ("install of '{}' cancelled", "установка '{}' отменена"),
        Msg::PkgSshHostKey => (
            "the ssh host key of {} is not known to the user running asc — add it once: ssh-keyscan {} >> ~/.ssh/known_hosts",
            "ssh-ключ хоста {} неизвестен пользователю, от имени которого работает asc — добавьте его один раз: ssh-keyscan {} >> ~/.ssh/known_hosts",
        ),
        Msg::AuthPromptConfigure => (
            "Repository {} looks private. Configure authorization for '{}' now? [y/N] ",
            "Репозиторий {} похож на приватный. Настроить авторизацию для '{}' сейчас? [y/N] ",
        ),
        Msg::AuthPromptToken => (
            "Access token for '{}' (stored in {}): ",
            "Токен доступа для '{}' (будет сохранён в {}): ",
        ),
        Msg::AuthPromptMethod => (
            "Authorize '{}' with an access [t]oken or an SSH [k]ey? [T/k] ",
            "Авторизоваться в '{}' токеном доступа ([t]) или SSH-ключом ([k])? [T/k] ",
        ),
        Msg::AuthPromptKey => ("Select an SSH key for '{}':", "Выберите SSH-ключ для '{}':"),
        Msg::AuthNoKeys => (
            "no private SSH keys found in ~/.ssh — add a key or use an https URL with a token",
            "в ~/.ssh не найдено приватных SSH-ключей — добавьте ключ или используйте https-URL с токеном",
        ),
        Msg::AuthSaved => (
            "Authorization for '{}' saved: {}",
            "Авторизация для '{}' сохранена: {}",
        ),
        Msg::AuthRetrying => (
            "Retrying with the saved authorization…",
            "Повторяю с сохранённой авторизацией…",
        ),
        Msg::AuthEmpty => (
            "no git credentials configured",
            "учётные данные git не настроены",
        ),
        Msg::AuthRemoved => (
            "Credentials for '{}' removed",
            "Учётные данные для '{}' удалены",
        ),
        Msg::AuthNeedMethod => (
            "specify --token <token> or --ssh-key [path]",
            "укажите --token <токен> или --ssh-key [путь]",
        ),
        Msg::AuthRegistryNeedsToken => (
            "an image registry accepts only --token, not an SSH key",
            "реестр образов принимает только --token, SSH-ключ не подходит",
        ),
        Msg::AuthRegistryNeedsUsername => (
            "specify --username: an image registry needs a user name with the token",
            "укажите --username: реестру образов нужно имя пользователя вместе с токеном",
        ),
        Msg::AuthInvalidChoice => ("invalid choice", "неверный выбор"),
        Msg::PkgPickVersion => (
            "Select a version to install for '{}':",
            "Выберите версию для установки '{}':",
        ),
        Msg::PkgPickVersionHint => (
            "no version selected for '{}'; available versions: {}",
            "версия для '{}' не выбрана; доступные версии: {}",
        ),
        Msg::PkgNoRefs => (
            "repository {} has no tags or branches to choose from",
            "в репозитории {} нет тегов или веток для выбора",
        ),
        Msg::PkgTagsHeader => ("tags", "теги"),
        Msg::PkgBranchesHeader => ("branches", "ветки"),
        Msg::PkgPickImage => (
            "'{}' can be installed from a prebuilt image or built locally — choose one:",
            "'{}' можно установить из готового образа или собрать локально — выберите:",
        ),
        Msg::PkgImageOptionPrebuilt => ("pull the prebuilt image {}", "скачать готовый образ {}"),
        Msg::PkgImageOptionBuild => ("build locally from {}", "собрать локально из {}"),
        Msg::PkgImageChoiceHint => (
            "'{}' offers both a prebuilt image ({}) and a local build ({}); pass --image or --build",
            "'{}' предлагает и готовый образ ({}), и локальную сборку ({}); передайте --image или --build",
        ),
        Msg::PkgPickMethod => (
            "'{}' can be installed in several ways — choose one:",
            "'{}' можно установить несколькими способами — выберите:",
        ),
        Msg::PkgMethodAuto => (
            "No asc.yaml in the repository — installing as {}",
            "В репозитории нет asc.yaml — устанавливаю как {}",
        ),
        Msg::PkgMethodManifest => ("its own asc.yaml", "собственный asc.yaml"),
        Msg::PkgMethodStack => ("its own stack", "собственный стек"),
        Msg::SelectHint => (
            "↑/↓ move · Enter select · Esc cancel",
            "↑/↓ выбор · Enter подтвердить · Esc отмена",
        ),
        Msg::PkgPolicyDockerOnly => (
            "package '{}' is not a Docker app: this server allows regular users to install Docker apps only (root setting: [policy] user_install)",
            "пакет '{}' — не Docker-приложение: на этом сервере обычным пользователям разрешена установка только Docker-приложений (настройка root: [policy] user_install)",
        ),
        Msg::SourceAdded => ("Source '{}' added", "Источник '{}' добавлен"),
        Msg::SourceRemoved => ("Source '{}' removed", "Источник '{}' удалён"),
        Msg::SourcesEmpty => ("No sources configured", "Источники не настроены"),
        Msg::SourceSystemNeedsRoot => (
            "source '{}' is a system source (managed by root; run with sudo)",
            "источник '{}' — системный (управляется root; выполните через sudo)",
        ),
        Msg::UpdateSourceDone => (
            "  {}: {} packages indexed",
            "  {}: заиндексировано пакетов — {}",
        ),
        Msg::UpdateDone => (
            "Registry indexes updated: {} sources, {} packages",
            "Индексы реестров обновлены: источников — {}, пакетов — {}",
        ),
        Msg::SearchNoResults => (
            "nothing found for '{}'",
            "по запросу '{}' ничего не найдено",
        ),
        Msg::ErrGitNotFound => (
            "git not found: install git to use the package manager",
            "git не найден: установите git для работы пакетного менеджера",
        ),
        Msg::OwnerLabel => ("Owner: {}", "Владелец: {}"),
        Msg::StatusApps => (
            "Apps: {} running / {} total",
            "Приложения: запущено {} из {}",
        ),
        Msg::StatusCpu => (
            "CPU: {} ({} cores), load average {}",
            "CPU: {} ({} ядер), load average {}",
        ),
        Msg::StatusMemory => ("Memory: {}", "Память: {}"),
        Msg::StatusDisk => ("Disk {}: {}", "Диск {}: {}"),
        Msg::StatusGpu => ("GPU {}: {}, {}", "GPU {}: {}, {}"),
        Msg::HwMachine => ("Machine", "Машина"),
        Msg::HwMachineBareMetal => ("bare metal", "физический сервер"),
        Msg::HwMachineVirtual => ("virtual machine", "виртуальная машина"),
        Msg::HwMachineContainer => ("container", "контейнер"),
        Msg::HwMachineUnknown => ("unknown", "не определено"),
        Msg::HwCpu => ("CPU", "Процессор"),
        Msg::HwCpuTopology => (
            "{} socket(s), {} cores / {} threads",
            "сокетов: {}, ядер: {} / потоков: {}",
        ),
        Msg::HwBoard => ("Board", "Плата"),
        Msg::HwMemory => ("Memory", "Память"),
        Msg::HwMemoryHidden => (
            "module details are not exposed (typical for a virtual machine)",
            "сведения о модулях недоступны (обычно для виртуальной машины)",
        ),
        Msg::HwDisks => ("Disks", "Диски"),
        Msg::HwGpus => ("GPUs", "Видеокарты"),
        Msg::HwNone => ("none", "нет"),
        Msg::HwHidden => ("not exposed", "не раскрыто"),
        Msg::HwAttachable => (
            "can be attached to a container",
            "можно подключить к контейнеру",
        ),
        Msg::HwNotAttachable => (
            "cannot be attached to a container: {}",
            "нельзя подключить к контейнеру: {}",
        ),
        Msg::HwHintDriver => ("the vendor driver is not loaded", "драйвер не загружен"),
        Msg::HwHintToolkit => (
            "the NVIDIA Container Toolkit is not installed",
            "не установлен NVIDIA Container Toolkit",
        ),
        Msg::HwHintRender => ("no DRM render node", "нет DRM render-узла"),
        Msg::HwHintVendor => ("unsupported GPU vendor", "вендор не поддерживается"),
        Msg::HwSensors => ("Temperatures", "Температуры"),
        Msg::HwNoSensors => (
            "no sensors (typical for a virtual machine)",
            "датчиков нет (обычно для виртуальной машины)",
        ),
        Msg::HwFans => ("Fans", "Вентиляторы"),
        Msg::SettingsGpuNone => (
            "No GPU found on this host.",
            "На этом хосте не найдено видеокарт.",
        ),
        Msg::SettingsGpuToggle => (
            "Numbers to toggle (comma-separated, Enter to finish): ",
            "Номера для переключения (через запятую, Enter — закончить): ",
        ),
        Msg::NoLogs => ("no logs yet", "логов пока нет"),
        Msg::ErrRootRequired => (
            "this command requires root privileges (run with sudo)",
            "команда требует прав root (запустите через sudo)",
        ),
        Msg::ErrNoSystemd => (
            "systemd not found: only systemd-based distributions are supported for now",
            "systemd не найден: пока поддерживаются только дистрибутивы на systemd",
        ),
        Msg::ErrUnsupportedOs => (
            "service management is only supported on Linux for now",
            "управление сервисом пока поддерживается только на Linux",
        ),
        Msg::ErrCurlNotFound => (
            "curl not found: install curl to download updates and registry indexes",
            "curl не найден: установите curl для загрузки обновлений и индексов реестров",
        ),
        Msg::ErrDockerNotFound => (
            "Docker is not installed — container apps need it; install: curl -fsSL https://get.docker.com | sh",
            "Docker не установлен — он нужен контейнерным приложениям; установка: curl -fsSL https://get.docker.com | sh",
        ),
        Msg::ErrImagePull => (
            "cannot pull image '{}' from its registry (check the image name and registry access)",
            "не удаётся скачать образ '{}' из реестра (проверьте имя образа и доступ к реестру)",
        ),
        Msg::ErrImageBuild => (
            "cannot build image '{}' from the package Dockerfile",
            "не удаётся собрать образ '{}' из Dockerfile пакета",
        ),
        Msg::ErrDockerUnreachable => (
            "cannot reach Docker at {} (is Docker running? set the socket path in [docker] socket)",
            "не удаётся подключиться к Docker по {} (Docker запущен? путь к сокету — [docker] socket)",
        ),
        Msg::UpdSettingsHeader => (
            "ASC installation settings (defaults):",
            "Настройки установки ASC (по умолчанию):",
        ),
        Msg::UpdSettingLanguage => ("  Language:           {}", "  Язык:                 {}"),
        Msg::UpdSettingAuto => ("  Auto-updates:       {}", "  Автообновления:       {}"),
        Msg::UpdSettingChannel => ("  Update channel:     {}", "  Канал обновлений:     {}"),
        Msg::UpdSettingSchedule => (
            "  Check schedule:     daily {}",
            "  Расписание проверки:  ежедневно {}",
        ),
        Msg::UpdSettingDir => ("  Install directory:  {}", "  Каталог установки:    {}"),
        Msg::UpdConfirmDefaults => (
            "Install with these settings? [Y/n/c(hange)]",
            "Установить с этими настройками? [Y/n/c — изменить]",
        ),
        Msg::UpdAborted => ("installation aborted", "установка прервана"),
        Msg::PlatformRegistered => (
            "Node registered with {} (id {})",
            "Нода зарегистрирована в {} (id {})",
        ),
        Msg::PlatformRegisterFailed => (
            "could not register with the platform: {}",
            "не удалось зарегистрироваться в платформе: {}",
        ),
        Msg::PlatformRetryHint => (
            "The daemon is installed and works locally. Retry with: asc connect <token>",
            "Демон установлен и работает локально. Повторить: asc connect <токен>",
        ),
        Msg::PlatformNotConnected => (
            "This node is not connected to a platform. Connect it with: asc connect <token>",
            "Нода не подключена к платформе. Подключить: asc connect <токен>",
        ),
        Msg::PlatformStatus => ("Platform: {} (node {})", "Платформа: {} (нода {})"),
        Msg::PlatformDirectEnabled => (
            "API exposed to the network over TLS; the platform will reach it directly",
            "API открыт в сеть по TLS; платформа будет обращаться к нему напрямую",
        ),
        Msg::PlatformSshGranted => (
            "SSH access granted: the platform key was added to root's authorized_keys",
            "SSH-доступ выдан: ключ платформы добавлен в authorized_keys пользователя root",
        ),
        Msg::PlatformSshFailed => (
            "warning: could not add the platform SSH key ({}); add it by hand or set up the connection on the platform",
            "внимание: не удалось добавить SSH-ключ платформы ({}); добавьте его вручную или настройте подключение на платформе",
        ),
        Msg::PlatformInsecureUrl => (
            "warning: the platform URL uses plain HTTP; the registration token is sent unencrypted",
            "внимание: URL платформы использует обычный HTTP, токен регистрации уйдёт незашифрованным",
        ),
        Msg::TokenPrimaryLabel => ("Primary token (sha256:{})", "Основной токен (sha256:{})"),
        Msg::TokenAccessLive => (
            "Access tokens alive: {} (default TTL {}s)",
            "Живых временных токенов: {} (TTL по умолчанию {} с)",
        ),
        Msg::TokenRotationPending => (
            "Rotation pending: the previous token still works until {}",
            "Ротация не подтверждена: предыдущий токен работает до {}",
        ),
        Msg::TokenRotationNone => ("Rotation: none pending", "Ротация: не выполняется"),
        Msg::TokenIssued => (
            "Access token (shown once, keep it safe):",
            "Временный токен (показан один раз, сохраните его):",
        ),
        Msg::TokenIssuedExpiry => ("Expires at {} (Unix)", "Истекает в {} (Unix)"),
        Msg::TokenRevoked => (
            "Revoked {} access token(s)",
            "Отозвано временных токенов: {}",
        ),
        Msg::TokenRotated => (
            "New primary token (store it before the daemon restarts):",
            "Новый основной токен (сохраните его до перезапуска демона):",
        ),
        Msg::TokenRotatedGrace => (
            "The previous token keeps working until {} (Unix)",
            "Предыдущий токен работает до {} (Unix)",
        ),
        Msg::TokenRotatedWarning => (
            "warning: the platform holds the old token. Re-connect this node from the panel, or it will go offline once the window closes",
            "внимание: у платформы остался старый токен. Переподключите ноду из панели, иначе она уйдёт в offline после закрытия окна",
        ),
        Msg::TokenNeedsDaemon => (
            "the daemon must be running to manage API tokens",
            "для управления токенами API демон должен быть запущен",
        ),
        Msg::ApiTlsSet => ("API TLS mode set to {}", "Режим TLS API: {}"),
        Msg::ApiListenSet => ("The API will listen on {}", "API будет слушать на {}"),
        Msg::ApiListenInsecure => (
            "warning: the API leaves loopback without TLS; the bearer token would travel unencrypted. Set it with: asc api tls self_signed",
            "внимание: API выходит за loopback без TLS, bearer-токен пойдёт незашифрованным. Включите: asc api tls self_signed",
        ),
        Msg::ApiRestartHint => (
            "Restart the daemon to apply: asc service restart",
            "Перезапустите демон, чтобы применить: asc service restart",
        ),
        Msg::UpdPromptLanguage => ("Language (en/ru)", "Язык (en/ru)"),
        Msg::UpdPromptAuto => ("Auto-updates (on/off)", "Автообновления (on/off)"),
        Msg::UpdPromptChannel => (
            "Update channel (stable/beta)",
            "Канал обновлений (stable/beta)",
        ),
        Msg::UpdPromptSchedule => (
            "Daily check time (HH:MM)",
            "Время ежедневной проверки (HH:MM)",
        ),
        Msg::UpdPromptDir => ("Install directory", "Каталог установки"),
        Msg::WordEnabled => ("enabled", "включены"),
        Msg::WordDisabled => ("disabled", "выключены"),
        Msg::UpdDownloading => ("Downloading {}...", "Скачивание {}..."),
        Msg::UpdInstalled => (
            "Daemon {} installed. Check it: asc status",
            "Демон {} установлен. Проверка: asc status",
        ),
        Msg::UpdUpToDate => (
            "Already up to date ({})",
            "Уже установлена последняя версия ({})",
        ),
        Msg::UpdUpdated => ("Updated to {}", "Обновлено до {}"),
        Msg::UpdRolledBack => (
            "Rolled back to the previous version",
            "Выполнен откат на предыдущую версию",
        ),
        Msg::UpdNoPrevious => (
            "no previous version to roll back to",
            "нет предыдущей версии для отката",
        ),
        Msg::UpdAutoEnabled => ("Auto-updates enabled", "Автообновления включены"),
        Msg::UpdAutoDisabled => (
            "Auto-updates disabled (update manually: asc-updater update)",
            "Автообновления выключены (обновление вручную: asc-updater update)",
        ),
        Msg::UpdChannelSet => ("Update channel set to {}", "Канал обновлений: {}"),
        Msg::UpdStatusInstalled => ("Installed: {}", "Установлено: {}"),
        Msg::UpdStatusAvailable => ("Available ({}): {}", "Доступно ({}): {}"),
        Msg::UpdNoBuildForPlatform => (
            "release {} has no build for this platform ({})",
            "в релизе {} нет сборки под эту платформу ({})",
        ),
        Msg::UpdNotInstalled => (
            "daemon is not installed yet (run: asc-updater install)",
            "демон ещё не установлен (выполните: asc-updater install)",
        ),
        Msg::SettingsNone => (
            "app '{}' has no configurable settings (no asc.settings.yaml in the package)",
            "у приложения '{}' нет настраиваемых параметров (в пакете нет asc.settings.yaml)",
        ),
        Msg::SettingsHeader => ("Settings of '{}':", "Настройки приложения '{}':"),
        Msg::SettingsPromptSelect => (
            "Setting number to change (Enter — done): ",
            "Номер настройки для изменения (Enter — готово): ",
        ),
        Msg::SettingsPromptCategory => (
            "Category number (Enter — done): ",
            "Номер категории (Enter — готово): ",
        ),
        Msg::SettingsCategoryEmpty => (
            "the package defines no settings in this category",
            "пакет не определяет настроек в этой категории",
        ),
        Msg::SettingsPromptValue => ("New value for '{}'{}: ", "Новое значение '{}'{}: "),
        Msg::SettingsValueOrReset => (
            "New value for {} (Enter — keep, '-' — reset to the package default): ",
            "Новое значение {} (Enter — оставить, '-' — сброс к значению пакета): ",
        ),
        Msg::SettingsSaved => ("Setting '{}' = {} saved", "Настройка '{}' = {} сохранена"),
        Msg::SettingsReset => (
            "Setting '{}' reset to the package default",
            "Настройка '{}' сброшена к значению пакета",
        ),
        Msg::SettingsRestartHint => (
            "Restart the app to apply the changes: asc app restart {}",
            "Перезапустите приложение, чтобы применить изменения: asc app restart {}",
        ),
        Msg::ErrSettingNumber => ("value must be a number", "значение должно быть числом"),
        Msg::ErrSettingRange => (
            "value must be in range {}",
            "значение должно быть в диапазоне {}",
        ),
        Msg::ErrSettingBool => (
            "value must be a boolean: true/false (yes/no, on/off)",
            "значение должно быть логическим: true/false (yes/no, on/off)",
        ),
        Msg::ErrSettingEnum => (
            "value must be one of: {}",
            "значение должно быть одним из: {}",
        ),
        Msg::HintEnumCustom => ("or a custom value", "или своё значение"),
        Msg::ErrSettingLength => (
            "value length must be in range {}",
            "длина значения должна быть в диапазоне {}",
        ),
        Msg::ErrSettingPort => (
            "enter port numbers 1–65535, separated by spaces or commas",
            "введите номера портов 1–65535 через пробел или запятую",
        ),
        Msg::ErrSettingPortCount => (
            "this app publishes {} port(s) — enter exactly that many",
            "приложение публикует портов: {} — введите ровно столько же",
        ),
        Msg::ErrSettingVolume => (
            "invalid volume '{}': expected /container/path[:host_folder|:/host/path] or name:/container/path[:ro]",
            "неверный том '{}': ожидается /путь/в/контейнере[:папка|:/путь/хоста] или имя:/путь/в/контейнере[:ro]",
        ),
        Msg::ErrQuotaSize => (
            "invalid size '{}' in quota (expected e.g. 512M, 2G, 1T)",
            "неверный размер '{}' в квоте (ожидается, например, 512M, 2G, 1T)",
        ),
        Msg::ErrQuotaCpu => (
            "quota max_cpu must be a positive number of cores",
            "квота max_cpu должна быть положительным числом ядер",
        ),
        Msg::BackupCreated => (
            "Backup '{}' created on storage '{}' ({})",
            "Бекап '{}' создан в хранилище '{}' ({})",
        ),
        Msg::BackupRestored => (
            "App '{}' restored from backup '{}'",
            "Приложение '{}' восстановлено из бекапа '{}'",
        ),
        Msg::BackupRestoreStopFirst => (
            "app '{}' is running — stop it before restoring: asc app stop {}",
            "приложение '{}' запущено — перед восстановлением остановите его: asc app stop {}",
        ),
        Msg::BackupListEmpty => ("no backups yet", "бекапов пока нет"),
        Msg::BackupPruned => (
            "Removed {} old backup(s) from storage '{}'",
            "Удалено старых бекапов: {} (хранилище '{}')",
        ),
        Msg::BackupStorageAdded => ("Storage '{}' added", "Хранилище '{}' добавлено"),
        Msg::BackupStorageRemoved => ("Storage '{}' removed", "Хранилище '{}' удалено"),
        Msg::BackupStorageMissingField => (
            "{} is required for --type {}",
            "{} обязателен для --type {}",
        ),
        Msg::BackupPolicyStorageToggle => (
            "Toggle storage numbers (space/comma separated), Enter to keep: ",
            "Переключить номера хранилищ (через пробел или запятую), Enter — оставить: ",
        ),
        Msg::BackupPolicyKeepPrompt => (
            "Copies to keep per storage (Enter — keep, '-' — unlimited): ",
            "Сколько копий хранить на каждое хранилище (Enter — оставить, '-' — не ограничивать): ",
        ),
        Msg::BackupPolicySchedulePrompt => (
            "Schedule (hourly, daily@HH:MM or cron 'min hour day month weekday'; Enter — keep, '-' — clear): ",
            "Расписание (hourly, daily@HH:MM или cron 'мин час день месяц день_недели'; Enter — оставить, '-' — очистить): ",
        ),
        Msg::ErrBackupSchedule => (
            "invalid schedule '{}': use hourly, daily@HH:MM or a cron expression 'min hour day month weekday'",
            "неверное расписание '{}': используйте hourly, daily@HH:MM или cron-выражение 'мин час день месяц день_недели'",
        ),
        Msg::ScheduleListEmpty => (
            "no scheduled jobs yet — add one: asc schedule add <trigger> <action>",
            "запланированных задач пока нет — добавьте: asc schedule add <расписание> <действие>",
        ),
        Msg::ScheduleAdded => (
            "Scheduled job '{}' added, next run: {}",
            "Задача '{}' добавлена, следующий запуск: {}",
        ),
        Msg::ScheduleExists => (
            "scheduled job '{}' already exists",
            "задача '{}' уже существует",
        ),
        Msg::ScheduleRemoved => ("Scheduled job '{}' removed", "Задача '{}' удалена"),
        Msg::ScheduleNotFound => (
            "scheduled job '{}' not found (asc schedule list)",
            "задача '{}' не найдена (asc schedule list)",
        ),
        Msg::ScheduleEnabled => ("Scheduled job '{}' enabled", "Задача '{}' включена"),
        Msg::ScheduleDisabled => ("Scheduled job '{}' disabled", "Задача '{}' выключена"),
        Msg::ScheduleRunOk => ("Job '{}' succeeded", "Задача '{}' выполнена успешно"),
        Msg::ScheduleRunFailed => ("job '{}' failed: {}", "задача '{}' завершилась ошибкой: {}"),
        Msg::ScheduleRunsEmpty => ("no runs yet", "запусков пока не было"),
        Msg::WebRootRequired => (
            "the web server is managed by root: run the command with sudo",
            "веб-сервером управляет root: запустите команду через sudo",
        ),
        Msg::WebNotInstalled => (
            "the web server is not installed — install it: asc web install --mode system|docker",
            "веб-сервер не установлен — установите его: asc web install --mode system|docker",
        ),
        Msg::WebInstalled => ("Web server ready: {}", "Веб-сервер готов: {}"),
        Msg::WebUninstalled => ("Web server removed", "Веб-сервер удалён"),
        Msg::WebTestOk => (
            "nginx accepts the configuration",
            "nginx принимает конфигурацию",
        ),
        Msg::WebTestFailed => (
            "nginx rejects the configuration:",
            "nginx отклоняет конфигурацию:",
        ),
        Msg::WebReloaded => (
            "Configuration applied and nginx reloaded",
            "Конфигурация применена, nginx перезагружен",
        ),
        Msg::WebSiteListEmpty => (
            "no sites yet — add one: asc web site add <domain> --app <id> --port <port>",
            "сайтов пока нет — добавьте: asc web site add <домен> --app <id> --port <порт>",
        ),
        Msg::WebSiteSaved => ("Site '{}' saved: {}", "Сайт '{}' сохранён: {}"),
        Msg::WebSiteRemoved => ("Site '{}' removed", "Сайт '{}' удалён"),
        Msg::WebSiteNotFound => (
            "site '{}' not found (asc web site list)",
            "сайт '{}' не найден (asc web site list)",
        ),
        Msg::WebSiteTargetRequired => (
            "choose where the site proxies to: --app <id> --port <port> or --to <host:port>",
            "укажите, куда проксировать сайт: --app <id> --port <порт> или --to <host:port>",
        ),
        Msg::WebInstalling => (
            "Installing the web server ({} mode), this can take a minute...",
            "Устанавливаем веб-сервер (режим {}), это может занять минуту...",
        ),
        Msg::FirewallDaemonRequired => (
            "the firewall is managed by the running daemon: start it (sudo asc service start) and rerun the command with sudo",
            "файрволом управляет работающий демон: запустите его (sudo asc service start) и повторите команду через sudo",
        ),
        Msg::FirewallNftMissing => (
            "nftables is not installed — install it: sudo asc firewall install",
            "nftables не установлен — установите его: sudo asc firewall install",
        ),
        Msg::FirewallInstalling => (
            "Installing nftables, this can take a minute...",
            "Устанавливаем nftables, это может занять минуту...",
        ),
        Msg::FirewallInstalled => ("nftables is ready: {}", "nftables готов: {}"),
        Msg::FirewallOffNote => (
            "The firewall is off — turn it on: sudo asc firewall enable",
            "Файрвол выключен — включите его: sudo asc firewall enable",
        ),
        Msg::FirewallApplied => ("Firewall rules applied", "Правила файрвола применены"),
        Msg::FirewallConfirmHint => (
            "Confirm within {} s with `asc firewall confirm`, otherwise the previous rules come back",
            "Подтвердите за {} с командой `asc firewall confirm`, иначе вернутся прежние правила",
        ),
        Msg::FirewallConfirmPrompt => (
            "Keep the new rules? [Y/n] (they roll back in {} s)",
            "Оставить новые правила? [Y/n] (откат через {} с)",
        ),
        Msg::FirewallConfirmed => (
            "Firewall change confirmed",
            "Изменение файрвола подтверждено",
        ),
        Msg::FirewallRolledBack => ("Firewall change rolled back", "Изменение файрвола откачено"),
        Msg::FirewallNoAnswer => (
            "no answer in time — the daemon rolls the change back",
            "ответа нет — демон откатит изменение",
        ),
        Msg::FirewallDisabled => (
            "Firewall turned off (table inet asc removed)",
            "Файрвол выключен (таблица inet asc удалена)",
        ),
        Msg::FirewallRuleSaved => ("Rule '{}' saved", "Правило '{}' сохранено"),
        Msg::FirewallRuleRemoved => ("Rule '{}' removed", "Правило '{}' удалено"),
        Msg::FirewallRuleNotFound => (
            "rule '{}' not found (asc firewall rules)",
            "правило '{}' не найдено (asc firewall rules)",
        ),
        Msg::FirewallNoRules => (
            "no rules yet — add one: asc firewall allow 443/tcp",
            "правил пока нет — добавьте: asc firewall allow 443/tcp",
        ),
        Msg::FirewallStoredNote => (
            "Saved. The firewall is off, so nothing changed yet — enable it: sudo asc firewall enable",
            "Сохранено. Файрвол выключен, поэтому ничего не изменилось — включите его: sudo asc firewall enable",
        ),
        Msg::FirewallUnapplied => (
            "There are changes that are not applied yet — apply them: sudo asc firewall apply",
            "Есть неприменённые изменения — примените: sudo asc firewall apply",
        ),
        Msg::FirewallPending => (
            "a change is waiting for confirmation, {} s left (asc firewall confirm | rollback)",
            "изменение ждёт подтверждения, осталось {} с (asc firewall confirm | rollback)",
        ),
        Msg::FirewallSetAdded => ("{} added to the {}", "{} добавлен в {}"),
        Msg::FirewallSetRemoved => ("{} removed from the {}", "{} удалён из {}"),
        Msg::FirewallSetNotFound => ("{} is not in the {}", "{} нет в {}"),
        Msg::FirewallSetEmpty => ("the {} is empty", "{} пуст"),
        Msg::FirewallSettingsSaved => ("Firewall settings saved", "Настройки файрвола сохранены"),
        Msg::FirewallRiskRequired => (
            "RAW mode replaces the whole nftables ruleset — Docker's and fail2ban's tables too — and can lock you out; add --i-understand-the-risk to continue",
            "режим RAW заменяет весь набор правил nftables, включая таблицы Docker и fail2ban, и может отрезать вам доступ; добавьте --i-understand-the-risk, чтобы продолжить",
        ),
        Msg::FirewallRulesetUnchanged => ("the ruleset was not changed", "набор правил не изменён"),
        Msg::FirewallBadSpec => (
            "'{}' is not a port spec — use <ports>[/tcp|/udp] such as 443/tcp or 8000-8100/udp, or icmp",
            "'{}' не похоже на порт — используйте <порты>[/tcp|/udp], например 443/tcp или 8000-8100/udp, либо icmp",
        ),
        Msg::FirewallRuleNeedsTarget => (
            "give a port spec or --from <address>",
            "укажите порт или --from <адрес>",
        ),
        Msg::FirewallBadTtl => (
            "'{}' is not a duration — use 90s, 30m, 24h or 7d",
            "'{}' не похоже на длительность — используйте 90s, 30m, 24h или 7d",
        ),
        Msg::Fail2banDaemonRequired => (
            "fail2ban is managed by the running daemon: start it (sudo asc service start) and rerun the command with sudo",
            "fail2ban управляется работающим демоном: запустите его (sudo asc service start) и повторите команду через sudo",
        ),
        Msg::Fail2banNotInstalled => (
            "fail2ban is not installed — install it: sudo asc fail2ban install",
            "fail2ban не установлен — установите его: sudo asc fail2ban install",
        ),
        Msg::Fail2banInstalling => (
            "Installing fail2ban, this can take a minute...",
            "Устанавливаем fail2ban, это может занять минуту...",
        ),
        Msg::Fail2banInstalled => ("fail2ban is ready: {}", "fail2ban готов: {}"),
        Msg::Fail2banUninstalled => ("fail2ban removed", "fail2ban удалён"),
        Msg::Fail2banSettingsSaved => ("fail2ban settings saved", "Настройки fail2ban сохранены"),
        Msg::Fail2banJailSaved => ("Jail '{}' saved: {}", "Jail '{}' сохранён: {}"),
        Msg::Fail2banBanned => ("{} banned in the {} jail", "{} забанен в jail {}"),
        Msg::Fail2banUnbanned => ("{} released", "{} разбанен"),
        Msg::Fail2banNotBanned => ("{} is not banned", "{} не забанен"),
        Msg::Fail2banNoBans => ("no addresses are banned", "забаненных адресов нет"),
        Msg::Fail2banNothingToChange => (
            "nothing to change — pass at least one option",
            "нечего менять — укажите хотя бы один параметр",
        ),
        Msg::WgDaemonRequired => (
            "WireGuard is managed by the running daemon: start it (sudo asc service start) and rerun the command with sudo",
            "WireGuard управляется работающим демоном: запустите его (sudo asc service start) и повторите команду через sudo",
        ),
        Msg::WgNotInstalled => (
            "WireGuard is not installed — install it: sudo asc wireguard install",
            "WireGuard не установлен — установите его: sudo asc wireguard install",
        ),
        Msg::WgInstalling => (
            "Installing wireguard-tools, this can take a minute...",
            "Устанавливаем wireguard-tools, это может занять минуту...",
        ),
        Msg::WgInstalled => ("WireGuard is ready: {}", "WireGuard готов: {}"),
        Msg::WgUninstalled => ("WireGuard removed", "WireGuard удалён"),
        Msg::WgSaved => ("Tunnel '{}' saved", "Туннель '{}' сохранён"),
        Msg::WgRemoved => ("Tunnel '{}' removed", "Туннель '{}' удалён"),
        Msg::WgUp => (
            "Tunnel '{}' is up and enabled at boot",
            "Туннель '{}' поднят и включён при загрузке",
        ),
        Msg::WgDown => (
            "Tunnel '{}' is down and disabled at boot",
            "Туннель '{}' опущен и выключен при загрузке",
        ),
        Msg::WgImported => ("Tunnel '{}' imported", "Туннель '{}' импортирован"),
        Msg::WgImportNeedsName => (
            "give the tunnel a name with --name (it cannot be taken from standard input)",
            "укажите имя туннеля через --name (из стандартного ввода его не взять)",
        ),
        Msg::WgPeerAdded => ("Peer '{}' added to {}", "Пир '{}' добавлен в {}"),
        Msg::WgPeerSaved => ("Peer '{}' saved", "Пир '{}' сохранён"),
        Msg::WgPeerRemoved => ("Peer '{}' removed", "Пир '{}' удалён"),
        Msg::WgNothingToChange => (
            "nothing to change — pass at least one option",
            "нечего менять — укажите хотя бы один параметр",
        ),
        Msg::WgNoInterfaces => (
            "no tunnels yet — create one: sudo asc wireguard add wg0 --address 10.8.0.1/24",
            "туннелей пока нет — создайте: sudo asc wireguard add wg0 --address 10.8.0.1/24",
        ),
        Msg::WgUnmanagedHeader => (
            "Other files in /etc/wireguard (not managed by ASC; import one to take it over):",
            "Другие файлы в /etc/wireguard (не под управлением ASC; импортируйте файл, чтобы взять его):",
        ),
        Msg::WgKeyShownOnce => (
            "The client config below holds the peer's private key; it is shown only now",
            "В клиентском конфиге ниже приватный ключ пира; он показывается только сейчас",
        ),
        Msg::WgNoClientConfig => (
            "this peer only routes networks, so there is no client config to print",
            "этот пир только маршрутизирует сети, клиентского конфига для него нет",
        ),
        Msg::WgConfigSaved => (
            "Client config written to {}",
            "Клиентский конфиг записан в {}",
        ),
        Msg::ScheduleMissingOption => ("{} is required", "нужно указать {}"),
        Msg::ScheduleBadHeader => (
            "header '{}' must look like 'Name: value'",
            "заголовок '{}' должен иметь вид 'Имя: значение'",
        ),
        Msg::ScheduleManagedWarning => (
            "note: this job is managed by {} — its next sync will overwrite local changes",
            "внимание: задачей управляет {} — следующая синхронизация перезапишет локальные изменения",
        ),
        Msg::Processing => ("processing...", "выполняется..."),
        Msg::DaemonUnreachable => (
            "daemon socket {} exists but the daemon is not answering — check the service: sudo asc service status",
            "сокет демона {} существует, но демон не отвечает — проверьте сервис: sudo asc service status",
        ),
        Msg::DaemonDirectFallback => (
            "asc: daemon is not reachable, operating directly",
            "asc: демон недоступен, выполняю напрямую",
        ),
        Msg::DbRootOnly => (
            "the local database covers every app on the node and is managed by root: run it with sudo",
            "локальная база охватывает все приложения ноды, ею управляет root: запустите команду через sudo",
        ),
        Msg::DbDisabled => (
            "the local database is not in use (ASC_NO_INDEX is set, or the database file cannot be opened — see the daemon log); apps are read from their files",
            "локальная база не используется (задан ASC_NO_INDEX или файл базы не открывается — см. журнал демона); приложения читаются из файлов",
        ),
        Msg::DbNever => ("never", "ни разу"),
        Msg::DbAgo => ("{} ago", "{} назад"),
        Msg::DbStatusPath => ("Database:        {}", "База:            {}"),
        Msg::DbStatusRoot => ("Apps directory:  {}", "Каталог прилож.: {}"),
        Msg::DbStatusSchema => ("Schema version:  {}", "Версия схемы:    {}"),
        Msg::DbStatusContents => (
            "Contents:        {} apps, {} files of .asc/",
            "Содержимое:      приложений {}, файлов .asc/ {}",
        ),
        Msg::DbStatusSize => ("Size:            {}", "Размер:          {}"),
        Msg::DbStatusRebuilt => ("Last rebuild:    {}", "Пересобрана:     {}"),
        Msg::DbStatusVerified => ("Last verify:     {}", "Сверена:         {}"),
        Msg::DbStatusWatcher => ("File watcher:    {}", "Слежение:        {}"),
        Msg::DbStatusMirrorLimit => (
            "Files larger than {} are kept without their content",
            "Файлы больше {} хранятся без содержимого",
        ),
        Msg::DbVerified => (
            "Verified {} apps: {} added, {} updated, {} removed ({} ms)",
            "Сверено приложений: {}; добавлено {}, обновлено {}, удалено {} ({} мс)",
        ),
        Msg::DbRebuilt => (
            "Database rebuilt: {} apps ({} ms)",
            "База пересобрана: приложений {} ({} мс)",
        ),
        Msg::DbRebuildSkipped => (
            "Skipped {} directories with a broken meta.json — see the log",
            "Пропущено каталогов с повреждённым meta.json: {} — подробности в журнале",
        ),
    };
    match lang() {
        Lang::En => en,
        Lang::Ru => ru,
    }
}

/// Translate a message key and substitute `{}` with `value`.
pub fn tf(msg: Msg, value: impl fmt::Display) -> String {
    t(msg).replacen("{}", &value.to_string(), 1)
}

/// Translate a message key and substitute two `{}` placeholders in order.
pub fn tf2(msg: Msg, a: impl fmt::Display, b: impl fmt::Display) -> String {
    t(msg)
        .replacen("{}", &a.to_string(), 1)
        .replacen("{}", &b.to_string(), 1)
}

/// Translate a message key and substitute three `{}` placeholders in order.
pub fn tf3(msg: Msg, a: impl fmt::Display, b: impl fmt::Display, c: impl fmt::Display) -> String {
    t(msg)
        .replacen("{}", &a.to_string(), 1)
        .replacen("{}", &b.to_string(), 1)
        .replacen("{}", &c.to_string(), 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_parses_case_insensitively() {
        assert_eq!("EN".parse::<Lang>().unwrap(), Lang::En);
        assert_eq!("ru".parse::<Lang>().unwrap(), Lang::Ru);
        assert!("de".parse::<Lang>().is_err());
    }

    #[test]
    fn tf_substitutes_placeholder() {
        set_lang(Lang::En);
        assert_eq!(tf(Msg::ConfigLangSet, Lang::Ru), "Language set to ru");
    }
}
