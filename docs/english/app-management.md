# 📱 Application management (daemon)

## 📌 Description

The core of the daemon: a single interface for managing applications of three kinds — 🐳 Docker containers, 📦 native applications (systemd units) and 🔧 plain processes (PID). The key difference from Portainer/Coolify: not just Docker.

## 🎯 Scenarios

- `asc app install helloworld` — install from a registry (Docker or native — the manifest decides).
- `asc app start|stop|restart|status|logs <name>` — lifecycle management. `asc app kill <name>` force-stops with SIGKILL, no graceful shutdown, for an app that does not respond to `stop`; it can run while that `stop` is still waiting, which then returns as soon as the app dies. `start` attaches to the app's console right away (Docker apps, interactive terminal — like `docker run` without `-d`); `asc app start -d <name>` starts detached, without attaching. When the host is short on the resources the manifest `requirements` declare, `start` warns with the figures and asks to continue at the user's own risk.
- **Custom names**: `asc install` asks for an app name (Enter keeps the default; non-interactively — `--name`). `asc app list` shows both the original ID and the NAME, and every command accepts either one: `asc app start "My Server"` = `asc app start cs2-server`. When an id and a name collide, the id wins; an ambiguous name (several apps named alike) is an error suggesting the id. Both are matched **case-insensitively** — ids are canonically lowercase (`HOMEBAR` installs as `homebar`, see [📦 package-manager](package-manager.md)), so `asc app start HOMEBAR` reaches it; an exact spelling still wins over a case-folded one, which keeps two names differing only in case addressable.
- **Multiple instances of one app**: installing an already-installed package no longer errors out — it becomes a new instance `<package>-2`, `<package>-3`, … (also its default name), so `asc install nginx` twice gives two independent `nginx`/`nginx-2` apps. Installing a whole stack again names its new instances the same way; `--name <prefix>` on a whole-stack install prefixes every member app instead, since a stack has no entity of its own.
- **`asc app disk <name>`**: disk usage — a quota bar when `quota.max_disk` is set, then a breakdown by Docker image, repository checkout, private data and custom volumes (Docker named volumes are marked shared and excluded from the app-directory total).
- **Image version and repull**: **`AppService.GetAppImage`** reports which image a Docker app runs — reference, tag, version (the `org.opencontainers.image.version` label, else a non-`latest` tag), the local manifest digest from `RepoDigests` and the id of the image the container was created from — and, with `check_remote`, the digest the registry serves for the tag right now (`/distribution/{name}/json` through the Engine: a manifest lookup, no layers, bounded at 15 s, same registry credentials as install). The verdict is `RESTART_REQUIRED` when the tag already points at a newer local image than the container runs, else `UP_TO_DATE`/`UPDATE_AVAILABLE` by digest, else `UNKNOWN` (a local build, nothing pulled, or the registry did not answer). **`AppService.RepullApp`** pulls a `latest` (or untagged) registry image afresh and restarts a running app when the image changed; a pinned tag, a digest, a locally built image or a non-Docker app is refused with `FAILED_PRECONDITION`. The restart needs no separate recreate path: the settings-drift check (`pkg::refresh`) now compares the container's image id with the id the reference points at, so any start/restart after a pull — including a manual `docker pull` — recreates the container onto the new image, like `docker compose up`. Capability `app.repull`. **`AppService.RepullAppStream`** is the same repull as a live feed — the image pull's layer lines, then the same `RepullAppResponse` — so the platform can run a repull as a background task with a log; a disconnected caller does not cancel it. Capability `app.repull.stream`.
- **`asc app clone <name> [--name <clone-name>]`**: a full copy of an app instance — repository, config and data — under a new id (the same `<id>-N` numbering a repeat `asc install` uses), with a live byte-progress bar over the copy on a terminal. The runtime itself is never copied (a Docker container/systemd unit/process cannot be), only recreated from the copied manifest and settings, exactly like a fresh install. The clone always starts stopped. **`AppService.CloneApp`/`CloneAppStream`** expose the same operation over gRPC/REST (`POST /v1/apps/{id}/clone`) for the platform's "Clone" button, the streamed sibling reporting the copy's progress as text lines (one per whole percentage point) the same way `InstallAppStream`/`UpgradeAppStream` do. Cloning to a *different* node reuses this locally, on the target, as the "install" phase of a cross-node move — see 🧬 app-cloning. That move needs to re-derive an install spec from the app's own recorded origin the way `asc app upgrade` already does internally (`meta.source`/`meta.package`/`meta.repo_path`/`meta.branch`), so `App` (`ListApps`/`GetApp`) now also carries `package`, `repo_path` and `branch` alongside the existing `source`/`version`/`commit` — all optional, all absent on an app installed by an older version.
- **`asc app upgrade <name>`** (alias `asc upgrade <name>`): for Docker Compose apps, repeat `--service <service>` to update the Git source once and rebuild only the selected services. Use `--pull-only` to update the source without rebuilding or restarting containers. Use `--branch <branch>` to switch and remember the tracked branch; it can be combined with either mode. `--service` and `--pull-only` are mutually exclusive, as are `--branch` and `@version`. Without flags, the existing upgrade behavior is unchanged. Shared source files can become visible immediately through bind mounts. Selecting services applies them even when the commit SHA is unchanged. After a deferred deployment, a normal full upgrade applies the update even if the SHA is unchanged. `--pull-only` also supports direct Git installs using Dockerfile or native manifests; installs without a direct Git source are rejected.
- **`asc app rebuild <name> [--service <service>] [--no-pull]`** (alias `asc rebuild`): pull or build the app's images afresh and force-recreate its containers **without changing its version** — the "same ref, git pull, rebuild" after a fix was pushed to the branch the app follows, or after a base image got a security update. By default the ref the app already follows is fetched first; `--no-pull` skips that; `--service` rebuilds one service of a docker compose app (and implies `--no-pull`). Docker and docker compose apps only. See **🧱 Rebuild** below.
- **Services of a docker compose app**: `asc app services <name>` lists every service with its state, health, image and ports; `--service <service>` on `asc app logs|start|stop|restart|kill` acts on one service instead of the whole project. Stopping a service is temporary — the next start, rebuild or upgrade of the app brings it back. Per-service settings (environment, CPU/memory limits, restart policy) survive upgrades. See **🧩 Services of a docker compose app** below.
- `asc app list` — a user sees **only their own** applications; `sudo asc app list` — the applications of all users. Short aliases: `asc ls` and `asc ps` — same output and same permissions.
- **`asc ports [<name>]`** / **`asc app ports [<name>]`**: the published ports of an app with their transport (`27015/tcp`, `27015/udp`, or `27015/tcp+udp` when both share the port), resolved from the app's `type: ports` settings — so a **stopped** app still reports the ports it will bind on the next start. A package that fixes its container side (`container:`) reads as `8080->3000/tcp`: the host port first, then the container port behind it. Without a name: a table of every visible app and its ports (root sees all users' apps). **`AppService.ListAppPorts`** is the same list over gRPC, for the platform: docker apps report their ports, every other kind returns an empty list.
- `asc stats [--live] [--sort cpu|mem]` — CPU, memory, disk and network consumption per application (like `docker stats`, see [📊 monitoring](monitoring.md)).
- **List subcommands**: `asc ls ports`, `asc ls disk` and `asc ls stats` switch the same app list to the ports, disk-usage or live-stats view — mirrors of `asc ports` / `asc disk` / `asc stats`.
- **`asc stacks`**: installed apps grouped by the stack (`asc.stack.yaml` package) they came from, rendered as a tree — the stack name annotated with how many of its apps are running (`[running/total]`), then its member apps as `├──`/`└──` branches (id, name, kind, state, version, uuid — same columns as `asc ls`), root sees all users' apps. The stack is read from `meta.package` (`"<stack>/<app>"`, recorded at install — see [📦 package-manager](package-manager.md)); an app installed on its own has no `/` in `package` and never appears here.
- The platform performs the same operations through the daemon API.
- After a server reboot the daemon restores the application states (running/stopped).

