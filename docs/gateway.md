# roddare-gateway（官方入口网关）

官方入口网关是一个普通的 **Container Service**：通过 **Machine ports** 暴露到集群外，按域名/端口把流量转发到 `<service>.roddare:<port>`，并负责 TLS 终止与 ACME 证书。数据面只依赖集群 DNS，因此 Coordinator 宕机时仍可继续转发；把裸 TCP/UDP 路由交给内核（见下文）时才会调用 Coordinator API，失败时照常由网关自己转发。

实现遵循 PRD 0004 与 ADR 0009。`config.yaml` 可以作为 **Declared File** 随 **Desired state** 一起保存和导出；只有 ACME 账户与证书需要一个 **Volume**，因此只有挂载该 Volume 的网关才是 **Pinned Service**。

## 安装

推荐把 `config.yaml` 作为 **Declared File** 交给网关，只把 ACME 账户和证书放进 Volume：

1. 在要运行网关的 Machine 上创建证书 Volume：

   ```sh
   roddare volume create gateway-certs --on m1
   ```

2. 在本地准备配置（示例见 `crates/roddare-gateway/config.example.yaml`），其中 `acme.storage_dir` 指向 Volume 的挂载路径：

   ```yaml
   acme:
     storage_dir: /etc/roddare-gateway/certs
   ```

3. 若配置里用 `api_key_env: DYNU_API_KEY`，先用 Secret 保存值；然后把网关声明为普通 Service；`--port` 必须和配置里的监听端口一致：

   ```sh
   roddare secret set dynu-api-key <your-key>
   roddare service run gateway \
     --image ghcr.io/longfangsong/roddare-gateway:v0.0.1 \
     --port 80 --port 443 \
     --volume gateway-certs:/etc/roddare-gateway/certs \
     --file /etc/roddare-gateway/config.yaml=./gateway.config.yaml \
     --env-secret DYNU_API_KEY=dynu-api-key
   ```

   **Declared File** 不能与 Volume 的挂载路径重合或互为父子，所以 Volume 挂在 `/etc/roddare-gateway/certs`，配置文件在 `/etc/roddare-gateway/config.yaml`，`storage_dir` 也显式设为 `/etc/roddare-gateway/certs`（它恰好也是默认值）。改 Volume 挂载路径时记得同步修改 `storage_dir`。

   HTTP 默认监听 80、HTTPS 默认监听 443（可用 `--http-port` / `--https-port` 覆盖，主要用于测试或非 root 运行）；raw TCP/UDP 路由各自在配置里写 `listen` 端口。需要额外端口时在 Service 上补对应的 `--port`。`--https-port` 不是 443 时，HTTP 到 HTTPS 的 301 重定向会在 `Location` 里带上该端口。ACME HTTP-01 验证固定由 ACME 服务器访问域名的 80 端口，因此 `--http-port` 不是 80 时，需要另有转发把 80 端口转到该端口。

4. 外部 DNS 指向网关所在 Machine 的地址（Dynu DDNS 等由 operator 负责），并让 80/443 从公网可达。需要稳定地址时用 `--on m1` 或 Placement constraint 把 Service 固定到该 Machine。

如果更愿意在 Machine 上手动编辑配置，也可以只用一个 Volume 同时放配置和证书：

```sh
roddare volume create gateway --on m1
# 在 m1 上编辑 /var/lib/roddare/volumes/gateway/config.yaml
roddare service run gateway \
  --image ghcr.io/longfangsong/roddare-gateway:latest \
  --port 80 --port 443 --port 5432 --port 8443 --port 5353/udp \
  --volume gateway:/etc/roddare-gateway
```

这种方式下 `config.yaml` 不在 **Desired state** 里，网关也固定在 Volume 所在的 Machine。

## 配置

完整示例见 `crates/roddare-gateway/config.example.yaml`，要点：

