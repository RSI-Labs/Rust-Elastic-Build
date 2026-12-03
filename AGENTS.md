# Elastic Build — Agent Operating Guide

> Audience: autonomous coding agents and build agents that need to run, use,
> integrate with, or modify this repository.
>
> Scope: macOS and Linux only. Build actions execute with `/bin/sh`.
>
> Repository: `Rust-Elastic-Build` — a reference-aware, shared build
> coordinator and content-addressed artifact cache for many agents/repos.

---

## 0. TL;DR for agents

- **Goal:** many clients/repos share source, binaries and build actions. An
  identical package/crate/build action must compile **once**, not once per repo.
- **Workspace:** Rust workspace with `elastic-core`, `elastic-server`,
  `elastic-client`.
- **Default test command:** `cargo test --workspace --locked`
- **Default format command:** `cargo fmt --all`
- **Fresh server defaults:** `bind=127.0.0.1`, `port=7878`,
  `data_dir=./elastic-data`, local worker enabled, build parallelism =
  all logical CPU threads, build profile = `release`, optimization = `3`
  (maximum).
- **Server entry point:** `cargo run -p elastic-server -- --config <file>`
- **Client entry point:** `cargo run -p elastic-client -- <command>`
- **Do not run destructive operations against an existing `data_dir` unless the
  task explicitly allows it.** Tests must use `tempfile::TempDir`/`TestServer`.
- **Do not assume Windows compatibility.** No `.bat`/PowerShell paths.
- **Package versions are immutable.** Publish different content under the same
  `name@version` only after bumping the version.
- **A cache hit requires the same artifact key:** unit/namespace/hash +
  build profile + optimization + OS/arch/compiler + variant, or package module
  checksum + build profile + optimization + target.
- **No authentication/TLS is built in.** Treat the server as trusted
  infrastructure.

---

## 1. What this system is

Elastic Build is a global build coordinator for fleets of coding agents. It
implements the design in `draft/building_system.md`:

- Fine-grained cache units: file, function, module interface, generic instance,
  build action.
- Global build deduplication keyed by deterministic action keys.
- Content-addressed source/binary storage.
- A persistent reference graph over clients, artifacts, packages, actions,
  pins, leases and on-disk artifact locations.
- Reference-aware, cost-aware garbage collection with trash/restore.
- Native, local-Docker, and remote client modes.
- Local and remote pull-based build workers.
- Web dashboard, structured logs, Prometheus metrics, alerts/webhooks.

![Architecture overview](docs/architecture-overview.png)

For a visual walkthrough see `docs/architecture.md` (Chinese, Mermaid diagrams).
For user-facing overview see `README.md`.

### Platform / scope

Supported:

- macOS
- Linux
- `/bin/sh` build commands

Not supported:

- Windows
- Windows containers
- multiple coordinated SQLite server instances
- built-in authentication/authorization or TLS termination

---

## 2. Repository map

```text
Cargo.toml                         workspace
Cargo.lock                         committed lockfile
README.md                          user-facing overview
AGENTS.md                          this guide
draft/building_system.md           original requirements (read-only)

config/
  elastic-server.example.toml
  elastic-client.example.toml
  elastic.toml.example

docs/
  architecture.md                  architecture walkthrough
  architecture-overview.png/.svg   rendered overview

crates/elastic-core/               no HTTP / no DB
  src/lib.rs
  src/checksum.rs                  module/file/function/interface/generic/action checksums
  src/cache.rs                     Target, ArtifactKey, CacheUnit
  src/archive.rs                   deterministic tar.gz create/extract
  src/manifest.rs                  elastic.toml parser
  src/model.rs                     shared DTOs, RuntimeSettings, enums
  src/gc.rs                        retention score / victim selection
  src/error.rs

crates/elastic-server/
  src/main.rs                      CLI
  src/lib.rs                       start()/RunningServer/background tasks
  src/config.rs                    TOML config + env overrides
  src/api.rs                       Axum routes/handlers
  src/service.rs                   coordinator/business logic
  src/db.rs                        SQLite schema, graph, queue, events
  src/gc.rs                        orphan/cache/trash GC
  src/worker.rs                    local worker + action execution + reaper
  src/state.rs                     AppState, runtime settings persistence
  src/store.rs                     content-addressed blob store
  src/events.rs                    SQLite + rotating JSONL logs
  src/metrics.rs                   atomic counters + Prometheus text
  src/monitor.rs                   status/alerts/webhooks
  src/dashboard.rs                 single-page dashboard
  src/background.rs                offline monitor, scheduled GC, monitor loop
  tests/                           integration test suites

crates/elastic-client/
  src/main.rs                      CLI
  src/lib.rs
  src/client.rs                    high-level ElasticClient
  src/api.rs                       low-level HTTP ApiClient
  src/cache.rs                     local cache + offline build
  src/marker.rs                    .elastic/deps marker store
  src/daemon.rs                    remote heartbeat/scan/callback daemon
  tests/local.rs                   local/offline tests
```

---

## 3. Mental model

### 3.1 Entities

- **Client / repo:** one agent workspace identified by `client_id`, with a
  `repo_path` and mode (`native`, `docker`, `remote`).
- **Package:** named `name@version`, published as source `.tar.gz`, with an
  optional build command and output list, plus dependency declarations.
- **Crate:** in this system a crate is modeled as a package (typically a library
  package such as `crate-core`). The build system is language-agnostic.
- **Module checksum:** SHA-256 over sorted `(relative file name, file contents)`
  pairs. It is the immutable identity of package source.
- **Artifact:** a cached source file, binary bundle, object, fine-grained unit,
  or action output. Artifacts are content-addressed by a deterministic key.
- **Blob:** the actual bytes in the content-addressed store; identified by
  SHA-256 of the bytes.
- **Action:** one build step (`/bin/sh -c command`) with inputs, outputs,
  build profile, optimization, target, threads, timeout and priority.

### 3.2 Key invariants

1. **One active action per action key.**
   `actions_active_key` is a partial unique index over
   `queued`, `blocked`, `running`. Identical requests share the existing action.
2. **One binary artifact per package/profile/optimization/target.**
   Deterministic artifact ID = SHA-256 of the artifact key.
3. **Package source is shared by checksum.**
   Publishing identical source from multiple repos under the same
   `name@version` returns the existing package; different source under the same
   version conflicts.
4. **Client references are the primary retention signal.**
   Artifact is not collected while a client references it, a live artifact
   depends on it, it is pinned (when pins are enabled), leased, or has a valid
   on-disk location.
5. **No refs + no other retention = trash or delete.**
   With trash enabled it moves to `trash`; otherwise it is permanently deleted.
6. **Package metadata dies with its last artifact.**
   When the final artifact for a module checksum is permanently purged, its
   `packages` row is deleted too.
7. **Immutable versions.**
   `name@version` cannot change content. Bump the version for new content.

### 3.3 Artifact key

