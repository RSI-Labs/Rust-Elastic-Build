# Rust Elastic Build

A reference-aware, shared build infrastructure for fleets of coding agents. One
server coordinates packages, build actions, binaries and caches; many native,
Docker or remote clients share the result and only compile each unit once.

The design follows `draft/building_system.md`: **1000 agents, one shared build
infrastructure**. Everything is implemented for **macOS and Linux** (build
actions are executed with `/bin/sh`).

![Elastic Build architecture](docs/architecture-overview.png)

See [`docs/architecture.md`](docs/architecture.md) for the full architecture
walkthrough (components, reference graph, build flow, GC decisions and client
modes). For AI/coding agents, start with [`AGENTS.md`](AGENTS.md): it contains
operating rules, API workflows, test recipes and extension checklists.

## Workspace

| Crate | Purpose |
| --- | --- |
| `crates/elastic-core` | Content checksums, fine-grained cache keys, module manifests, deterministic source/bundle archives, cost-aware GC scoring, shared API types. |
| `crates/elastic-server` | Axum HTTP server, SQLite (WAL + pool), content-addressed blob store, build coordinator, local/remote workers, reference graph, trash, pins, leases, GC, dashboard, logs and monitoring. |
| `crates/elastic-client` | CLI + library, local content-addressed cache, fully offline local builds, marker files, heartbeat/callback daemon. |

## Implemented requirements

### Headline capabilities

| Requirement | Implementation |
| --- | --- |
| Fine-grained incremental compiler | Independent cache entries for `file`, `function`, `module_interface`, `generic_instance` and `build_action` units. Each has its own deterministic key containing unit, namespace, compiler key, build profile, optimization level, OS, architecture and compiler version (`elastic-core::cache`, `/api/v1/cache/*`). |
| Global build coordinator | A partial unique index plus the coordinator deduplicates identical build actions across all clients. Concurrent requests wait for and share one execution (`actions_active_key`, `service::submit_action`, `ensure_package_binary`). |
| Reference-aware artifact storage | `client_refs`, `artifact_deps`, `pins`, `leases`, `action_deps` and a reverse map of on-disk `artifact_locations` form a persistent graph. `GET /api/v1/artifacts/{id}/detail` explains every retention reason and whether an artifact is deletable. |
| Cost-aware garbage collection | Orphan collection, cache-size pressure, trash retention, trash-size pressure, pin/lease/dependent protection and a retention score based on references, peak references, rebuild cost, recency and size (`elastic-core::gc`, `elastic-server::gc`). |
| 1000 agents / shared cache | One server + SQLite WAL + bounded worker pool; all clients fetch the same content-addressed blobs. Tests exercise concurrent shared builds and deduplication. |

### Numbered draft requirements

1. **Unified package management** — `packages` are published once and cached centrally; clients fetch source and binary archives into their local cache.
2. **Compile once, share everywhere** — package builds have deterministic action keys and artifact IDs; one build is shared by every client with the same build profile, optimization and platform.
3. **Reference-counted clients** — clients register first; add/remove operations update references. Unreferenced artifacts move to the trash or are deleted. Trash can be disabled, restored, aged out or evicted by value.
4. **Unique module checksum** — SHA-256 over sorted `(relative file name, contents)` pairs, excluding build directories (`.git`, `.elastic`, `target`, `node_modules`).
5. **Recursive dependency builds** — package manifests can declare dependencies. The server builds dependencies first, links artifact/reference edges, injects built dependency outputs through `ELASTIC_DEPS_DIR`, and collects the whole orphaned graph.
6. **Build profile and optimization** — every binary is keyed by `release`/`debug` profile and optimization 0–3. The defaults are **release** and **3 (maximum)**; source stays shared while profile/optimization produce independent binaries.
7. **Source-only or binary publication** — packages may be source-only, built by the server, or supplied as prebuilt binaries. Binaries carry build profile, optimization, content checksum, OS, architecture and compiler version. Policies: `all`, `source_only`, `local_platform`.
8. **Client deletion reporting** — dependency removal and client/repo destruction update the reference graph; orphaned modules are collected immediately.
9. **Orphan scanning** — GC scans the graph; native/Docker repositories are scanned through `.elastic/deps/*.json` markers. Remote clients expose the same data through their callback daemon. A reverse map of artifact file locations is validated on every GC: if every reported file is missing or its checksum changed, the old binary cache becomes collectable.
10. **Pin / unpin** — pins are recorded per `(artifact, client)`; GC honors them while the feature is enabled. Disabling pin protection makes pinned but unreferenced artifacts collectable.
11. **Client modes** — `native`, `docker` (with optional host repository path) and `remote` (mandatory callback URL). Remote heartbeat failures detach references, remove pins and collect artifacts.
12. **Database** — SQLite in WAL mode with a connection pool, busy timeout, indexed graph tables and persisted runtime settings.
13. **Request handling and compile queue** — add/remove/query/fetch APIs, one active action per action key, local + remote worker pools, action dependencies, timeouts, retries and HTTP completion callbacks.
14. **Web dashboard** — `/` shows status, clients, cached artifacts, dependency operations, build queue, GC/trash, settings, pins and logs, and triggers real API operations.
15. **Logging** — structured events in SQLite plus a rotating JSONL file; query via `/api/v1/events` and `/api/v1/logs`.
16. **Cache and log limits** — cache-size and trash-size limits trigger GC; log size and retained file count are configurable at runtime.
17. **Monitoring** — `/api/v1/monitor`, Prometheus `/metrics`, dynamic alerts and webhook notifications (deduplicated until an alert resolves).
18. **Server, local or hybrid clients** — clients can fetch everything from the server, build fully offline with `--offline --source DIR`, or use a local cache in front of the server. Local builds reuse cached outputs.
19. **Pin lifecycle** — client destruction automatically removes that client's pins; when the last pin is gone the artifact becomes collectable.