- `base_domain`: 预置的 n 级域名。路由写 `subdomain: true` 时自动生成 `<service>.<base_domain>`（服务名小写、`_` 换成 `-`）。域名对应的 DNS 记录由 operator 负责。
- `http.routes`: 每条路由写 `host` 或 `subdomain: true`，以及 `service`、`port`、`tls`。
  - `tls` 默认 `auto`（ACME 自动签发/续期），`off` 关闭，或 `{ mode: manual, cert, key }` 使用手动证书。
  - 有证书的域名默认 HTTP 301 到 HTTPS；可用 `http.redirect_https: false` 或单条路由的 `redirect_https: false` 关闭。
  - `path` 是可选的路径前缀，必须以 `/` 开头；省略或写 `/` 时匹配所有路径。按路径段匹配：`/api` 匹配 `/api` 和 `/api/x`，不匹配 `/apix`；只比较路径，不含查询字符串。转发时保留原路径，不去掉前缀。
  - `host: "*"` 匹配任意域名，只能配 `tls: off`。和 `path` 一起用，就能让一个路径（例如 `/.well-known/acme-challenge/`）对所有域名都由同一个 Service 应答，而各域名自己的路由照常处理其余路径。
  - 重复的路由按 `host` + `path` 判断。同一域名的多条路由 `tls` 必须一致，唯一的例外是可以混入 `tls: off` 的路由，它们在 HTTP 端口上不跳转 HTTPS。
- `tcp.routes`: 没有 `sni` 是裸 TCP（按 `listen` 端口转发）；有 `sni`（或 `subdomain: true`）是 HostSNI 路由，TLS 在网关终止后把明文 TCP 转发给后端。
- `udp.routes`: 按 `listen` 端口转发 UDP。
- `acme`:
  - `challenge: auto`：配置了 DNS provider 时用 DNS-01（支持通配符），否则用 HTTP-01（要求 80 可达；`--http-port` 不是 80 时需把 80 转发到该端口）。
  - `storage_dir` 默认 `/etc/roddare-gateway/certs`；ACME 账户和证书都存这里。
  - 证书在剩余有效期不足 1/3 时自动续期（90 天证书约 60 天后）。

## HTTP 转发

HTTP 路由流式转发请求和响应体（SSE 等不会被缓冲），并支持 WebSocket 等 `Connection: Upgrade` 协议升级；升级后的连接在客户端与后端之间双向透传。

超时：后端 30 秒内无法建立连接，或所在 Machine 消失（约 30–40 秒后发现）时返回 502；请求已发完而后端 300 秒没有响应时返回 504。请求体或响应体中断超过 300 秒也会结束连接。慢速上传的时间不计入后端的响应时间。

客户端须在 10 秒内完成 TLS 握手，并在 60 秒内发完请求头；空闲的 keep-alive 连接也在 60 秒后关闭。

明文 HTTP 请求打到 HTTPS 端口时，按它在 HTTP 端口上的待遇处理：有证书且未关闭 `redirect_https` 的域名得到 301 到 HTTPS，其余情况照常转发（`X-Forwarded-Proto: http`）。网关按首字节区分两者：TLS 握手记录以 `0x16` 开头，HTTP 请求以方法名开头。HostSNI 路由的端口只做 TLS，不认明文。

网关告诉后端请求来自哪里：

| 请求头 | 值 |
|---|---|
| `X-Forwarded-For` | 与网关建立连接的客户端地址 |
| `X-Forwarded-Proto` | `http` 或 `https` |
| `X-Forwarded-Host` | 客户端请求的 `Host` |

客户端自己带来的 `X-Forwarded-*`、`X-Real-IP` 和 `Forwarded` 都会被丢弃，因此后端可以信任上表的值。网关前面还有 CDN 或其他代理时，`X-Forwarded-For` 是那个代理的地址。

精确的 `host` 总是优先于通配符，与它们在文件里的先后无关。

路由的选择先看 `path`，再看 `host`：最长的 `path` 胜出；`path` 一样长时，精确域名 > `*.example.com` > `*`，同样与文件里的先后无关。网关自己签发的 ACME HTTP-01 token 仍然优先于所有路由；不认识的 token 按普通路由处理。

## 裸 TCP / UDP 的内核转发

