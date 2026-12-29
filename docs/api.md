# roddare 集群管理 API（v1）

这份文档是编程接口的契约：命令行和官方 Rust SDK（`crates/roddare-sdk`）都只调用这里的端点。任何语言都可以直接按本文档调用。

## 地址

| 调用方 | 地址 |
|---|---|
| 集群内 **Service** | `http://coordinator.roddare:7777`（保留名 `coordinator`，裸 `coordinator` 也解析） |
| 集群外（CLI / 脚本 / 网页） | Coordinator 的 `--listen` 地址，默认 `http://127.0.0.1:7777` |

- `coordinator` 是保留名，不能用来声明 **Service**。
- Coordinator 始终在本机 bridge gateway `10.<subnet_index>.0.1:7777` 提供内部明文 HTTP 监听，不受 `--listen` 影响。
- 外部监听默认明文 HTTP；operator 可用 `--tls-cert`（完整证书链，叶子证书在前）与 `--tls-key` 开启 TLS（此时用 `https://`）。客户端用 `--coordinator-cert` 或 SDK 的 `certificate_pem` 提供签发它的 CA 证书；`roddare init` 开启 TLS 时也要用它让本机 Keeper 验证连接。
- 外部监听写 `0.0.0.0:7777` 时，会绑定 loopback 和本机 LAN 地址，不占用 bridge gateway。

## 认证

- **集群内**请求（源 IP 在任一 Machine 的 `10.<index>.0.0/24` 子网内，或等于已加入 Machine 的 LAN 地址）不需要凭据。
- 其他所有请求必须带 **Access key**：

```
Authorization: Bearer <access-key>
```

- Access key 全权、可单独吊销。`roddare init` 会创建名为 `default` 的初始 key 并只打印一次；之后用 `roddare key create/ls/revoke` 管理。
- **Event** 与归因暂不在本版本范围（PRD 0003）。

## 错误格式

非 2xx 响应返回：

```json
{ "error": "human readable message" }
```

常见状态码：`400` 请求不合法，`401` 缺少或无效 Access key，`404` 对象不存在，`409` 冲突（重名、端口占用等），`500` 服务端错误。

## 端点

### 加入与心跳（Keeper → Coordinator）

#### `POST /api/v1/join`

```json
{
  "name": "m2",
  "labels": { "os": "linux", "arch": "x86_64" },
  "lan_ipv4": "192.168.139.108",
  "lan_ipv6": "fd12:3456::108"
}
```

成功返回 `200`，无响应体。`lan_ipv4`（IPv4）和 `lan_ipv6`（可选，IPv6）记录后，该 Machine 的心跳被视为集群内请求。首次加入必须带 Access key。loopback 和 link-local 地址不算 LAN 地址，会被忽略。

#### `POST /api/v1/machines/{name}/heartbeat`

```json
{
  "labels": { "os": "linux", "arch": "x86_64" },
  "instances": [
    { "service": "web", "phase": "running", "restart_count": 0, "last_exit_code": null, "ipv4": "10.1.0.2", "ipv6": "fe00:1::2" }
  ],
  "deleted_volumes": [],
  "lan_ipv4": "192.168.139.108",
  "lan_ipv6": "fd12:3456::108"
}
```

返回 `200`：

```json
{
  "services": [ /* ServiceSpec[]，分配给本 Machine 的全部 Service */ ],
  "dns_entries": [
    { "name": "web", "ipv4": "10.1.0.2", "ipv6": "fe00:1::2" },
    { "name": "coordinator", "ipv4": "10.1.0.1", "ipv6": "fe00:1::1" }
  ],
  "subnet_index": 2,
  "peers": [ { "subnet_index": 1, "lan_ipv4": "192.168.139.99", "lan_ipv6": "fd12:3456::99" } ],
  "volumes": ["data"],
  "removed_volumes": ["old-data"]
}
```

`removed_volumes` 是状态为 `deleting` 的 Volume，即 operator 已删除、但本 Machine 尚未确认删掉数据的：Keeper 只删除这里列出的 Volume 的数据，并在之后的心跳里用 `deleted_volumes` 确认；确认前每次心跳都会重复下发。既不在 `volumes` 也不在 `removed_volumes` 里的目录，Keeper 保留不动并告警。