## 🏗️ Technical design

### 👥 Application groups per user

- Each application belongs to the Linux user who installed it (the owner is recorded in `meta.json` and the index).
- A regular user sees and manages **only their own application group**.
- Via `sudo` (or as `root`) the applications of **all users** are visible and accessible — the output is grouped by owner.
- The daemon API applies the same rule: the request context determines the visible group.
- **With the system daemon running**, the lifecycle commands (`ls`/`status`/`install`/`app start|stop|restart|logs|remove|info`) go through its unix socket `/run/asc/asc.sock`: the daemon reads the caller's uid from the kernel (SO_PEERCRED) and enforces this rule on the shared system store — a regular user manages their apps in `/asc/apps` **without sudo and without the docker group**, and `asc ls` / `sudo asc ls` finally agree on what is installed. Details — [📡 api](api.md).
- **The reporting commands take the same route**: `asc disk`, `asc ports`, `asc stats`, `asc stacks` and `asc upgrade` go through the socket too. They used to read the caller's *own* app tree in-process, so a user whose apps live in the system tree saw them in `asc ls` and "No apps installed" in every report next to it — and `asc app upgrade <id>` answered "app not found" for an app that was plainly there. What is left in-process is `asc app clone` and `asc backup`, which still need the system tree directly (root or no daemon).