没有 `sni` 的裸 TCP 路由和所有 UDP 路由，网关会通过 Coordinator 的 `PUT /api/v1/forwarding` 交给集群：Keeper 在这些端口的 Machine port 规则上直接 DNAT 到目标 Service 的 Instance（跨 Machine 时自动源地址转换），流量不再经过网关进程。HTTP、HTTPS 和 HostSNI 路由需要网关读协议或终止 TLS，始终留在网关里。

这是自动的，不需要额外配置：网关仍然监听自己的端口，提交失败（Coordinator 暂不可用、目标 Service 还没创建、旧版本集群没有该端点）时照常用户态转发并每 10 秒重试；计划变化会立刻重新提交。目标 Service 未运行时，对应端口回到网关自己的转发路径，目标恢复后自动重新生效。配置里监听端口仍须在网关 Service 上用 `--port` 声明为 Machine port。

## DNS provider

### Dynu（内置）

```yaml
acme:
  dns_provider:
    type: dynu
    api_key_env: DYNU_API_KEY      # 从环境变量读
    # api_key_file: /etc/roddare-gateway/dynu.key   # 或从 Volume 文件读
```

使用 Dynu REST API v2（`API-Key` 头）管理 DNS-01 的 `_acme-challenge` TXT 记录。除 `_acme-challenge` TXT 外，zone 里的每条记录都由 operator 负责，网关不会创建或删除它们。

### 通用 `exec` hook

```yaml
acme:
  dns_provider:
    type: exec
    present: ["/etc/roddare-gateway/dns-present.sh"]
    cleanup: ["/etc/roddare-gateway/dns-cleanup.sh"]
```

- `present` / `cleanup` 收到环境变量：`RODDARE_DNS_DOMAIN`、`RODDARE_DNS_RECORD_NAME`、`RODDARE_DNS_RECORD_VALUE`。
- 每次运行最多 5 分钟，超时会被终止，这次证书申请按失败处理。

## DNS-01 生效检查

写入 TXT 记录后，网关等到所有权威 DNS 服务器都返回它才通知 CA，最多等 120 秒。没有应答的服务器不等，只要其余的都已返回这条记录。

## 热加载与错误处理

- 修改 `config.yaml` 后约 1 秒内生效，不需要重启；路由变化不中断现有连接。作为 **Declared File** 时，修改内容会随 **Desired state** 更新并重启 Instance。
- 新配置解析/校验失败（包括手动证书读取失败）时保留旧路由，并在日志里打印原因。之后约每 10 秒重试一次，因此补上缺少的证书后不必再改配置。
- 手动证书文件被替换后约 1 秒内生效，不需要重启。新证书不可用（例如私钥还没写完或不匹配）时继续用旧证书，并在日志里打印原因。
- 未知域名返回 404；目标 Service 未运行时 HTTP 返回 502，TCP/UDP 连接失败。
- 日志输出到容器的 stderr，包含启动/重载的路由列表与每个自动证书的状态（已存储的到期时间、是否该续期或尚未签发）以及证书申请结果。

## 当前限制

- TLS passthrough 不在本版本范围；HostSNI 路由都在网关终止 TLS。
- 没有高可用/多副本；网关是单 **Instance**。
- 网关只有挂载 Volume 时才是 **Pinned Service**（ACME 账户与证书需要 `gateway-certs` Volume；不用 ACME、手动证书也放在 Volume 里时同样会固定）；换 Machine 需要在新 Machine 上创建 Volume 与 Service。只用 **Declared File** 且不挂 Volume 的网关不受此限制。
- `dns_provider` 凭据可以来自 Secret（通过 `api_key_env` 和 `--env-secret`）、普通环境变量，或 Volume 文件（`api_key_file`）。
- 路由 Web UI 以后再做。
- 网关监听器默认双栈（IPv6 不可用时回退为仅 IPv4），UDP 上游按目标地址族选择 socket；集群内部 Instance 网络与 `<service>.roddare` 也是双栈（A 和 AAAA，见 ADR 0013），没有 IPv6 LAN 地址的 Machine 降级为仅 IPv4。