`dns_entries` 每次全量下发；`coordinator` 条目指向 Coordinator 所在 Machine 的 bridge gateway。

#### `POST /api/v1/machines/{name}/stream`

Keeper 打开的长连接双向流：请求体和响应体都是按行分隔的 JSON（NDJSON），请求体向上传 Keeper 消息（如 `exec` 输出、退出码），响应体向下传 Coordinator 命令（如 `exec` 启动、stdin、取消）。流断开后 Keeper 自动重连。

### Machines

#### `GET /api/v1/machines`

返回 `MachineView[]`：

```json
[
  {
    "name": "m1",
    "labels": { "os": "linux", "arch": "x86_64" },
    "heartbeat_age_secs": 2,
    "stale": false,
    "services": ["web"],
    "subnet_index": 1,
    "lan_ipv4": "192.168.139.99",
    "lan_ipv6": "fd12:3456::99"
  }
]
```

#### `POST /api/v1/machines/{name}/labels`

```json
{ "add": { "gpu": "true" }, "remove": ["old"] }
```

成功返回 `200`，无响应体。`os`、`arch` 是探测标签，不能手工设置。

### Services

#### `GET /api/v1/services`

返回 `ServiceView[]`。

#### `GET /api/v1/services/{name}`

返回一个 `ServiceView`；不存在返回 `404`。

#### `POST /api/v1/services`

请求体为 `ServiceSpec`，成功返回 `201` 和 `ServiceView`。声明不合法返回 `400`；重名（DNS 名称不区分大小写，所以仅大小写不同也算重名）返回 `409`；固定到某台 Machine（`on` 或 Volume）而它声明的 Machine port 在那台 Machine 上已被占用，也返回 `409`，Coordinator 自己监听的端口同样算占用。

#### `PUT /api/v1/services/{name}`

请求体为 `ServiceSpec`（`name` 必须与路径一致），成功返回 `200` 和 `ServiceView`；不存在返回 `404`，其余同创建。

#### `DELETE /api/v1/services/{name}`

成功返回 `204`，无响应体；不存在返回 `404`。

返回时 Instance 可能还在运行：它先收到停止信号，10 秒后仍未退出才会被强制结束。

#### `GET /api/v1/services/{name}/logs?previous=true|false&tail=N`

返回该 Service 的 Instance 输出的日志（stdout 和 stderr 合并，`Content-Type: text/plain`）。日志由运行它的 Machine 上的 Keeper 保存，每个 Instance 上限 1 MiB（保留最新的字节）。

- `previous=true` 读取上一个 Instance 的日志（例如崩溃并重启前的输出）；默认读取当前 Instance。
- `tail=N` 只返回最后 N 行。

Service 不存在返回 `404`；尚未分配到 Machine 返回 `409`。

#### `POST /api/v1/services/{name}/exec`

在 Service 的 Instance 中一次性运行一条非交互式命令（不转发 stdin），等待命令结束并返回退出码与捕获的输出：

```json
{ "command": ["magpie", "gateway-key", "add", "Laptop"] }
```

成功返回 `200`：

```json
{ "exit_code": 0, "stdout": "...", "stderr": "..." }
```

命令本身返回非零退出码仍然是 `200`；Service 不存在返回 `404`，尚未分配到 Machine 返回 `409`。

#### `POST /api/v1/services/{name}/exec/stream?tty=true|false`

交互式 / 流式 `exec`：请求体第一行是 JSON `{ "command": [...] }`，之后的所有字节是命令的 stdin；响应体是 NDJSON，每条消息为 `{ "type": "started" }`、`{ "type": "stdout", "data": "<base64>" }`、`{ "type": "stderr", "data": "<base64>" }`、`{ "type": "finished", "exit_code": 0 }` 或 `{ "type": "error", "message": "..." }`。CLI 用 `-i` / `-t`（可组合为 `-it`）使用此路径。

`ServiceSpec`：