### 📂 Application storage: /asc/apps/

Every application lives in a directory named after its ID:

```
/asc/apps/<id>/
├── .asc/              # 🔒 the daemon's own files — hidden from a plain `ls`
│   ├── meta.json      # 📇 application info: id, uuid, name, custom name, owner, version (tag), source, tracked branch, state
│   └── settings.json  # ⚙️ chosen setting values (see asc.settings.yaml in package-manager.md)
├── repository/        # 📦 the application's cloned repository (versions = git tags)
└── data/              # 💾 volumes — if the application runs in Docker
```

- **Installation = cloning the repository** of the package into `repository/`; switching versions = checking out the desired git tag (details — [📦 package-manager](package-manager.md)).
- `.asc/meta.json` is the source of truth for rebuilding the index after a crash/reboot.

#### 🔒 Service directory `.asc/`

The daemon keeps its own per-app files in the hidden `.asc/` directory, so the app directory shows only what belongs to the application itself (`repository/`, `data/`, volume folders). Change these files through `asc` (`asc app settings`, `asc app rename`, …) — editing them by hand can break the CLI and the platform's control of the app; the platform's file manager warns about that and asks you to take the risk before any change inside `.asc/`.

- **Migration**: apps installed by an older version kept `meta.json` at the directory root and the setting values in `config/settings.json`. The first time the daemon or CLI reads such an app, both files are moved into `.asc/` (settings first, meta last — an interrupted move is simply redone next time) and the now-empty `config/` is removed; anything else the user put into `config/` stays. When the move cannot be done (e.g. a regular user reading a tree they cannot write), the files are read from their old locations and the app keeps working.
- `.asc` is a reserved volume folder name; `config` and `meta.json` no longer are.
- **Path scoping by user**: `/asc/apps/` (with `/etc/asc/config.toml` and `/var/lib/asc`) is the tree of the **root** installation — the system daemon and `sudo asc`. Running `asc` as a regular user **without a running system daemon** works against a private tree under `~/.asc/` instead: `~/.asc/apps`, `~/.asc/data`, `~/.asc/config.toml` — so the user edits their apps' settings and config without sudo. With the daemon present, the lifecycle commands operate on the shared system tree through the daemon socket instead (see above). The root-managed `[policy]` section is still read from the system config and cannot be overridden per user.

#### 🗃️ Local database: the app index