## Quick start

```bash
cargo build --workspace

# 1. Start the server
cp config/elastic-server.example.toml elastic-server.toml
cargo run -p elastic-server -- --config elastic-server.toml
# dashboard: http://127.0.0.1:7878/

# 2. Register a client (first registration needs --server)
cargo run -p elastic-client -- register \
  --server http://127.0.0.1:7878 \
  --client-id my-agent \
  --repo /absolute/path/to/repo \
  --mode native

# 3. Publish and add a package
cargo run -p elastic-client -- add demo@1.0.0 --source ./demo --opt 3 --profile release

# 4. Fetch into the local cache, list, remove
cargo run -p elastic-client -- fetch demo@1.0.0 --opt 3 --profile release
cargo run -p elastic-client -- list
cargo run -p elastic-client -- remove demo@1.0.0
```

### Remote clients

```bash
# On the remote machine: expose scan + completion callback endpoints
cargo run -p elastic-client -- daemon --port 8787

# Register with the callback URL the server can reach
cargo run -p elastic-client -- register \
  --server https://build.example.com \
  --client-id remote-agent \
  --repo /absolute/repo \
  --mode remote \
  --callback-url http://10.0.0.42:8787
```

If the server cannot reach the client before `client_timeout_secs`, its
references, pins and leases are removed and its artifacts are collected.

### Fully local / offline builds

```bash
cargo run -p elastic-client -- local-build --source ./demo --opt 3 --profile release
cargo run -p elastic-client -- add demo@1.0.0 --offline --source ./demo --opt 3 --profile release
```

`--offline` never contacts the server; outputs are stored in
`<repo>/.elastic/cache/artifacts` and a dependency marker is written.

### Reverse-map file locations

Clients can tell the server where an artifact is materialized on disk. The
high-level client reports its downloaded cache files automatically and removes
those locations on dependency removal or client destruction:

```bash
cargo run -p elastic-client -- report-location <artifact-id> /repo/.elastic/cache/<artifact-id> --checksum <sha256>
cargo run -p elastic-client -- locations <artifact-id>
cargo run -p elastic-client -- validate-locations <artifact-id>
```

For native/Docker clients the server re-checks existence and checksum during GC.
Any still-valid location keeps the artifact alive; once every location is
deleted or updated, the old binary cache can be collected. Remote locations are
trusted while the client is online and are removed when it is destroyed or times
out.

### Fine-grained cache API

```bash
# Store a function-level object
curl -X PUT 'http://127.0.0.1:7878/api/v1/cache/entries?unit=function&namespace=parse_args&hash=<compiler-key>&profile=release&optimization=3' \
  --data-binary @function.o

# Look it up from another agent
curl -X POST http://127.0.0.1:7878/api/v1/cache/lookup \
  -H 'content-type: application/json' \
  -d '{"unit":"function","namespace":"parse_args","hash":"<compiler-key>","profile":"release","optimization":3,"client_id":"another-agent"}'
```

Available units: `file`, `function`, `module_interface`, `generic_instance`,
`build_action`. A miss is a normal `404`; a hit has a download URL and content
checksum.

## Package format

A package is a directory uploaded as a deterministic `.tar.gz`:

```toml
# elastic.toml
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

The server extracts the archive, computes the module checksum, stores the source
blob and runs `build.command` inside the extracted tree with:

- `ELASTIC_BUILD_PROFILE` (`release` or `debug`)
- `ELASTIC_OPT_LEVEL`
- `ELASTIC_TARGET_OS`, `ELASTIC_TARGET_ARCH`, `ELASTIC_COMPILER_VERSION`
- `ELASTIC_PACKAGE_DIR`, `ELASTIC_ACTION_ID`, `ELASTIC_THREADS` (when set)
- `ELASTIC_DEPS_DIR` and `ELASTIC_DEP_<NAME>_DIR` for dependency outputs

Declared outputs are bundled into a content-addressed binary artifact.

## HTTP API summary

| Area | Endpoints |
| --- | --- |
| Clients | `GET/POST /api/v1/clients`, `GET/DELETE /api/v1/clients/{id}`, `POST .../heartbeat`, `POST .../scan`, `GET/POST .../dependencies`, `DELETE .../dependencies/{name}/{version}` |
| Packages | `GET/PUT /api/v1/packages`, `GET /api/v1/packages/{name}/{version}`, `GET /api/v1/modules/{checksum}/package`, `GET .../source`, `PUT .../binaries`, `POST .../build` |
| Fine-grained cache | `POST /api/v1/cache/lookup`, `PUT /api/v1/cache/entries`, `GET /api/v1/cache/entries/{id}` |
| Artifacts | `GET /api/v1/artifacts[/{id}]`, `.../detail`, `.../download`, `.../refs`, `.../pin`, `GET/PUT .../locations`, `.../locations/validate`; `GET /api/v1/clients/{id}/locations` |
| Actions | `GET/POST /api/v1/actions`, `GET .../{id}`, `POST .../{id}/cancel` |
| Workers | `GET/POST /api/v1/workers`, `POST .../{id}/lease`, `PUT .../actions/{id}/artifact`, `POST .../actions/{id}/complete` |
| GC / trash | `POST /api/v1/gc`, `GET /api/v1/gc/runs`, `GET /api/v1/trash`, `POST .../restore`, `DELETE .../{id}`, `POST /api/v1/trash/purge` |
| Operations | `GET /api/v1/status`, `GET /api/v1/monitor`, `POST /api/v1/monitor/check`, `GET/PATCH /api/v1/settings`, `GET /api/v1/events`, `/metrics`, `/health` |

## Garbage collection

1. Expired leases are removed.
2. Artifacts with no client references, live dependents, pins or leases are
   collected. Dependents are processed iteratively so transitive dependency
   graphs are collected together.
3. If live cache exceeds `cache_limit_bytes`, unreferenced artifacts are removed
   in increasing retention-score order.
4. Trash entries older than `trash_retention_secs` are purged, then the trash bin
   is evicted down to `trash_limit_bytes`, cheapest/lowest-reuse first.
5. Pins, active leases and live dependents always win while the feature is
   enabled. A dry run (`{"dry_run":true}`) reports what would be collected
   without mutating data.

Retention score increases with client references, historical peak references,
rebuild cost and recency; very large artifacts receive a small penalty so that
collection frees space efficiently.

## Tests

```bash
cargo test --workspace
```

Coverage includes: all fine-grained cache units, checksum determinism, archive
safety, deduplicated/concurrent builds, five-repo overlapping crate/package
build-once verification, randomized multi-repo add/remove churn and
reference-aware deletion, release/debug profile isolation, profile/optimization/platform separation,
prebuilt binaries and download policies, dependency ordering, cycle/missing
dependency errors, reference counting, trash restore/purge, disabled trash,
pin lifecycle, remote timeout detachment, marker scanning, cost-aware eviction,
leases, reverse-map file locations and checksum invalidation, action dedup and
queue serialization, remote workers and package execution, callbacks, webhook
alerts, log rotation, persistence across restart, dashboard/status and the
high-level client offline/online flows.

## Operational notes

- Build actions execute shell commands **as the server user**. Treat the server
  as trusted infrastructure and put authentication/TLS in front of it for
  untrusted networks.
- Only macOS and Linux are supported. Build execution uses `/bin/sh`.
- `max_concurrent_actions` defaults to every logical CPU thread reported by the
  operating system (`std::thread::available_parallelism()`), so a fresh server
  uses the machine's full parallel build capacity. Override it in `[settings]`
  or via `PATCH /api/v1/settings`; existing persisted settings keep their value.
- New builds default to **release** and **maximum optimization (3)**. Use
  `--profile debug` or `"profile":"debug"` to create a separate debug artifact,
  and `--opt 0..3` to select a different optimization level.
- Existing databases keep their persisted runtime settings. After upgrading,
  set `default_build_profile=release` and `default_optimization=3` through
  `PATCH /api/v1/settings` (or start with a fresh data directory).
- Relative paths in the server TOML are resolved relative to the config file.
- Runtime settings edited in the dashboard are persisted in SQLite and override
  the initial config values after the first start.