```text
ArtifactKey {
  kind: source | binary | object | file | function |
        module_interface | generic_instance | build_action | action_output,
  module_checksum: source module checksum OR fine-grained compiler hash,
  profile: debug | release,
  optimization: 0..3,
  target: { os, arch, compiler_version },
  variant: optional string
}

artifact_id = SHA-256(canonical_bytes(ArtifactKey))
```

The default profile is `release`; the default optimization is `3` (maximum).
Source artifacts are shared between debug and release and always use the
canonical `release` source key. Binary and fine-grained artifacts are separate
per profile.

Source artifacts use portable target:

```json
{"os":"any","arch":"any","compiler_version":"latest"}
```

Package binary artifacts use `kind=binary`, the package module checksum,
the requested build profile, optimization and concrete target.

### 3.4 Action key

```text
action_key = SHA-256(
  command
  + sorted env
  + inputs
  + outputs
  + profile
  + optimization
  + target.os/arch/compiler_version
)
```

For generic actions the caller-provided `inputs` should include every content
identity that can change outputs. `module_checksum`, `artifact_variant`,
`threads` are appended to the inputs by the server before hashing.

### 3.5 Action lifecycle

```text
blocked ── deps succeeded ──▶ queued ── claim ──▶ running ──▶ succeeded
   │                            ▲                  │
   └── dep failed ──▶ failed    └── timeout/retry ─┘
```

- `blocked`: waiting for action dependencies.
- `queued`: ready to be claimed.
- `running`: leased to one worker.
- `succeeded` / `failed` / `cancelled`: terminal.
- The reaper requeues expired `running` actions until
  `max_action_retries`; after that they fail.

### 3.6 Reference graph

```text
clients ──client_refs──▶ artifacts ◀──artifact_deps── artifacts
clients ──pins────────▶ artifacts
clients ──leases──────▶ artifacts        (owner can also be a worker/action)
clients ──locations───▶ artifacts        (real on-disk files)
packages ─source─────▶ artifacts
actions  ─artifact────▶ artifacts
actions  ─action_deps─▶ actions
```

Artifact retention reasons are exposed by:

```http
GET /api/v1/artifacts/{artifact_id}/detail
```

The response includes `refs`, `dependencies`, `dependents`, `pins`, `leases`,
`locations`, `deletable`, and human-readable `retention_reasons`.

### 3.7 States and modes

Client modes:

- `native`: client and server on the same host; server can scan `repo_path`.
- `docker`: client in a local container; server scans `host_repo_path` when set.
- `remote`: server calls the client daemon for `/scan` and completion callbacks.

Client statuses: `online`, `offline`, `destroyed`.

Artifact states: `pending`, `live`, `trash`, `failed`.

GC runs are recorded in `gc_runs`; events are recorded in SQLite and a rotating
JSONL file.

---

## 4. Quick start

### 4.1 Prerequisites

- macOS or Linux
- Rust stable (tested with 1.100.1 in Docker)
- `cargo`
- `/bin/sh`
- optional: Docker for containerized tests

### 4.2 Build and test

```bash
cd Rust-Elastic-Build
cargo fmt --all
cargo test --workspace --locked
```

### 4.3 Start the server

```bash
cp config/elastic-server.example.toml elastic-server.toml
cargo run -p elastic-server -- --config elastic-server.toml
```

- API: `http://127.0.0.1:7878`
- Dashboard: `http://127.0.0.1:7878/`
- Health: `GET /health`
- Metrics: `GET /metrics`

### 4.4 Register a client

```bash
cargo run -p elastic-client -- register \
  --server http://127.0.0.1:7878 \
  --client-id agent-a \
  --repo /absolute/path/to/repo \
  --mode native
```

This writes `elastic-client.toml` by default (or `--config <path>`).

### 4.5 Publish and add

```bash
# repo has a demo/ directory containing elastic.toml
cargo run -p elastic-client -- add demo@1.0.0 --source ./demo --opt 3 --profile release

cargo run -p elastic-client -- fetch demo@1.0.0 --opt 3 --profile release
cargo run -p elastic-client -- list
cargo run -p elastic-client -- remove demo@1.0.0
```

The high-level client:

1. uploads the source archive (if `--source` was given),
2. asks the server to add the dependency,
3. waits for build actions,
4. downloads source/binary artifacts into the local cache,
5. writes `.elastic/deps/<name>@<version>.json`,
6. reports artifact locations to the server.

### 4.6 Remote client daemon

```bash
cargo run -p elastic-client -- daemon --port 8787

cargo run -p elastic-client -- register \
  --server https://build.example.com \
  --client-id remote-a \
  --repo /absolute/repo \
  --mode remote \
  --callback-url http://10.0.0.42:8787
```

The server posts to:

- `POST <callback_url>/scan`
- `POST <callback_url>` (and `/callback`) for `action.completed`

The daemon exposes `/health`, `/scan`, `/callback`.

### 4.7 Fully offline build

```bash
cargo run -p elastic-client -- local-build --source ./demo --opt 3 --profile release

cargo run -p elastic-client -- add demo@1.0.0 --offline --source ./demo --opt 3 --profile release
```

`local-build`/`add --offline` never contact the server. They cache the source
archive and build output under the repo's local cache. They compile the supplied
package only; automatic local dependency-source resolution is not implemented.

---

## 5. Package format and build contract

### 5.1 Source archive

Clients pack a source directory as a deterministic `.tar.gz` with root-level
relative paths. The server safely extracts it and rejects traversal, links and
unsafe entries.

The module checksum excludes these path components:

```text
.git/
.elastic/
target/
node_modules/
.DS_Store
```

Everything else regular and readable contributes to the checksum. Symlinks are
skipped.

### 5.2 `elastic.toml`

```toml
[package]
name = "demo"
version = "1.0.0"

[build]
command = "sh build.sh"
outputs = ["target/libdemo.a"]
rebuild_cost_ms = 2500

[dependencies]
base = "1.0.0"
```

Rules:

- `package.name` / `package.version` must match the publish query if present.
- `build.command` is executed with `/bin/sh -c` inside the extracted package.
- `outputs` are files or directories relative to the package root.
- Missing declared outputs fail the build.
- Packages without a build command are source-only.
- Dependencies are exact `name = "version"` pairs.
- `rebuild_cost_ms` is advisory for GC.

### 5.3 Build environment

The worker injects:

| Variable | Meaning |
| --- | --- |
| `ELASTIC_BUILD_PROFILE` | `release` or `debug` |
| `ELASTIC_OPT_LEVEL` | 0..3 |
| `ELASTIC_TARGET_OS` | requested target OS |
| `ELASTIC_TARGET_ARCH` | requested target architecture |
| `ELASTIC_COMPILER_VERSION` | requested compiler version |
| `ELASTIC_PACKAGE_DIR` | extracted source root |
| `ELASTIC_ACTION_ID` | action UUID |
| `ELASTIC_THREADS` | action threads when > 0 |
| `ELASTIC_DEPS_DIR` | directory containing extracted dependency bundles |
| `ELASTIC_DEP_<NAME>_DIR` | per-dependency directory |

