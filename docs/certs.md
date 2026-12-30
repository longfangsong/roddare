# roddare-certs（证书服务）

`roddare-certs` 是一个普通的 **Container Service**：负责 ACME 签发、DNS provider、续期和保存，并把证书交给别人用。核心不知道"证书"这个概念（ADR 0015）。

两种交出方式：

- **写入 Secret**：给任何程序用。Secret 的值是一份 PEM，证书链在前、私钥在后，Service 通过 Declared File 引用它（#140）。
- **取证书的 API**：给网关这类认识它的程序用。按域名取证书链和私钥，首次请求某个域名时开始签发。

获取证书与路由无关，所以它既能给网关用，也能给 Hysteria 这种自己终止 TLS 的 Service 用。

## 安装

1. 在要运行它的 Machine 上创建 Volume（ACME 账户、证书、以及"哪些 Secret 是它创建的"都记在里面）：

   ```sh
   roddare volume create certs --on m1
   ```

2. 要用的 Secret 先写好：DNS provider 的 API key，以及（用 API 时）共享 token。

   ```sh
   roddare secret set dynu-api-key <your-key>
   roddare secret set certs-token "$(openssl rand -hex 32)"
   ```

3. 准备配置（示例见 `crates/roddare-certs/config.example.yaml`），其中 `acme.storage_dir` 指向 Volume 的挂载路径。然后把它声明为普通 Service；HTTP-01 和 API 都走 80 端口：

   ```sh
   roddare service run certs \
     --image ghcr.io/longfangsong/roddare-certs:v0.0.1 \
     --port 80 \
     --volume certs:/var/lib/roddare-certs \
     --file /etc/roddare-certs/config.yaml=./certs.config.yaml \
     --env-secret DYNU_API_KEY=dynu-api-key \
     --env-secret CERTS_TOKEN=certs-token
   ```

   **Declared File** 不能与 Volume 的挂载路径重合或互为父子，所以 Volume 挂在 `/var/lib/roddare-certs`，配置文件在 `/etc/roddare-certs/config.yaml`，`storage_dir` 也显式设为 `/var/lib/roddare-certs`。

## 配置

- `acme.email`：ACME 账户的联系地址，CA 会在证书快到期时写信到这里。
- `acme.challenge`：`auto` 时配置了 `dns_provider` 就用 DNS-01，否则用 HTTP-01；也可以写 `http-01` / `dns-01` 强制指定。通配符域名只能用 DNS-01。
- `acme.wildcard`：`auto`（默认）或 `off`。`auto` 时，若解析出的挑战是 DNS-01（配了 `dns_provider` 或 `challenge: dns-01`），`a.example.com` 这类父域至少两层的 host 会映射到证书 host `*.example.com`；只有 HTTP-01 时用 host 本身。`off` 总是用 host 本身。`*.example.com` 已显式写通配符时保持不变；`example.com`（父域只有一层）和 `localhost` 也保持原样。
- `acme.storage_dir`：默认 `/var/lib/roddare-certs`，应当是 Volume 的挂载路径。
- `acme.directory_url`：默认 Let's Encrypt 生产环境。
- `acme.root_cert`：额外信任的 CA 证书（PEM），用于不在镜像根证书里的 ACME 服务器（如测试 CA）。
- `acme.dns_provider`：`dynu`（`api_key_env` 或 `api_key_file`）或 `exec`（`present` / `cleanup` 命令，环境变量 `RODDARE_DNS_DOMAIN`、`RODDARE_DNS_RECORD_NAME`、`RODDARE_DNS_RECORD_VALUE`），与网关的写法相同。
- `api.token_env`：取证书 API 的共享 token 所在的环境变量。没有 `api` 这一段时不启用这个 API。
- `certificates`：`host` 和 `secret` 的列表。`host` 或 `secret` 重复时拒绝配置。显式写通配符 `host`（如 `*.example.com`）而没有 DNS provider 时，配置期就拒绝。

证书按**证书 host**（上面映射后的 host，可能是 `*.parent`）签发、保存和续期；多个 `certificates` 条目映射到同一个证书 host 时只签一次，并分别写入各自的 Secret。Secret 里因此可能放的是通配符证书，泄露范围覆盖该父域下的所有名字；不想要更大的范围就设 `acme.wildcard: off`。

续期时机：证书剩余有效期不足 1/3 时续期（90 天证书约 60 天后），与网关一致。

## HTTP-01 需要的路由

