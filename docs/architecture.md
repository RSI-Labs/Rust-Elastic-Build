# Elastic Build 架构说明

![Elastic Build 架构总览](./architecture-overview.png)

> 设计目标：1000 个 Agent 共享一套构建基础设施。源码/二进制按内容寻址缓存，
> 同一构建只执行一次；缓存是否保留由引用图、Pin、Lease、磁盘和重建成本共同决定。
>
> 仅支持 macOS / Linux；Build Action 通过 `/bin/sh -c` 执行。
>
> 新构建默认 **release profile**、**optimization 3（最大）**；debug 和 release
> 使用不同的 artifact/cache key，source 仍然共享。

## 1. 全局组件

```text
                    ┌──────────────────────────────────────────────┐
                    │              Elastic Build Server            │
                    │                                              │
 Native / Docker ──▶│  HTTP API ──▶ Coordinator ──▶ Build Queue    │
 Remote + daemon ◀──│      │              │               │        │
        ▲           │      ▼              ▼               ▼        │
        │           │  Dashboard     Reference Graph   Worker Pool  │
        │           │  Metrics       + GC                │     │    │
        │           │      │              │              │     ▼    │
        │           │      └──────────────┴──────▶ SQLite / Blob    │
        │           │                              Store / Logs     │
        │           └──────────────────────────────────────────────┘
        │                                ▲
        └──── callback / scan ───────────┘
                                         │
                              Remote Workers (lease / upload)
```

- **Clients / Agents**：持有 repo、调用 HTTP API、维护本地缓存和
  `.elastic/deps/*.json` 依赖 marker。
- **HTTP API / Dashboard / Monitor**：外部入口、Web 管理、Prometheus 指标和告警。
- **Coordinator**：所有业务规则的集中层，负责注册、包发布、依赖解析、优化级别/
  平台选择、引用图更新、编译队列和回调。
- **Build Queue**：以 `action_key` 唯一去重；一个 key 同时最多只有一个
  `queued/blocked/running` action。
- **Worker Pool**：本地 worker + 远程 worker。远程 worker 主动 lease，执行完上传
  bundle，再 complete。本地默认并发取操作系统报告的全部逻辑 CPU threads
  （`std::thread::available_parallelism()`），可通过 `max_concurrent_actions` 覆盖。
- **Reference Graph + GC**：`client_refs`、`artifact_deps`、`pins`、`leases`、
  `artifact_locations` 共同决定 artifact 能否回收。
- **Storage**：SQLite WAL 保存元数据/引用图；Blob Store 保存 source/binary/
  object 的 `.tar.gz`；JSONL 审计日志按大小轮转。

## 2. 核心数据模型与引用图

```mermaid
flowchart LR
    Client[Client / Repo]
    Artifact[Artifact]
    Blob[(Blob Store)]
    Action[Build Action]
    Package[Package]

    Client -- client_refs --> Artifact
    Artifact -- artifact_deps --> Artifact
    Client -- pins --> Artifact
    Client -- leases --> Artifact
    Client -- artifact_locations --> Artifact
    Package -- source_artifact_id --> Artifact
    Action -- artifact_id --> Artifact
    Action -- action_deps --> Action
    Artifact -- blob_sha256 --> Blob

    classDef client fill:#eff6ff,stroke:#2563eb,color:#1e3a8a;
    classDef artifact fill:#fff7ed,stroke:#c2410c,color:#7c2d12;
    classDef storage fill:#fffbeb,stroke:#b45309,color:#78350f;
    classDef action fill:#f5f3ff,stroke:#6d28d9,color:#4c1d95;
    class Client client;
    class Artifact artifact;
    class Blob storage;
    class Action action;
```

Artifact 保留条件（任一成立即保留）：

1. 有 `client_refs`（某个 repo/client 仍引用）。
2. 有 live artifact 通过 `artifact_deps` 依赖它。
3. 有 Pin，且 Pin 功能开启。
4. 有未过期 Lease，或仍有 active build action。
5. 有有效 `artifact_locations`（本地文件仍存在且 checksum 未变化）。
6. 否则：进入 trash（若开启），或直接删除；trash 再按时间/大小/价值淘汰。

## 3. 一次依赖构建的完整流程

```mermaid
sequenceDiagram
    autonumber
    participant A as Agent A
    participant S as Server API / Coordinator
    participant Q as Build Queue
    participant W as Worker
    participant B as Blob Store
    participant DB as SQLite

    A->>S: register(client_id, repo, mode, os/arch/compiler)
    A->>S: PUT package source.tar.gz
    S->>S: 解压 + 校验 manifest
    S->>S: module checksum = hash(文件名 + 内容)
    S->>B: 保存 source blob
    S->>DB: packages + source artifact + refs

    A->>S: add dependency(name@version, profile, opt, target)
    S->>DB: 解析依赖图 / 记录 client_refs
    S->>S: artifact key = module + profile + opt + os/arch/compiler
    S->>Q: enqueue action_key（已存在则复用）
    Q-->>S: 已有 running/succeeded action 时直接共享

    W->>Q: lease next action
    W->>B: 下载 source + dependency bundles
    W->>W: /bin/sh -c build.command + ELASTIC_BUILD_PROFILE/OPT_LEVEL 等环境
    W->>B: 上传 output bundle
    W->>S: complete(success)
    S->>DB: artifact = live / result_artifact_id
    S-->>A: callback action.completed

    A->>S: download source/binary
    A->>A: 写入 local cache + marker
    A->>S: report artifact_locations
    Note over A,S: 另一个 Agent 使用相同 profile/opt/target 时命中同一 artifact_id，不再编译
```