Dependency bundle layout:

```text
$ELASTIC_DEPS_DIR/<dependency-name>-<version>/
  target/...       # paths preserved from the dependency's output bundle
```

Example:

```bash
cat "$ELASTIC_DEPS_DIR/base-1.0.0/target/generated.txt" > target/out.txt
```

### 5.4 Package build lifecycle

1. Publish source → module checksum → source artifact.
2. Add dependency at a build profile / optimization / target.
3. Resolve dependency graph recursively.
4. Compute deterministic binary artifact key including profile and optimization.
5. Enqueue one action per `action_key` (deduplicated).
6. Worker extracts source + dependency bundles, runs build, bundles outputs.
7. Server marks the binary artifact live and wakes blocked dependents.
8. Clients download source/binary and retain them via refs/locations.

---

## 6. Client guide

### 6.1 Client config

Example (`config/elastic-client.example.toml`):

```toml
server = "http://127.0.0.1:7878"
client_id = "my-agent"
repo_path = "/absolute/path/to/repo"
mode = "native" # native | docker | remote
# callback_url = "http://10.0.0.42:8787"
# host_repo_path = "/host/path/when/running/in/docker"
# cache_dir = "/absolute/path/to/repo/.elastic/cache"
heartbeat_secs = 30
```

CLI:

- global `--config` default `elastic-client.toml`
- global `--server` overrides `server`
- relative paths in config are resolved relative to the config file

### 6.2 CLI commands

| Command | Purpose |
| --- | --- |
| `register` | register client and write config |
| `heartbeat` | one heartbeat |
| `add <name@version>` | publish optional source, add dependency, wait, download, marker |
| `remove <name@version>` | remove locations, report refs, delete marker |
| `fetch <name@version>` | re-add/fetch into local cache |
| `list` | list server-known dependencies |
| `scan` | ask server to reconcile repo markers |
| `destroy` | report client destroyed, clear markers |
| `pin <artifact_id>` / `unpin` | manage pins |
| `daemon` | heartbeat + remote scan/callback server |
| `local-build --source DIR` | local compile/cache only |
| `locations <artifact_id>` | list reverse-map locations |
| `report-location <artifact_id> <path>` | report local file/dir location |
| `validate-locations <artifact_id>` | validate locations on server |
| `status` | monitor snapshot |
| `gc` | trigger server GC |
| `show-config` | print resolved config |

`add`/`fetch`/`local-build` options: `--source`, `--profile release|debug`
(default `release`), `--opt 0..3` (default server setting `3`), `--os`, `--arch`,
`--compiler`, `--pin`, `--source-only`, `--binary-only`, `--offline`, `--timeout`.

### 6.3 Local cache layout

```text
<repo>/.elastic/cache/
  artifacts/<artifact_id>
  artifacts/<artifact_id>.json
  tmp/
<repo>/.elastic/deps/
  <safe-name>@<safe-version>.json
```

Markers contain name/version, module checksum, build profile, optimization, target,
source and binary artifact IDs, timestamp.

### 6.4 High-level client behavior

- `add` publishes source if provided.
- `add` calls the server and waits for all returned actions.
- After build, it calls add again to get final artifact metadata.
- Downloads artifacts into local cache.
- Reports location `path + file checksum` for each cached artifact.
- Writes marker only after success.
- `remove` removes this client's locations for the dependency first, then
  removes references so GC can collect immediately; marker deletion follows.
- `destroy` reports destruction; server removes refs, pins, leases, locations.
- `fetch` reuses local cache but still reconciles references with the server.

### 6.5 Offline semantics

- `local-build` computes the same module checksum and deterministic binary
  artifact keys, including build profile and optimization.
- Cache hit = no build script execution.
- `add --offline --source DIR` writes a marker but does not touch the server.
- Offline marker artifacts may not exist on the server; a later online
  `fetch`/`add` is required to reconcile.
- Local dependency-source resolution is not automatic.

---

## 7. Server configuration reference

### 7.1 TOML

```toml
bind = "127.0.0.1"
port = 7878
data_dir = "./elastic-data"

# Optional:
# db_path = "./elastic-data/server.db"
# store_path = "./elastic-data/store"
# log_path = "./elastic-data/logs"

start_local_worker = true
worker_poll_ms = 100

[settings]
cache_limit_bytes = 10737418240
trash_enabled = true
trash_limit_bytes = 2147483648
trash_retention_secs = 604800
pin_enabled = true
default_build_profile = "release"
default_optimization = 3
# max_concurrent_actions = <logical CPU count>
log_limit_bytes = 16777216
log_keep_files = 3
download_policy = "all"
client_timeout_secs = 120
action_timeout_secs = 600
max_action_retries = 3
gc_interval_secs = 60
monitor_interval_secs = 30
alert_cache_percent = 90
# webhook_url = "https://hooks.example.com/elastic-build"
```

Relative paths resolve relative to the config file directory.

### 7.2 Runtime settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `cache_limit_bytes` | 10 GiB | live cache pressure limit |
| `trash_enabled` | true | move unreferenced artifacts to trash |
| `trash_limit_bytes` | 2 GiB | trash eviction limit |
| `trash_retention_secs` | 7 days | trash age limit |
| `pin_enabled` | true | pins protect from GC |
| `default_build_profile` | `release` | build profile when omitted |
| `default_optimization` | 3 | optimization when omitted (maximum) |
| `max_concurrent_actions` | logical CPUs | local worker concurrency |
| `log_limit_bytes` | 16 MiB | JSONL rotation threshold |
| `log_keep_files` | 3 | rotated log count |
| `download_policy` | `all` | `all` / `source_only` / `local_platform` |
| `client_timeout_secs` | 120 | remote heartbeat timeout |
| `action_timeout_secs` | 600 | default action timeout |
| `max_action_retries` | 3 | timeout/callback retry count |
| `gc_interval_secs` | 60 | scheduled GC; 0 disables |
| `monitor_interval_secs` | 30 | scheduled monitor; 0 disables |
| `alert_cache_percent` | 90 | cache alert threshold |
| `webhook_url` | none | alert webhook |

`cache_limit_bytes=0` means no pressure limit. `gc_interval_secs=0` disables
scheduled GC but manual GC still works. Runtime settings are persisted in
SQLite and override the initial config after first initialization.

`download_policy`:

- `all`: server may build any requested target.
- `source_only`: binary requests fail with `binary_disabled`.
- `local_platform`: binaries only for the server's OS/arch
  (compiler version is ignored for this policy).

### 7.3 Environment overrides

At config load:

- `ELASTIC_BIND`
- `ELASTIC_PORT`
- `ELASTIC_DATA_DIR`
- `ELASTIC_DB_PATH`
- `ELASTIC_STORE_PATH`
- `ELASTIC_LOG_PATH`
- `ELASTIC_CONFIG` (CLI)