```json
{
  "name": "web",
  "image": "nginx:latest",
  "command": ["nginx", "-g", "daemon off;"],
  "env": { "A": "1", "DYNU_API_KEY": { "secret": "dynu-api-key" } },
  "user": "1000",
  "on": "m1",
  "constraints": [ { "key": "gpu", "value": "true" } ],
  "ports": [ { "port": 8080, "protocol": "tcp", "bind": "any" } ],
  "mounts": [ { "volume": "data", "path": "/data" } ],
  "files": [
    { "path": "/etc/app/config.yaml", "content": "listen: 8080\n" },
    { "path": "/certs/hy.pem", "secret": "hy-cert" }
  ],
  "devices": [ "/dev/video0", "/dev/video1" ],
  "cap_add": [ "SYS_ADMIN", "CAP_NET_ADMIN" ],
  "shm_size": "2g",
  "ulimits": { "memlock": -1, "nofile": 65536 }
}
```

除 `name`、`image` 外都可省略。`ports[].protocol` 为 `tcp`（默认）或 `udp`；`ports[].bind` 为 `any`（默认）或 `loopback`。

`name` 最多 56 个字符。

`mounts[].path` 必须是绝对路径，不含空段（`//`）、`.` 或 `..`，末尾可以带一个 `/`；不得与 roddare 自己挂载的路径（见下文 `files`）重合或互为父子。Volume 按声明顺序挂载，后面的不得与前面的路径相同，也不得是它的上级目录，否则会遮住前面的 Volume。

变量名不能为空，也不能含 `=` 或 NUL；值不能含 NUL。`env` 的值是普通字符串（字面量）或 `{ "secret": "名称" }`（引用一个 **Secret**）。引用在 Coordinator 下发给 Keeper 时解析为当前值；`service ls/show` 和 API 返回的仍是引用，不会出现 Secret 的值。引用不存在的 Secret 时，Service 保持等待并显示原因，直到 Secret 被创建。

`files` 是 **Declared File**（PRD 0006）：每个文件用 `content`（内联内容）或 `secret`（引用一个 **Secret**）二选一提供内容，两者必须且只能写一个；随 **Desired state** 一起导出，以只读方式挂进 Instance 的绝对路径；内容或所引用 Secret 的值变化即重启 Instance。`service ls/show`、API 和导出只出现 Secret 引用，不出现值；来自 Secret 的文件只有 Instance 的运行用户可读。引用不存在的 Secret 时，Service 保持等待并显示原因，创建后自动启动。每个文件（含来自 Secret 的内容）上限 65536 字节；Secret 的值可在 Service 声明后写入或替换，因此声明 Service 与写入/替换 Secret 时都会检查上限。路径必须绝对、不以 `/` 结尾、不含空段（`//`）、`.` 或 `..`，不得与自身、另一个 Declared File 或某个 Volume 的挂载路径重合或互为父子，也不得落在 roddare 自己挂载的 `/proc`、`/dev`、`/sys`、`/etc/hosts`、`/etc/resolv.conf` 上。Declared File 不会把 Service 固定到某台 Machine。

`devices` 是主机上的设备节点路径列表，以读写方式在 Instance 内的**同一路径**挂载，不处理路径映射或权限后缀。每项必须以 `/dev/` 开头，不含空段（`//`）、`.`、`..` 或 NUL，且同一路径不能声明两次。Keeper 在启动 Instance 前确认节点存在、解析符号链接（如 `/dev/v4l/by-id/...`），并要求它是字符设备或块设备；缺失或类型不对时启动失败，原因显示在 Service 状态中。命令行对应可重复的 `--device`。

`cap_add` 在 roddare 的默认容器能力之外为 Instance 增加 Linux capability，例如 `SYS_ADMIN`、`NET_ADMIN`；带不带 `CAP_` 前缀均可，大小写不敏感。命令行对应可重复的 `--cap-add`。

`shm_size` 设置 Instance 的 `/dev/shm` tmpfs 大小，省略时为 64MB；支持 `k`/`m`/`g`（按 1024 进制，可带 `b` 后缀）或直接的字节数，必须大于 0。命令行对应 `--shm-size`。

`ulimits` 以 Linux 常用名（如 `memlock`、`nofile`，也接受 `RLIMIT_` 形式）声明资源限制，soft 与 hard 设为同一个值；值为 `-1` 表示不限，其余必须为非负数。默认保留 `nofile=65536`，声明同名项时覆盖它。命令行对应可重复的 `--ulimit NAME=VALUE`。

`ServiceView` 在 `ServiceSpec` 字段之外增加：

```json
{
  "machine": "m1",
  "state": { "kind": "running" },
  "restarts": 0,
  "last_exit_reason": null
}
```