ACME 服务器固定访问 `http://<域名>/.well-known/acme-challenge/<token>`，也就是 80 端口。有两种做法：

- **经网关到达**：给这个域名加一条路由，把验证路径转到证书服务（需要网关支持 `path` 与 `host: "*"`，#141）：

  ```yaml
  http:
    routes:
      - host: "*"
        path: /.well-known/acme-challenge/
        service: certs
        port: 80
        tls: off
      - host: web.example.com
        service: web
        port: 8080
  ```

- **不经过网关**：让证书服务自己占用这台 Machine 的 80 端口（`--port 80`），并把域名的 DNS 记录指向这台 Machine。

用 DNS-01 时不需要任何路由。

验证失败时日志会说为什么，并提示检查这条路由：

```
roddare-certs: hy.example.com validation failed: urn:ietf:params:acme:error:connection ...
roddare-certs: the CA must reach http://hy.example.com/.well-known/acme-challenge/ on port 80: route that path of hy.example.com to this Service, or give it Machine port 80 (docs/certs.md)
```

## 写入 Secret

- 值是**一份 PEM**：证书链在前，私钥在后。`tls.LoadX509KeyPair` 这类把证书和私钥放在同一个文件里读的程序可以直接用。
- 签发、续期和启动时提交一次。写入相同的值不会重启使用它的 Service。
- 只更新它自己创建的 Secret：名字记在 Volume 里。同名的 Secret 由别人创建时不覆盖，只在日志里说明（Secret 的值读不回来，覆盖后不可恢复）：

  ```
  roddare-certs: Secret hy-cert was not created by this Service; leaving its value alone
  ```

- 删掉一条 `certificates` 后停止续期，但不删除 Secret，以免正在用它的 Service 停掉。
- Coordinator 暂时不可用时照常签发和保存，之后重试写入（每 60 秒一次）。

## 取证书的 API

```
GET /certs/<host>
Authorization: Bearer <token>
```

- 请求路径里的 `<host>` 是**要服务的 host**。证书服务按自己的 `acme.wildcard` 和能力决定证书 host，并在 `200` 和 `304` 响应里带 `X-Cert-Host: <证书 host>`（没有通配符时就是请求的 host）。例如 DNS-01 + `wildcard: auto` 下，`GET /certs/a.example.com` 会返回 `X-Cert-Host: *.example.com`。`GET /certs/*.example.com` 仍然可用，等价于显式要通配符。
- 返回 `200`，`Content-Type: application/x-pem-file`，内容是证书链在前、私钥在后的 PEM，带 `ETag` 和 `X-Cert-Host`。
- 请求带 `If-None-Match: <ETag>` 而证书没变时返回 `304`，不带内容，仍带 `X-Cert-Host`。
- 这个域名还没有证书时，请求会等到签发完成（最多 30 秒）再回答：签发好了就是 `200`；还没好或签发失败返回 `503`，带 `Retry-After`，响应体说明原因。签发在后台继续，之后再来即可拿到。
- token 不对返回 `401`。
- 第一次被请求的域名由 API 触发签发，并从此持续续期：最后一次请求之后 7 天内仍然续期，之后不再续期（证书仍会保存和返回）。请求、续期和 Volume 里的记录都按证书 host 记账，所以 `a.example.com` 和 `b.example.com` 映射到同一个 `*.example.com` 时共享同一份续期。
- API 的域名不需要写在 `certificates` 里，也不会写入 Secret。

集群内的地址是 `http://certs.roddare:80/certs/<host>`（把 Service 命名为 `certs` 时）。

## Hysteria 示例

Hysteria 用 QUIC，TLS 握手是传输的一部分，网关没法代为终止，所以证书要直接交到它手里：

```sh
roddare service run hysteria \
  --image tobyxdd/hysteria \
  --port 443/udp \
  --file /etc/hysteria/config.yaml=./hysteria.yaml \
  --file-secret /certs/hy.pem=hy-cert
```

`hysteria.yaml`：

```yaml
listen: :443

tls:
  cert: /certs/hy.pem
  key: /certs/hy.pem
```

证书和私钥在同一个文件里，所以 `cert` 和 `key` 写同一个路径。证书服务里要有这一条：

```yaml
certificates:
  - host: hy.example.com
    secret: hy-cert
```

`hy-cert` 还没写出来时 Hysteria 会等待并显示原因（ADR 0010），写入后自动启动；续期替换 Secret 时会重启它。