These do not override persisted runtime settings.

### 7.4 CLI flags

```text
elastic-server [--config PATH]
               [--bind ADDR] [--port PORT]
               [--data-dir DIR] [--db-path PATH]
               [--store-path PATH] [--log-path PATH]
```

### 7.5 Data layout

```text
<data_dir>/
  server.db
  server.db-wal
  server.db-shm
  store/blobs/<first-2-hex>/<sha256>
  store/tmp/
  logs/server.log.jsonl
  logs/server.log.jsonl.1 ...
```

The DB currently has only small **additive migrations** (for example the
`profile` columns added to `artifacts`/`actions`). If you add a column, update
`Db::init_schema` with an idempotent `ALTER TABLE` guarded by a
`PRAGMA table_info` check, or explicitly document a data-directory reset.

---

## 8. HTTP API reference

### 8.1 Conventions

- JSON, field names `snake_case`.
- Timestamps are Unix milliseconds (`u64`).
- IDs:
  - client/action IDs: caller-provided or UUID strings
  - artifact IDs: 64-char SHA-256 hex
  - module checksums: 64-char SHA-256 hex
- Uploads are **raw bytes**, not multipart. Query parameters carry metadata.
- Download responses are `application/gzip` with:
  - `x-artifact-id`
  - `x-content-sha256` (blob checksum)
- Error shape:

```json
{
  "error": "human readable message",
  "code": "machine_code",
  "details": {}
}
```

Common codes: `bad_request`, `not_found`, `package_not_found`,
`package_version_conflict`, `module_checksum_conflict`, `missing_dependency`,
`package_source_missing`, `binary_disabled`, `binary_unavailable`,
`client_destroyed`, `client_unreachable`, `worker_mismatch`,
`action_not_running`, `artifact_protected`, `not_trashed`, `cache_miss`.
- Request body limit: 1 GiB.

### 8.2 Endpoint summary

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/` | web dashboard |
| GET | `/health` | health |
| GET | `/metrics` | Prometheus text |
| GET | `/api/v1/status` | server status |
| GET | `/api/v1/monitor` | status + alerts |
| POST | `/api/v1/monitor/check` | evaluate + send new alerts |
| GET/PATCH | `/api/v1/settings` | runtime settings |
| GET/POST | `/api/v1/clients` | list/register clients |
| GET/DELETE | `/api/v1/clients/{id}` | client detail/destroy |
| POST | `/api/v1/clients/{id}/heartbeat` | heartbeat |
| POST | `/api/v1/clients/{id}/scan` | reconcile markers |
| GET/POST | `/api/v1/clients/{id}/dependencies` | list/add deps |
| DELETE | `/api/v1/clients/{id}/dependencies/{name}/{version}` | remove dep |
| GET | `/api/v1/clients/{id}/locations` | client locations |
| GET/PUT | `/api/v1/packages` | list/publish packages |
| GET | `/api/v1/packages/{name}/{version}` | package info |
| GET | `/api/v1/modules/{checksum}/package` | package by checksum |
| GET | `/api/v1/packages/{name}/{version}/source` | download source archive |
| PUT | `/api/v1/packages/{name}/{version}/binaries` | upload prebuilt binary |
| POST | `/api/v1/packages/{name}/{version}/build` | ensure binary build |
| POST | `/api/v1/cache/lookup` | fine-grained lookup |
| PUT | `/api/v1/cache/entries` | store fine-grained entry |
| GET | `/api/v1/cache/entries/{id}` | cache entry metadata |
| GET | `/api/v1/artifacts` | list artifacts |
| GET | `/api/v1/artifacts/{id}` | artifact metadata |
| GET | `/api/v1/artifacts/{id}/detail` | reference graph detail |
| GET | `/api/v1/artifacts/{id}/download` | download blob |
| POST | `/api/v1/artifacts/{id}/refs` | add client ref |
| DELETE | `/api/v1/artifacts/{id}/refs/{client}` | remove client refs |
| POST | `/api/v1/artifacts/{id}/pin` | pin |
| DELETE | `/api/v1/artifacts/{id}/pin/{client}` | unpin |
| GET/PUT | `/api/v1/artifacts/{id}/locations` | list/report locations |
| POST | `/api/v1/artifacts/{id}/locations/validate` | validate local locations |
| DELETE | `/api/v1/artifacts/{id}/locations/{client}` | remove locations |
| POST | `/api/v1/leases` | create lease |
| DELETE | `/api/v1/leases/{lease_id}` | release lease |
| GET/POST | `/api/v1/actions` | list/submit actions |
| GET | `/api/v1/actions/{id}` | action info |
| POST | `/api/v1/actions/{id}/cancel` | cancel |
| GET/POST | `/api/v1/workers` | list/register remote workers |
| POST | `/api/v1/workers/{id}/heartbeat` | worker heartbeat |
| POST | `/api/v1/workers/{id}/lease` | claim action |
| PUT | `/api/v1/workers/{id}/actions/{action}/artifact` | upload output |
| POST | `/api/v1/workers/{id}/actions/{action}/complete` | complete |
| POST | `/api/v1/gc` | run GC |
| GET | `/api/v1/gc/runs` | GC history |
| GET | `/api/v1/trash` | list trash |
| POST | `/api/v1/trash/purge` | purge all eligible trash |
| POST | `/api/v1/trash/{id}/restore` | restore |
| DELETE | `/api/v1/trash/{id}` | purge one |
| GET | `/api/v1/events` | query events |
| GET | `/api/v1/logs` | alias for events |

### 8.3 Clients

Register:

```http
POST /api/v1/clients
Content-Type: application/json

{
  "client_id": "agent-a",
  "repo_path": "/absolute/repo",
  "mode": "native",
  "callback_url": null,
  "host_repo_path": null,
  "os": "macos",
  "arch": "aarch64",
  "compiler_version": "latest",
  "max_threads": 8
}
```

Validation:

- `client_id` non-empty.
- `repo_path` absolute.
- `remote` requires `callback_url` starting with `http://` or `https://`.
- `host_repo_path` must be absolute if provided.

Response: `ClientInfo` directly.

Heartbeat response: `ClientInfo`.

`GET /api/v1/clients/{id}`:

```json
{
  "client": { ... },
  "refs": [ ... ],
  "pins": [ ... ]
}
```

`POST /api/v1/clients/{id}/scan` response:

```json
{
  "client_id": "agent-a",
  "present": 2,
  "added": 1,
  "removed": 3,
  "markers": [ ... ]
}
```

Native/docker scan reads `<repo or host_repo_path>/.elastic/deps/*.json`.
Remote scan posts `{}` to `<callback_url>/scan`; failure detaches refs,
locations and leases while keeping pins.

Delete client:

```json
{
  "client_id": "agent-a",
  "detached_refs": 4,
  "removed_pins": 2,
  "trashed_artifacts": 3,
  "deleted_artifacts": 0
}
```

It removes refs, pins, leases, locations; marks status `destroyed`; runs GC.

Add dependency:

```http
POST /api/v1/clients/agent-a/dependencies
Content-Type: application/json

{
  "name": "demo",
  "version": "1.0.0",
  "profile": "release",
  "optimization": 3,
  "target": {"os":"macos","arch":"aarch64","compiler_version":"latest"},
  "pin": false,
  "fetch": "both"
}
```

`fetch`: `source`, `binary`, `both`. Response:

```json
{
  "dependency": {
    "name": "demo",
    "version": "1.0.0",
    "module_checksum": "...",
    "profile": "release",
    "optimization": 3,
    "target": { ... },
    "source": { ArtifactInfo },
    "binary": { ArtifactInfo } | null,
    "state": "ready|queued|source_only|failed",
    "action_id": "..." | null,
    "pinned": false
  },
  "actions": [ ActionInfo, ... ]
}
```

`GET .../dependencies` → `{"dependencies":[DependencyRefInfo,...]}`.

`DELETE .../dependencies/{name}/{version}` → `{"removed_refs":N,"name":...,"version":...}`.

### 8.4 Packages

Publish source:

```http
PUT /api/v1/packages?name=demo&version=1.0.0
Content-Type: application/octet-stream
<tar.gz bytes>
```

Response: `PackageInfo`.

Rules:

- Same `name@version` + same checksum → idempotent existing.
- Same version + different checksum → `409 package_version_conflict`.
- Same module checksum under different name/version → `409 module_checksum_conflict`.
- Manifest name/version must match query.
- Source-only package: no `build` section.

Prebuilt binary:

```http
PUT /api/v1/packages/demo/1.0.0/binaries?profile=release&optimization=3&os=macos&arch=aarch64&compiler_version=latest
Content-Type: application/octet-stream
<tar.gz bundle>
```

Requires the package source to exist first. Binary metadata includes content
checksum, profile, optimization, target and `prebuilt:true`.

Build endpoint:

```http
POST /api/v1/packages/demo/1.0.0/build?profile=release&optimization=3&os=macos&arch=aarch64&compiler_version=latest
```

Response: `BuildPackageResponse` with package, optional artifact/action, state,
deduplicated flag.

Downloads:

- `GET .../source` → source archive.
- `GET /api/v1/artifacts/{binary_id}/download` → binary bundle.
- `GET /api/v1/modules/{checksum}/package` → package lookup for remote workers.

### 8.5 Fine-grained cache

Store (query metadata + raw body):

```http
PUT /api/v1/cache/entries?unit=function&namespace=parse_args&hash=<compiler-key>&profile=release&optimization=3&rebuild_cost_ms=1000&client_id=agent-a
Content-Type: application/octet-stream
<bytes>
```

Optional query fields: `os`, `arch`, `compiler_version`. Omitted → local target.
`client_id` adds a cache reference.

Lookup:

```http
POST /api/v1/cache/lookup
Content-Type: application/json

{
  "unit": "function",
  "namespace": "parse_args",
  "hash": "<compiler-key>",
  "profile": "release",
  "optimization": 3,
  "target": {"os":"macos","arch":"aarch64","compiler_version":"latest"},
  "client_id": "agent-b",
  "lease_secs": 60
}
```

Hit:

```json
{"hit": true, "artifact": { ArtifactInfo }}
```

Miss: HTTP 404 with code `not_found` and details code `cache_miss`.
Units: `file`, `function`, `module_interface`, `generic_instance`,
`build_action`.

### 8.6 Artifacts

`GET /api/v1/artifacts/{id}` → `ArtifactInfo`:

```json
{
  "id": "...",
  "kind": "binary",
  "module_checksum": "...",
  "profile": "release",
  "optimization": 3,
  "target": {"os":"macos","arch":"aarch64","compiler_version":"latest"},
  "variant": "package-build",
  "size_bytes": 1234,
  "content_checksum": "<blob sha256>",
  "rebuild_cost_ms": 1000,
  "state": "live",
  "created_at": 0,
  "last_used_at": 0,
  "trashed_at": null,
  "peak_refs": 2,
  "metadata": {},
  "download_url": "/api/v1/artifacts/.../download"
}
```

`GET .../detail` adds refs, dependencies, dependents, pins, leases, locations,
deletable and retention reasons.

Add ref:

```http
POST /api/v1/artifacts/{id}/refs
{"client_id":"agent-a","purpose":"manual","dependency_name":null,"dependency_version":null}
```

Pin body: `{"client_id":"agent-a"}`. Pins only protect while
`settings.pin_enabled=true`.

Location report:

```http
PUT /api/v1/artifacts/{id}/locations
{
  "client_id": "agent-a",
  "locations": [
    {"path": "/repo/.elastic/cache/artifacts/<id>", "checksum": "<file checksum>"}
  ]
}
```

- For native/docker, server verifies path exists and checksum (file or module).
- Remote locations are trusted while the client is online and removed on
  destroy/timeout.
- `POST .../locations/validate` validates one artifact's locations.
- `GET .../locations` lists all (including invalid).
- `DELETE .../locations/{client}` removes them.

### 8.7 Leases

```http
POST /api/v1/leases
{"artifact_id":"...", "owner":"agent-a", "ttl_secs":300}
```

Response: `LeaseInfo` with `id`, `expires_at`.
`DELETE /api/v1/leases/{id}` releases.
Expired leases are removed at GC start.

### 8.8 Actions

Submit:

```http
POST /api/v1/actions
Content-Type: application/json

{
  "client_id": "agent-a",
  "command": "cc -O2 -c src/a.c -o out/a.o",
  "cwd": null,
  "env": {},
  "inputs": ["sha256:..."],
  "outputs": ["out/a.o"],
  "profile": "release",
  "optimization": 3,
  "target": {"os":"macos","arch":"aarch64","compiler_version":"latest"},
  "priority": 0,
  "threads": 4,
  "timeout_secs": 600,
  "callback_url": null,
  "module_checksum": null,
  "artifact_variant": "compile-a",
  "rebuild_cost_ms": 1000
}
```

Response:

```json
{"action": { ActionInfo }, "deduplicated": false}
```

- If the action key already succeeded and its result artifact is live, the
  existing action is returned with `deduplicated:true` (unless the artifact was
  purged).
- If an active action exists, it is returned.
- If `client_id` is provided, the result artifact gets a client ref
  (`purpose=action`), so generic action outputs survive GC.
- If `cwd` is omitted, the server process current directory is used. Package
  builds do not use this path; they always run in an extracted temp directory.
- Outputs are bundled after success; empty output list produces an empty bundle.
- Cancel returns the action; terminal actions cannot be changed by late workers.

List: `GET /api/v1/actions?status=running&limit=200` → `{"actions":[...]}`.