`last_exit_reason` 是最近一次退出的 Instance 的可读原因（例如 `exited with code 42` 或 `killed by signal 9 (SIGKILL)`，未知时为 `null`），即使 Instance 已重启并正在运行也保留，用于在 `service show` 中解释重启原因。修改 Service 后新 image 拉取失败时，旧 Instance 继续运行，`state` 仍是 `running`，失败原因也写在这里。

`state.kind` 取值：`waiting`（附 `reason`）、`unknown`（所在 Machine 超过 10 秒没有心跳，Instance 的状况无从得知，它可能仍在运行）、`starting`、`pulling`、`running`、`restarting`（附可读的 `last_exit_reason`：上次退出的原因，或 Instance 无法创建的原因，例如 image 拉取失败）。

### Forwarding

**Forwarding** 是 Service 请求把它的某个 Machine port 直接转给另一个 Service 的 Instance，不再经过自己的进程。它是可选的优化：集群没有应用（或还不支持）时，Service 仍可照常通过自己的 Instance 工作。它不是声明文件的一部分，由 Service 在运行时提交，随 Desired state 保存，Service 删除或端口从声明中去掉时自动清理；目标 Service 暂时不存在时计划保留，该端口回落到 Service 自己的 Instance。

请求体是一份完整的计划，替换该 Service 之前的计划；计划里没提到的 Machine port 回到 Service 自己的 Instance：

```json
{
  "forwards": [
    { "port": 15432, "protocol": "tcp", "to_service": "db", "to_port": 5432 }
  ]
}
```

- `port` 必须是该 Service 已声明的 Machine port；`protocol` 默认 `tcp`，须与声明的协议一致。转发继承该 Machine port 的 `bind`。
- `to_service` 必须存在，`to_port` 为 1–65535。
- 目标 Service 没有运行或暂时不存在（DNS 中没有地址）时，该端口继续由 Service 自己的 Instance 处理，目标恢复后自动重新生效。
- 同一 `(protocol, port)` 不能出现两次。

#### `PUT /api/v1/forwarding`

由集群内 Service 的 Instance 调用，不需要 Access key：Coordinator 按请求来源 IP 识别是哪个 Service。成功返回 `204`。

#### `DELETE /api/v1/forwarding`

撤回调用方 Service 的转发计划，成功返回 `204`。

#### `PUT /api/v1/services/{name}/forwarding`

与上面相同，但由已认证的外部调用方指定 Service 名称；成功返回 `204`。

#### `DELETE /api/v1/services/{name}/forwarding`

撤回指定 Service 的转发计划，成功返回 `204`。

### Volumes

#### `GET /api/v1/volumes`

返回 `VolumeView[]`：

```json
[ { "name": "data", "machine": "m1", "users": ["web"], "state": "active" } ]
```

`state` 为 `active`，或在删除后、数据还没删完时为 `deleting`。

#### `POST /api/v1/volumes`

```json
{ "name": "data", "machine": "m1" }
```

成功返回 `201` 和 `VolumeView`。

#### `DELETE /api/v1/volumes/{name}`

成功返回 `204`；仍被 Service 挂载时返回 `409`。Volume 随即变为 `deleting`，数据由所在 Machine 的 Keeper 在之后的心跳中删除，确认后 Volume 才从列表中消失。在那之前名字仍被占用：重新声明同名 Volume（无论在哪台 Machine 上）或挂载它都返回 `409`。

### Secrets

**Secret** 是独立于 Service 声明的命名敏感值，只能写入/替换，任何端点都不返回它的值（只返回名称）。

#### `GET /api/v1/secrets`

返回 `SecretView[]`，按名称列出 Secret 及引用它的 Service：

```json
[ { "name": "dynu-api-key", "users": ["gateway"] } ]
```

没有 Service 引用时 `users` 省略。

#### `GET /api/v1/secrets/{name}`

返回一个 `SecretView`；不存在返回 `404`。

#### `POST /api/v1/secrets`

```json
{ "name": "dynu-api-key", "value": "…" }
```

成功返回 `201` 和 `SecretView`；重名返回 `409`。

#### `PUT /api/v1/secrets/{name}`

```json
{ "value": "新值" }
```

成功返回 `200` 和 `SecretView`（body 里的 `name` 可省略，若提供必须与路径一致）。替换值后，引用它的 Service 会在下一次心跳被 Keeper 重启。