The daemon keeps a local database of installed apps — SQLite in `<data_dir>/index.db` (`/var/lib/asc/index.db` for the system daemon, `~/.asc/data/index.db` for a regular user working without one; mode `0600`, WAL journal). It mirrors **everything in every app's `.asc/`**: `meta.json`, split into columns for lookups, and the content of every other top-level file there — `settings.json`, `compose.override.yaml`, `compose.override.orphaned.yaml` and whatever is added later — each with a stamp of the file it was read from (`inode:size:mtime:ctime`, so even a file replaced with its mtime preserved is noticed). It also records the commit `repository/` is checked out at.

- **What it is for**: `asc ls`, `/v1/apps`, `ListApps` and `GetStatus` read the app list from it — no `meta.json` reads and no `git rev-parse` per app — and every CLI command checks the daemon with `GET /v1/health` instead of a full app listing. The backup scheduler reads every app's policy from the mirrored `settings.json` once a minute instead of reading the files. Runtime states are observed in one batch: one Engine container list for all docker and compose apps, one `systemctl show` for all systemd units, a pid check for process apps.
- **The files stay the source of truth.** Backups, clones and manual recovery work on them; the database is derived from them and can always be rebuilt. Operating on one app (`start`, `upgrade`, …) still reads its own `meta.json`.
- **Kept in sync with the files**: every write by the daemon or the CLI goes to the file first and is written through into the database right away; an inotify watcher (Linux) on the apps directory, each app directory, its `.asc/` and `repository/.git` re-syncs an app changed around the daemon (a hand-edited file, a restored directory); the daemon verifies the database against the files once a minute and at start — `stat` only, no file reads. The CLI working without a daemon verifies before it reads the list.
- **Not mirrored**: `op.lock` (the operation lock), temporary `*.tmp` files of an atomic write in flight, symlinks and sub-directories — `.asc/backups/` holds copies of the user's *repository* files saved during an upgrade, not app state. A file larger than 1 MiB is recorded without its content.
- **Self-healing**: no database, a schema change or a changed `apps_dir` → a full rebuild from the files at start; a broken file (or one written by a newer daemon) is moved aside as `index.db.broken-<ts>` and rebuilt. Deleting `index.db` is always safe.
- **`asc db status`** shows the database path, schema version, apps directory, how many apps and files it holds, its size and when it was last rebuilt and verified; **`asc db verify`** compares it with the files and fixes what differs; **`asc db rebuild`** rebuilds it from scratch. Root only — through the daemon (`GET /v1/db`, `POST /v1/db/verify`, `POST /v1/db/rebuild`) when it runs, on the file directly otherwise.
- **Escape hatch**: `ASC_NO_INDEX=1` in the environment of `asc` (or the daemon's unit) keeps it on the plain file scan.

#### 🆔 Instance UUID

Alongside the `id`, every instance gets a **UUID** generated at `asc install` and stored in `meta.json` as `uuid`. It survives upgrades and is shown as the last column of `asc ls`:

```
ID          NAME        KIND     STATE       VERSION  UUID
pingpong    Ping Pong   docker   stopped     0.1.0    6f8a1c2e-3b4d-4e5f-8a9b-0c1d2e3f4a5b
legacy-app  Legacy App  docker   stopped     1.2.0    -
```

Why a second identifier: an `id` is **reusable**. Removing `helloworld-2` frees that id for the next install, so anything that outlives the app — stored credentials, platform records, audit history — would silently re-bind to a different application. A UUID is retired with the instance and never reissued.

- Generated as a random UUIDv4 (RFC 4122) from `/dev/urandom` — no extra dependency for sixteen bytes.
- **Optional in `meta.json`**: apps installed by an older version have no `uuid` key, load normally and display `-`. Nothing is backfilled behind the user's back.
- `asc app clone` gives the clone its **own** UUID — it is a separate instance, not a copy of an identity.
- Exposed by the API as `App.uuid` (proto field 10, REST `uuid`), absent when unset.

### 🐳 Host containers

`asc docker ps` lists **every** container on the host, not just the ones ASC
installed, and `asc docker stats` reports their live CPU and memory. Both go
through the Engine API like the rest of the driver, and both are **root
only**: a container ASC did not create has no owner for the ownership check
to work against, so there is nothing to scope a non-root caller to.

- A container that *is* an ASC application is marked as such. The link is
  resolved from each application's own `meta.json` runtime, **never** by
  looking for an `asc-` prefix on the container name: that prefix is a naming
  convention the daemon happens to use, not a claim of ownership, and an
  operator is free to name a hand-made container the same way.
- Compose's `com.docker.compose.project` / `.service` labels are lifted out of
  the raw label map into their own fields, so a caller does not have to know
  how Compose spells its own keys.
- **Sizes are opt-in** (`asc docker ps -s`, `size=1`): the Engine walks every
  container's writable layer to answer, which is a visible pause on a busy
  host and pointless for a caller that only wants the list.
- **Stats are a separate call**, not a column of the list. A CPU percentage
  needs two readings ~500 ms apart, and the listing must not pay that cost
  every time it is opened — the same split `asc ls` and `asc stats` already
  make. The two readings are taken around one shared sleep, so asking about
  fifty containers costs the same ~500 ms as asking about one, and the id
  filter is applied *before* the window rather than after.
- A container that disappears between the two readings is simply left out of
  the result: that is an ordinary race, not a failed call.

**Lifecycle control is deliberately absent here.** An ASC application's
container must not be started or stopped behind the application manager's
back — `desired_state` is reconciled after a daemon restart, so the container
would come straight back and the operator would read that as a bug; use
`asc app start|stop` instead. A container ASC does not own has no
authorization model at all, which is a separate task with its own capability.

### 🧹 Host inventory & cleanup

`asc docker images|volumes|networks|df` extend the host inventory beyond
containers: every image, named volume and network the Engine knows about,
plus a `df` summary mirroring `docker system df`. `asc docker prune
images|volumes|build-cache [--dry-run] [--dangling]` removes what is unused —
never anything an installed application still needs.

- **An image or volume an installed app declares is protected — running or
  stopped.** The protected set is computed from each app's own manifest and
  settings (the image it currently resolves to via `runtime.image`/
  `runtime.image-build`, and every named volume a `type: volumes` setting
  declares), never from labels or naming conventions. `asc docker images`/
  `volumes` mark a protected row and say which app is holding it.
- **Removal is one item at a time, never the Engine's own bulk `/images/prune`
  or `/volumes/prune`.** A container ASC did not create carries no ownership
  label, so a filtered bulk prune would either miss nothing (no filter) and
  risk removing something in active use through a race, or filter on a label
  this daemon only started adding later and therefore leaves every
  pre-existing container's image unprotected. Per-item removal makes the
  protected-set check exact and makes `--dry-run` report precisely what would
  happen, not an estimate.
- **Networks are inventory-only — there is no `asc docker prune networks`.**
  ASC never creates or deletes networks of its own, and the Engine's own
  network prune removes any network with no *running* container attached,
  including a stopped Compose stack's network — silently breaking its next
  `up`. Showing networks without a delete path avoids that trap entirely.
- **`asc docker df` is not cheap and is never polled.** Like `docker system
  df`, answering it makes the Engine walk every image layer and volume; call
  it when opening a cleanup view, not on a timer.
- **Container labels** (`asc.managed`, `asc.app.id`, `asc.app.uuid`) are
  written on every container ASC creates from then on, for a future
  caller that wants to recognize an ASC-managed container without matching by
  name. They are informational only: the settings-drift check
  (`container_applied`) never reads labels back, so adding them cannot trigger
  an unwanted recreate of an already-running container.

### 🧱 Rebuild

`AppService.RebuildApp` / `RebuildAppStream` (`pkg::rebuild`), REST `POST /v1/apps/{id}/rebuild {"service"?, "pull_source"?}`, CLI `asc app rebuild` / `asc rebuild`, MCP tool `app_rebuild`. Capability `app.rebuild`.

- **docker compose, whole project** — the in-place steps of a compose upgrade (see [📦 package-manager](package-manager.md)): with `pull_source` the ref the app already follows is fetched (its branch head, the tag it is pinned to — a tag does not move, so the commit stays — or the default branch HEAD) and checked out, local edits are saved first; then the checks, `pull`/`build --pull` while the old containers keep running, and `up --force-recreate`. Without `pull_source` the fetch is skipped. `meta.version`/`meta.branch` never change; a failure rolls back exactly like an upgrade.
- **docker compose, one service** — `build --pull <service>` (it has a `build:` section) or `pull <service>`, then `up -d --no-deps --force-recreate <service>` (`--no-start` when the service is not running). The other services are not touched. `service` together with `pull_source` is `INVALID_ARGUMENT` — a single service is rebuilt from the source the app already has.
- **docker** — with `pull_source` and a moving ref (the branch the app tracks, or the default branch of an untagged repository a direct install follows) whose upstream commit differs from the installed one, the app is stopped, upgraded onto the same ref (the usual clone-beside upgrade — the data lives outside `repository/`) and started again later; a tag-pinned or registry app has nothing to fetch. Then the image: a prebuilt one is pulled under **whatever tag it has** (a repull only does `latest`), a locally built one is rebuilt with `pull` (a fresh base image); and the container is recreated (`refresh::recreate`) and started if it was running.
- **systemd / process** — nothing to rebuild: `NotRebuildable`, `FAILED_PRECONDITION` (REST 409).
- **State is kept**: the desired state never changes; a stopped app stays stopped, with its containers recreated. `RebuildAppResponse` says which services were rebuilt, the commit before and after, whether the source moved (`source_updated`) and whether the app runs.
- **One operation at a time**: a rebuild holds the app's operation lock (`.asc/op.lock`) like an upgrade does; the second of two is refused with `FAILED_PRECONDITION`.
- **Live progress**: `RebuildAppStream` sends git, pull and build output as `line` events and ends with the same `RebuildAppResponse`; closing the stream cancels the rebuild at its next checkpoint (the recreate itself always runs to completion).

### 🧩 Services of a docker compose app

`AppService.ListAppServices`, `ControlAppService`, `GetAppServiceSettings`, `SetAppServiceSettings` (`apps::compose_services`), capability `app.services`. Every one of them answers `INVALID_ARGUMENT` for an app that is not a docker compose app and `NOT_FOUND` for a service the project does not have.

- **Where the data comes from.** The service names are those `docker compose config --services` last reported (`Runtime::Compose.services`; an older app's compose files are parsed instead). The containers come from **bollard**, `list_containers` filtered by the `com.docker.compose.project` label; a service with no container is `missing`; health is the container's healthcheck status. The first replica — a running one first — is what a single-container view shows. With `with_stats` one shared ~500 ms sample covers this app's running containers only (the sampler `list_container_stats` uses, without its root-only restriction: the caller owns the app).
- **The app list carries a summary.** `App.compose_services` (`name`, `state`, `health` per service) is filled from **one** bollard container list per `ListApps` call, which also gives every compose app its state — no `docker compose ps` per app.
- **Actions** (`ControlAppService`, `asc app start|stop|restart|kill <app> --service <s>`): stop, restart and kill act on the service's containers through bollard; start does too, or, for a service with no container yet, runs `up -d --no-deps <service>`. The app's `desired_state` is left alone — stopping a service is temporary. `DockerService.ControlContainer` still refuses an ASC app's containers.
- **Logs** (`GetAppLogsRequest.service`, `asc app logs <app> --service <s>`): a single container is read through bollard; several replicas through `docker compose logs --no-log-prefix <service>`. Either way without the service-name prefix the whole-project log has.
- **Settings — the daemon's override file.** `<app_dir>/.asc/compose.override.yaml` (`apps::compose_override`): the daemon's own file, outside `repository/` and git, `0600` and owned like the app directory (environment values may be secrets), given to the plugin as the last `-f`. It holds only `environment`, `deploy.resources.limits.{cpus,memory}` and `restart` — no `volumes`, `ports`, `build` or `env_file`, so it can neither widen the bind mounts nor carry a relative path. When the package's file sets its limits with the legacy `cpus:`/`mem_limit:` keys, the override uses those same keys (compose refuses a limit set both ways). Every `$` in a value is written doubled, so compose does not interpolate it.
  - **Validation**: the service exists; variable names match `[A-Za-z_][A-Za-z0-9_]*`; `cpus` > 0 and at most the host's cores; memory at least 6 MiB; `restart` is `no`, `always`, `on-failure[:N]` or `unless-stopped`.
  - **Write**: a temporary file → `config -q` over the project with it → atomic `rename`; the recorded service names are refreshed. The write holds the app's operation lock.
  - **Apply**: with `apply`, a running service whose overrides changed is recreated alone (`up -d --no-deps --force-recreate <service>`, `applied`); otherwise a running service reports `restart_required`, and a stopped one picks the overrides up when it next starts.
  - **Read**: `GetAppServiceSettings` returns what the override sets and the effective values compose resolves with it — variable **names** only, never their values.
  - **Upgrades and backups**: a checkout never touches the file; entries of services that disappear from the compose files move to `.asc/compose.override.orphaned.yaml`. A backup archives it next to `settings.json` and a restore puts it back.

### ⚙️ Core

- **Drivers**: the `AppDriver { start, stop, kill, restart, state, logs, remove }` trait (`kill` is SIGKILL: `docker kill`, `docker compose kill`, `systemctl kill --signal=SIGKILL`, killing the process; safe alongside a `stop` still in flight) with implementations `DockerDriver` (via the **Docker Engine API over the unix socket** — not the `docker` CLI; the socket path is configurable — `[docker] socket`, default `/var/run/docker.sock`), `SystemdDriver` (units `asc-app-<id>.service`), `ProcessDriver` (supervised PID: a pid file and a log file in the application directory). Application installation (creating a container/unit from the manifest) is the package manager's job.
- **Docker Engine API**: the daemon talks to Docker through the Engine API (the `bollard` client, unix socket), not the CLI — this works for rootless installations and non-standard socket locations (just set the path in the config). Control operations (start/stop/inspect/create/remove) are synchronous; log streaming and attach for the console are asynchronous over the same socket. Container creation pulls the image by itself when it is not on the host (a pull through the same Engine API); an Engine response with any HTTP status is not treated as Docker being unreachable — the user sees the Engine's own message.
- **Application index**: `meta.json` is the source of truth; the list of apps comes from the local database (SQLite, see **🗃️ Local database** above), synced with the files on every change and verified against them. At startup the daemon opens (or rebuilds) the database, then compares the desired state (`desired_state`) with reality (containers, units, processes) and restarts anything that has fallen over.
- **Logs**: a single interface — docker logs / journald / file; streaming out via [🖥️ console](console.md).
- **Cluster mode (post-MVP)**: multiple *nodes* running the platform together. Multiple instances of one application on a single node already work (above).
- **MVP CLI commands**: `asc status`, `asc stats`, `asc ports`, `asc stacks`, `asc rebuild`, `asc app list|install|remove|start|stop|restart|logs|info|disk|ports|clone|settings|rebuild|services` (+ the `asc ls`/`asc ps` aliases for the list, and `asc ls ports|disk|stats` for the ports/disk/stats views), `asc service` (managing the daemon itself), `asc db status|verify|rebuild` (the local database), `asc docker ps|stats|images|volumes|networks|df|prune` (host containers, images, volumes, networks and cleanup).