### 8.9 Remote worker protocol

1. Register:

```http
POST /api/v1/workers
{"worker_id":"w1","url":"http://worker:9000","os":"linux","arch":"x86_64","max_concurrency":8}
```

2. Heartbeat:

```http
POST /api/v1/workers/w1/heartbeat
```

3. Lease:

```http
POST /api/v1/workers/w1/lease
{}
```

Response `{"action": ActionInfo | null}`.

4. Execute. For package builds, fetch:
   - `GET /api/v1/modules/{module_checksum}/package`
   - download `package.source_artifact_id`
   - `GET /api/v1/artifacts/{action.artifact_id}/detail` for dependency bundle IDs
5. Upload output bundle:

```http
PUT /api/v1/workers/w1/actions/{action_id}/artifact
Content-Type: application/octet-stream
<tar.gz>
```

6. Complete:

```http
POST /api/v1/workers/w1/actions/{action_id}/complete
{"success":true,"error":null}
```

The server updates the artifact, reference graph, blocked dependents, events and
callbacks.

### 8.10 GC, trash, settings, monitoring

Run GC:

```http
POST /api/v1/gc
{"reason":"manual","dry_run":false}
```

Response `GcReport`:

```json
{
  "run_id": "...",
  "reason": "manual",
  "dry_run": false,
  "started_at": 0,
  "finished_at": 0,
  "trashed": 2,
  "deleted": 1,
  "restored": 0,
  "bytes_freed": 1234,
  "skipped_pinned": 0,
  "skipped_leased": 0,
  "cache_limit_bytes": 10737418240,
  "live_bytes_before": 0,
  "live_bytes_after": 0,
  "trash_bytes_after": 0,
  "notes": []
}
```

Trash:

- `GET /api/v1/trash` → `{"artifacts":[ArtifactInfo,...]}`
- `POST /api/v1/trash/{id}/restore`
- `DELETE /api/v1/trash/{id}`
- `POST /api/v1/trash/purge`

Settings PATCH accepts any subset of:

```json
{
  "cache_limit_bytes": 10737418240,
  "trash_enabled": true,
  "trash_limit_bytes": 2147483648,
  "trash_retention_secs": 604800,
  "pin_enabled": true,
  "default_build_profile": "release",
  "default_optimization": 3,
  "max_concurrent_actions": 8,
  "log_limit_bytes": 16777216,
  "log_keep_files": 3,
  "download_policy": "all",
  "client_timeout_secs": 120,
  "action_timeout_secs": 600,
  "max_action_retries": 3,
  "gc_interval_secs": 60,
  "monitor_interval_secs": 30,
  "alert_cache_percent": 90,
  "webhook_url": "https://..."
}
```

Monitoring:

- `GET /api/v1/status`
- `GET /api/v1/monitor` → `{generated_at,status,alerts}`
- `POST /api/v1/monitor/check` → same + delivers new webhook alerts
- `GET /metrics` Prometheus text
- `GET /api/v1/events?kind=action&since_id=0&limit=200`
- `GET /api/v1/logs` alias
- `GET /api/v1/gc/runs`

Alert codes: `cache_near_limit`, `trash_near_limit`, `queue_backlog`,
`actions_failed`, `clients_offline`, `pin_disabled`.

---

## 9. Reference graph and GC semantics

### 9.1 Retention checklist

An artifact is retained if **any** of these is true:

1. `client_refs` exists.
2. A live artifact depends on it through `artifact_deps`.
3. It is pinned and `pin_enabled`.
4. An unexpired lease exists, or an active action uses it.
5. At least one valid `artifact_locations` row exists.

Otherwise it is eligible.

### 9.2 Location validity

- Native/docker: server checks path existence; if a checksum was reported,
  compares it with `compute_file_checksum` (files) or
  `compute_module_checksum` (directories).
- Remote: server cannot read the path; it trusts the reported location while the
  client is online. Destroy/timeout removes locations.
- GC validates local locations before collecting.
- A changed/deleted file invalidates its location; re-report it after restoring.

### 9.3 GC order

1. Purge expired leases.
2. Validate local locations.
3. Orphan loop: collect artifacts with no retention reasons.
4. Cache pressure: if live bytes > `cache_limit_bytes`, remove unreferenced
   artifacts by retention score.
5. Trash age purge, then trash size eviction.
6. If trash disabled, existing trash is purged and new orphans delete
   immediately.
7. Record `gc_runs`, event log, metrics.

### 9.4 Retention score

Higher = more valuable:

```text
refs * 100000
+ peak_refs * 1000
+ min(rebuild_cost_ms / 50, 20000)
+ recency bonus (1h: 4000, 1d: 1000)
- size_mb penalty
```

Lowest eligible score is removed first when freeing space.

### 9.5 Package metadata cleanup

`purge_artifact` deletes a package row when the last artifact for its module
checksum is permanently purged. Consequences:

- trash keeps package metadata for restore;
- purge all trash removes both artifacts and package rows;
- after deletion the same `name@version` can be republished from source;
- re-adding a dependency requires source to be published again if it was
  purged.

### 9.6 Remote timeout behavior

- `remote` heartbeat timeout: remove refs, leases, locations; **keep pins**.
- local/docker repo path missing after timeout: same, **remove pins**.
- explicit destroy: remove refs, pins, leases, locations.
- remote scan failure: detach refs/locations/leases immediately, keep pins.

---

## 10. Concurrency and queue behavior

- SQLite WAL + r2d2 pool.
- `actions` is the durable queue.
- `claim_action` is a transaction:
  - selects `queued` by `priority DESC, created_at ASC`;
  - updates to `running` with worker ID.
- Partial unique index prevents duplicate active action keys.
- Local worker uses a `JoinSet`, claims until
  `tasks.len() >= max_concurrent_actions`.
- Default `max_concurrent_actions` = `std::thread::available_parallelism()`.
- Runtime updates are picked up on the next worker loop.
- Remote workers pull via `/lease`; server guarantees one action = one worker.
- Remote worker `max_concurrency` is registered but **not centrally enforced**;
  the remote worker must limit itself.
- Blocked actions become queued only after all action dependencies succeed.
- Failure/cancel propagates to blocked dependents.
- Timeouts requeue until `max_action_retries`, then fail.
- No CPU cgroup limits; `threads` is exposed as `ELASTIC_THREADS`.
- `start_local_worker=false` leaves actions for remote workers only.

Useful tests:

- `coordination.rs::identical_actions_are_deduplicated_into_one_build`
- `coordination.rs::queue_honors_max_parallel_builds`
- `coordination.rs::build_action_outputs_are_shared_and_reference_retained`
- `multi_repo_shared_builds.rs` (exactly-once across five repos)
- `random_repo_gc.rs` (random add/remove + GC)

---

## 11. Dashboard, logs, metrics

### Dashboard

`GET /` is a self-contained single-page app that calls the JSON API. It shows:

- status cards
- active alerts
- clients
- dependency add/remove forms
- cached artifacts + download links
- pin/unpin form
- build queue
- GC runs and trash
- settings form
- event log query

The dashboard is not a separate frontend build; no node toolchain is required.

### Logs

- SQLite `events` table for querying.
- `logs/server.log.jsonl` for operators.
- Rotation by `log_limit_bytes`, retaining `log_keep_files`.
- Handlers log clients, packages, dependencies, actions, workers, GC, pins,
  leases, locations, settings and server lifecycle.

### Metrics

Prometheus counters include:

```text
elastic_requests_total
elastic_cache_hits_total
elastic_cache_misses_total
elastic_actions_enqueued_total
elastic_actions_deduplicated_total
elastic_actions_completed_total
elastic_actions_failed_total
elastic_gc_runs_total
elastic_webhooks_sent_total
elastic_webhook_failures_total
```

Gauges: live/trash bytes, queue depth, clients online, live artifacts.

---

## 12. Testing guide

### Full suite

```bash
cargo fmt --all
cargo test --workspace --locked
```

Current expected result: **72 passed, 0 failed** (may grow as tests are added).
Tests use `tempfile`; no persistent `elastic-data` is written in the repo.

### Test inventory

`elastic-core` unit tests:

- checksum determinism/order independence/file names
- function/interface/generic/action keys
- archive round-trip, traversal rejection, ignored dirs
- manifest parsing
- GC scoring/eligibility
- CPU-default parallelism
- default release profile and max optimization

`elastic-client/tests/local.rs`:

- local build cache hit/miss
- target/optimization/profile independence
- offline marker writing
- marker round-trip
- config path resolution

`elastic-server/tests/basic.rs`:

- health/dashboard/settings/metrics
- client modes/validation/heartbeat
- package publish/imutability/checksum conflicts
- shared build once across many clients
- profile/optimization/target separation and release/debug cache isolation
- source-only packages
- dependency ordering
- missing dependency/cycle rejection
- client OS/arch/compiler defaults

`lifecycle.rs`:

- ref counting, trash restore/purge
- trash disabled
- pins and pin toggle
- remote timeout; pins retained on timeout; destroy releases pins
- marker scan and restore
- Docker host path scan
- client destroy refs/pins/leases
- prebuilt binaries and download policies
- artifact locations and checksum invalidation
- trash age expiry
- trashed binary reuse without rebuild

`coordination.rs`:

- cost-aware trash eviction
- leases
- fine-grained units sharing/retention
- action dedup
- queue serialization
- remote worker lease/upload/complete
- failed action retry
- log rotation/query
- webhook alerts
- action callbacks
- shared action output refs
- cancellation semantics

`persistence.rs`:

- clients/packages/settings survive restart

`remote_daemon.rs`:

- remote `/scan` and action callback via daemon

`remote_package.rs`:

- remote worker executes a package build from server context

`multi_repo_shared_builds.rs`:

- 5 repos, 6 shared crates + 5 apps
- 30 duplicate source uploads collapse to one source artifact per crate
- exactly 11 builds, 11 action keys, 11 binaries, 11 sources
- repeated fetch adds no actions
- app output consumes dependency output

`random_repo_gc.rs`:

- 5 repos, 6 crates, 6 apps, internal crate graph
- random add/remove churn with fixed seeds
- after every operation, live package set equals active dependency closure
- no live unreferenced artifact
- trash disabled deletes immediately, including package rows
- trash enabled purges at end and deletes everything
- trash restoration does not rebuild (ledger stays at 12 lines)

### Targeted tests

```bash
cargo test -p elastic-server --test random_repo_gc -- --test-threads=1 --nocapture
cargo test -p elastic-server --test multi_repo_shared_builds -- --test-threads=1 --nocapture
cargo test -p elastic-server --test coordination -- --test-threads=1
cargo test -p elastic-client --test local
```

### Docker test

A clean container run (Linux) using a named target volume:

```bash
docker run --rm \
  -v "$PWD":/workspace \
  -v elastic-build-target:/target \
  -v elastic-build-cargo-registry:/usr/local/cargo/registry \
  -w /workspace \
  -e CARGO_TARGET_DIR=/target \
  rust:latest \
  cargo test --workspace --locked
```

Tested with Docker 28.5.2, `linux/arm64`, 10 CPUs, Rust 1.100.1:
**72 passed, 0 failed**.

If Docker Desktop on macOS rejects a project under `~/Documents` with
`Operation not permitted`, copy the source to a Docker-shared temp directory
(exclude `target` and `.git`) and mount that path instead. Do not mount the host
`target/` into a Linux container; use `CARGO_TARGET_DIR` inside a volume.

### Writing new tests

- Use `crates/elastic-server/tests/common/mod.rs`:
  - `TestServer` starts an ephemeral server in a TempDir.
  - `TestServer::start_with(settings)` for custom settings.
  - `start_without_worker` for remote worker tests.
  - `make_package`, `BuildSpec`, `extract_artifact`.
- Register clients with unique IDs and use absolute temp repo paths.
- Never bind fixed ports; use `port = 0`.
- Use `/bin/sh`-compatible scripts (POSIX).
- Add a ledger file if asserting build counts.
- For GC tests, assert both live state and package/artifact rows when relevant.
- For trash tests, purge and verify metadata deletion.
- Run tests multiple times if they depend on concurrency.

---

## 13. Development guide for coding agents

### 13.1 Rules

- Keep server HTTP/DB code out of `elastic-core`.
- Keep API DTOs in `elastic-core::model`; client and tests use them.
- Use `ApiError` in server handlers/service; return `ApiErrorBody` shape.
- Use parameterized SQL; never interpolate user strings into SQL.
- Keep timestamps in milliseconds.
- Keep artifact/action keys deterministic and stable.
- If an action key changes intentionally, note that existing caches will miss.
- Do not add Windows-only paths or shell syntax.
- Do not edit `draft/building_system.md` unless the user asks.

### 13.2 Adding an endpoint checklist

1. Add DTOs to `elastic-core::model` if shared.
2. Add DB methods in `elastic-server::db`.
3. Add business logic in `service.rs`.
4. Add route/handler in `api.rs`.
5. Add a dashboard control only if it is a user-facing operation.
6. Add client method in `elastic-client::api` and/or `ElasticClient`.
7. Add integration test using `TestServer`.
8. Update `README.md`, `docs/architecture.md`, and this file if semantics change.
9. Run `cargo fmt` and full tests.

### 13.3 Adding a setting

1. Add field to `RuntimeSettings` with a default.
2. Add optional field to `SettingsPatch`.
3. Apply/validate in `AppState::patch_settings`.
4. Persist automatically through `runtime_settings` JSON.
5. Read it in the relevant background/worker code.
6. Add config example and docs.
7. Add a test if it affects GC, logging, queueing or timeouts.