#### `DELETE /api/v1/secrets/{name}`

成功返回 `204`；引用它的 Service 保持声明并等待，直到同名 Secret 再次创建。

Secret 的值由 Coordinator 保存在 Desired state 文件中，以便下发给 Keeper；**导出 Desired state 时不带值**（只保留 Service 里的引用，重建集群时由 operator 重新提交值）。

### 声明文件（Declaration files）

**Declaration file** 是一个 YAML 文件，可声明任意多个 **Service** 和 **Volume**：每份文档一个对象，自带 `kind`（`service` / `volume`）和 `name`。JSON 是合法的 YAML，所以同样接受。文档顺序无关，空文档被跳过。不认识的字段（例如把 `mounts` 写成 `mount`）会让整个文件被拒绝，返回 `400` 并指出字段名。

```yaml
kind: volume
name: data
machine: m1
---
kind: service
name: web
image: nginx:alpine
mounts:
  - volume: data
    path: /data
ports:
  - port: 8080
```

集群不保存“这份文件声明了什么”：没有分组对象、没有归属、没有 last-applied 记录（ADR 0011）。

#### `POST /api/v1/apply`

请求体是声明文件。创建新的对象、替换文件里声明的已有对象，**不删除任何东西**；文件里没有的对象不受影响；文件里某个对象没写的字段从 Desired state 中消失（声明是完整的）。Volume 先于 Service 生效，所以同一个文件里的 Service 可以挂载同文件声明的 Volume。整个文件要么全部生效，要么一样都不变；被拒绝时错误信息指出是哪个对象、为什么。已存在的 Volume 不能改到另一台 Machine（数据不会移动），这样的文件返回 `409`；要换 Machine，先删除该 Volume，等它从 `volume ls` 中消失再声明。

成功返回 `200` 和 `DeclarationDiff`，按 `kind/name` 列出新增和变更：

```json
{ "add": ["service/web", "volume/data"], "change": [] }
```

带 `?dry_run=true` 时只预览、不改 Desired state，返回同样的结构。

#### `POST /api/v1/delete`

请求体是声明文件。删除文件里写着的对象，整体生效：先 **Service** 后 **Volume**。集群里已经没有的名字被忽略；**Volume** 仍被文件外的 **Service** 挂载时返回 `409` 并列出使用者，一个都不删。成功返回 `204`。

#### `GET /api/v1/desired-state`

返回整个 Desired state，格式就是声明文件本身（`Content-Type: application/yaml`），可直接 `apply` 到空集群重建。**Secret** 只以 **Service** 里的引用出现：没有 Secret 文档，也没有任何 Secret 值（ADR 0010）。

### Access keys

#### `GET /api/v1/keys`

返回 `AccessKeyView[]`：

```json
[ { "name": "default" }, { "name": "laptop" } ]
```

#### `POST /api/v1/keys`

```json
{ "name": "laptop" }
```

成功返回 `201`，**明文 key 只在这里返回一次**：

```json
{ "name": "laptop", "key": "3f2a…" }
```

重名返回 `409`。

#### `DELETE /api/v1/keys/{name}`

成功返回 `204`；立即生效。

## Rust SDK

```toml
[dependencies]
roddare-sdk = { git = "https://github.com/longfangsong/roddare" }
```

```rust
use roddare_sdk::Client;

// 集群内 Service：保留名，无 Access key
let client = Client::in_cluster();

// 集群外：显式地址 + Access key；TLS 时用 certificate_pem 信任证书
let client = Client::at("http://192.168.139.99:7777").access_key("…");

let services = client.service_list().await?;
let view = client.service_create(&spec).await?;

// 声明文件：提交、预览、删除、导出
let diff = client.apply_declarations(file_bytes, false).await?;
let preview = client.apply_declarations(file_bytes, true).await?;
client.delete_declarations(file_bytes).await?;
let yaml = client.desired_state().await?;
```

错误类型区分 `Error::Unreachable`（连不上 Coordinator）、`Error::Api { status, message }`（API 拒绝）、`Error::Decode`（读不懂响应）与 `Error::InvalidName`（名字为空、`.` 或 `..`，请求没有发出）。连接最多等 10 秒。

Coordinator 比 SDK 新时，SDK 不认识的 Service 状态读作 `ServiceStateView::Other`。