## 4. GC 决策流程

```mermaid
flowchart TD
    Start([GC 开始]) --> Lease[清理过期 Lease]
    Lease --> Loc[验证本地 artifact_locations<br/>路径存在 + checksum 未变化]
    Loc --> Orphan{存在无引用 artifact?}
    Orphan -- 是 --> Guards{有 pin / lease /<br/>live dependent / valid location<br/>/ active action?}
    Guards -- 是 --> Keep[保留 / 跳过]
    Guards -- 否 --> Trash{trash_enabled?}
    Trash -- 是 --> Bin[移入 trash ... trashed_at]
    Trash -- 否 --> Delete[删除 artifact + 无引用 blob]
    Orphan -- 否 --> Pressure{cache > cache_limit?}
    Bin --> Pressure
    Delete --> Pressure
    Pressure -- 是 --> Cost[按 retention score 选择 victim<br/>refs / peak_refs / rebuild cost / recency / size]
    Cost --> Delete
    Pressure -- 否 --> TrashPolicy{trash 过期<br/>或 trash > limit?}
    TrashPolicy -- 是 --> Evict[按时间 / 最低价值淘汰 trash]
    TrashPolicy -- 否 --> Done([记录 gc_runs + events])
    Evict --> Done
    Keep --> Pressure
```

Retention score 的权重（从高到低）：

1. 当前 client references（最重要，避免删掉活跃依赖）。
2. 历史峰值引用次数 `peak_refs`。
3. 重建成本 `rebuild_cost_ms`（越贵越保留）。
4. 最近使用时间（1 小时内 / 1 天内加权）。
5. 大 artifact 轻微降权，让同等价值下优先释放更多空间。

## 5. 三种 Client 模式

| 模式 | 通信方式 | Server 如何检查 repo | 典型场景 |
| --- | --- | --- | --- |
| `native` | 同机 HTTP | 直接读取 repo 的 `.elastic/deps/*.json` | 本机 agent / CLI |
| `docker` | Docker network HTTP | 读取 `host_repo_path` | 本机容器内 agent |
| `remote` | HTTP + client daemon | 回调 `/scan`、`/callback` | 远程机器 / 远程 Docker |

远程 client 超过 `client_timeout_secs` 无心跳：

- 删除该 client 的 references、leases、locations。
- **保留 Pins**，因此显式 pin 的 artifact 不会被误删。
- 用户主动 destroy 时才移除 Pins，最后一个 pin 客户端消失后 artifact 可回收。

## 6. 细粒度缓存 Key

```text
artifact_key = unit
             + namespace
             + compiler key / content hash
             + build profile (release | debug)
             + optimization (0..3, default 3)
             + OS + CPU arch + compiler version
             + variant
SHA-256(artifact_key) -> deterministic artifact id
```

`unit` 支持：

| Unit | 用途 |
| --- | --- |
| `file` | 单文件编译结果 |
| `function` | 单函数增量编译结果 |
| `module_interface` | 模块公共接口检查/元数据 |
| `generic_instance` | 泛型单态化实例 |
| `build_action` | 任意 build action 输出 |

Package binary 的 key 使用 `module checksum + build profile + optimization + target`，所以：

- 同源码、同 profile、同 opt、同平台的多个 Agent 共享同一个 binary。
- 不同 profile、不同 opt 或不同 OS/arch/compiler 会生成新的 artifact，但 source 仍然共享。
- 默认 profile 是 `release`，默认 optimization 是 `3`（最大）。

## 7. 代码地图

| 路径 | 内容 |
| --- | --- |
| `crates/elastic-core/src/checksum.rs` | module/file/function/interface/generic/action checksum |
| `crates/elastic-core/src/cache.rs` | `BuildProfile`、`Target`、`CacheUnit`、`ArtifactKey` |
| `crates/elastic-core/src/archive.rs` | 确定性 source/bundle tar.gz，安全解压 |
| `crates/elastic-core/src/gc.rs` | retention score、victim 选择 |
| `crates/elastic-server/src/service.rs` | 注册/发布/依赖/action/cache/pin/lease/location/scan/delete |
| `crates/elastic-server/src/api.rs` | Axum REST + 下载 |
| `crates/elastic-server/src/db.rs` | SQLite schema、引用图、队列、事件 |
| `crates/elastic-server/src/gc.rs` | orphan/cache/trash GC |
| `crates/elastic-server/src/worker.rs` | 本地 worker、action 执行、超时重试 |
| `crates/elastic-server/src/dashboard.rs` | Web 管理界面 |
| `crates/elastic-client/src/client.rs` | 高层 client：add/fetch/remove/pin/offline |
| `crates/elastic-client/src/cache.rs` | 本地 content-addressed cache、本地编译 |
| `crates/elastic-client/src/marker.rs` | `.elastic/deps` marker |
| `crates/elastic-client/src/daemon.rs` | heartbeat + `/scan` + `/callback` |
| `crates/elastic-server/tests/` | API / 生命周期 / GC / worker / remote / 持久化测试 |

## 8. 设计取舍

- **单机优先**：SQLite WAL + 本地 Blob Store，不依赖外部数据库，适合一台开发机或
  build manager；1000 agents 通过 HTTP + 引用去重共享。
- **Pull-based workers**：本地/远程 worker 主动 lease，server 不需要维护双向调度连接。
- **确定性 key**：所有 cache key 只由 unit、源码 checksum、优化级别、平台、编译器
  和 variant 决定，因此跨 agent 稳定。
- **安全边界**：build command 以 server 用户身份执行；生产环境需要在前面加认证/TLS，
  并限制可执行命令。