Settings saved in SQLite override config after the first initialization. If you
change a default, existing databases keep the old persisted value. The
profile/optimization defaults are `release`/`3`; existing databases should be
updated with `PATCH /api/v1/settings` or a fresh data directory. Mention this in
docs or provide a migration.

### 13.4 Schema changes

There are no migrations. `CREATE TABLE IF NOT EXISTS` only handles new tables.
If you add a column:

- add idempotent migration logic in `Db::init_schema` (preferred), or
- explicitly document that the data directory must be recreated.

Prefer additive tables over changing core columns; tests use fresh databases.

### 13.5 GC changes

Any GC change needs tests for:

- live refs
- pins enabled/disabled
- active leases
- live dependents
- valid/invalid locations
- trash enabled/disabled
- trash age/limit
- package metadata cleanup after last artifact purge
- dry run behavior

Use `random_repo_gc.rs` as the end-to-end reference.

### 13.6 Client changes

- Preserve markers on failure; write only after success.
- `remove` must remove locations before refs so GC can collect promptly.
- `destroy` must clear markers and report destruction.
- Remote daemon must keep serving `/scan` and callback while heartbeating.
- Offline paths must never contact the server.

### 13.7 Definition of done

Required for code changes:

```bash
cargo fmt --all
cargo test --workspace --locked
```

Also:

- no warnings from `cargo check --workspace --all-targets` if practical
- new behavior has a test
- docs/config examples updated
- no persistent data written to the repo by tests
- macOS and Linux compatibility considered
- CI matrix remains valid

---

## 14. Troubleshooting

### Server fails to start

- Check bind/port conflicts.
- Check `data_dir`, `db_path`, `store_path`, `log_path` permissions.
- Check TOML parses: `cargo test -p elastic-server config::`.
- If schema changed, delete the data dir or add migration.

### `package_not_found` / `package_source_missing`

- Package version is not published, or its source artifact was purged.
- Republish source with `PUT /api/v1/packages?name=&version=` or client
  `add --source DIR`.
- If source was trashed, publish restores it; if purged, recreate the package.

### `package_version_conflict` / `module_checksum_conflict`

- Package versions are immutable.
- Bump the version; do not try to overwrite same `name@version`.
- Identical content cannot be registered under a second name/version.

### `missing_dependency`

- Publish dependency packages first (source at minimum).
- For offline/local tests, publish each crate source before adding the app.

### `binary_disabled` / `binary_unavailable`

- Server policy is `source_only` or `local_platform`.
- Patch `download_policy` or request the matching local target.

### Build fails or times out

- `GET /api/v1/actions/{id}` for error/stdout/stderr.
- `GET /api/v1/events?kind=action`.
- Check output paths, `/bin/sh` syntax, missing dependency outputs.
- Increase `action_timeout_secs` or per-action `timeout_secs`.
- Reaper requeues running actions after timeout; inspect `attempts`.

### Remote client never builds

- Ensure callback URL is reachable by the server.
- Run `elastic-client daemon`.
- Check heartbeat; server marks remote offline after `client_timeout_secs`.
- Pins survive timeout; destroy releases them.

### Cache miss despite same package

Check full artifact key:

- build profile (release vs debug)
- optimization
- OS/arch/compiler
- source module checksum (file names + contents)
- variant

Different target/opt are intentionally different artifacts.

### Disk not freed after removing deps

- With trash enabled, artifacts move to trash first.
- Purge/age/limit trash to free disk.
- Check `GET /api/v1/trash` and `POST /api/v1/trash/purge`.
- Locations can retain artifacts if local files still exist.

### Settings changed but behavior unchanged

- Runtime settings in SQLite override TOML after first start.
- Use `PATCH /api/v1/settings` or delete the data dir.
- Worker reads settings each loop; background intervals apply next cycle.

### Docker test cannot read mounted project

- Copy source to a Docker-shared temp dir, excluding `target`/`.git`.
- Use `CARGO_TARGET_DIR=/target` with a named volume.
- Do not use the macOS target dir in a Linux container.

---

## 15. Security and operational limits

- No authentication, authorization, rate limiting or TLS.
- Any API caller with build permissions can execute arbitrary shell commands as
  the server user. Deploy behind trusted network/auth/TLS.
- Package extraction rejects path traversal and links.
- Build commands are not sandboxed; no cgroups/CPU/memory limits.
- Single-node SQLite/WAL; not a distributed consensus system.
- Request body limit 1 GiB, buffered in memory.
- Only macOS/Linux.
- `max_concurrent_actions` limits local worker tasks, not remote workers.
- `threads` is advisory (`ELASTIC_THREADS`), not enforced by the server.
- Event DB growth is not automatically capped; log file rotation is.

---

## 16. Glossary

| Term | Meaning |
| --- | --- |
| Client | registered repo/agent identity |
| Repo | filesystem workspace scanned for markers |
| Package/Crate | named/versioned source + optional build |
| Module checksum | SHA-256 of file names + contents |
| Artifact key | deterministic cache identity |
| Artifact | source/binary/object/fine-grained cached result |
| Blob | content bytes in CAS store |
| Action | one build command and its metadata |
| Action key | deterministic dedup key |
| Target | OS + arch + compiler version |
| Ref | client reference retaining an artifact |
| Pin | explicit retention, per client |
| Lease | time-limited retention |
| Location | reverse map to on-disk client file |
| Trash | recoverable unreferenced artifacts |
| GC | orphan/cache/trash collection |
| Marker | `.elastic/deps/*.json` dependency report |
| Native | same-host client |
| Docker | local-container client with host path |
| Remote | off-host client with callback daemon |
| Worker | process executing build actions |

---

## 17. Agent quick reference card

```text
Build/test:
  cargo fmt --all
  cargo test --workspace --locked

Server:
  cargo run -p elastic-server -- --config elastic-server.toml
  dashboard: http://127.0.0.1:7878/
  health:    GET /health
  status:    GET /api/v1/status
  monitor:   GET /api/v1/monitor
  metrics:   GET /metrics

Client:
  register, heartbeat, add, remove, fetch, list, scan, destroy,
  pin, unpin, daemon, local-build, locations, report-location,
  validate-locations, status, gc, show-config
  add/fetch/local-build: --profile release|debug (default release), --opt 0..3 (default 3)

Critical cache identity:
  profile (release/debug) + optimization + target
  + unit/namespace/hash or module checksum
  + variant

Critical retention:
  client_refs
  OR live artifact_deps dependent
  OR pin (when pin_enabled)
  OR active lease/action
  OR valid artifact_location
  -> else trash/delete

Critical failure checks:
  GET /api/v1/actions?status=failed
  GET /api/v1/events?kind=action
  GET /api/v1/artifacts/{id}/detail
  GET /api/v1/gc/runs
  GET /api/v1/trash

Do not:
  - edit draft unless asked
  - use Windows paths
  - mount host target into Linux Docker
  - write to a production data dir from tests
  - assume package versions are mutable
```
