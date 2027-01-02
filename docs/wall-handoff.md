# 用一块面板放一个网页（wall）

一台 **Machine** 有一块屏，没有 X、没有 Wayland、没有窗口管理器，上面只有一个 **Container Service**，把网页铺满整块面板。本文讲这套形状、镜像怎么构建、以及踩过的坑。

目标机器：intel-mac（Intel Iris Plus G7 / i915，eDP-1 2560×1600，Debian 13 + t2 内核）。换机器时 i915 之外的驱动需要重新验证一遍下面的坑。

## 形状

```
Container Service "wall"
 ├─ devices: /dev/dri/card0, /dev/dri/renderD128, /dev/tty0, /dev/tty1
 ├─ ports:   8090（控制端点）
 ├─ env:     WALL_URL / WALL_LOCALE / WALL_COMPOSITOR / WALL_CONTROL_PORT /
 │           WALL_SCALE / MAGPIE_WEB_KEY(secret)
 └─ 容器内
     wall-start.sh（root）
      ├─ 拼 URL（?k=<secret>&locale=）
      ├─ 写 profile 的 translate 偏好
      ├─ 播种 /tmp/wall/url ← WALL_URL
      ├─ wall-control.py &            # 0.0.0.0:8090，读/换 URL
      └─ setpriv --reuid=1000 --regid=44 → sway -c sway.conf
                                              └─ exec wall-browser-loop.sh
                                                   while :; do
                                                     chromium "$(cat /tmp/wall/url)"
                                                     sleep 0.5
                                                   done
```

`sway` 是合成器（wlroots），`sway.conf` 里只有四行：

```
output * scale 2
output * bg #000000 solid_color
default_border none
default_floating_border none
exec /usr/local/bin/wall-browser-loop.sh
```

## 控制接口

| 请求 | 作用 |
|---|---|
| `GET /` | 当前 URL（纯文本） |
| `POST /nav?url=<percent-encoded>` | 写 `/tmp/wall/url`，杀掉 chromium，循环 0.5 秒内用新 URL 拉起 |
| `POST /reload` | 不换 URL，只重载 |

```bash
curl -s http://intel-mac.local:8090/
curl -s -X POST 'http://intel-mac.local:8090/nav?url=https%3A%2F%2Fexample.com'
```

没有 token：谁在局域网里谁就能换页，`GET /` 还会把 URL 里的 secret 原样吐出来。要收就加一个 `WALL_TOKEN` 环境变量校验。

**容器重启后 URL 回到声明里的 `WALL_URL`**——`/nav` 改的只是临时值，声明仍然是完整的。

## 构建

```bash
./fetch-fonts.sh          # 从本机收集 SF Pro Text + PingFang.ttc（不进 git）
docker buildx build --platform linux/amd64 -t <repo>/roddare-wall:vX --push .
```

镜像内容：debian-slim + cage（备选合成器）+ sway + chromium + xwayland + python3 + grim + fontconfig 规则 + 本机字体。

## 坑

### 1. 不要写 `/dev/fb0`，走 `/dev/dri/card0`

`/dev/fb0` 确实能 mmap 直写（`2560x1600x32`，stride = 宽×4），但 `fbcon` 还绑在 tty1，控制台任何输出（登录提示、内核日志）都会把画面刷掉，要根治得用 root `systemctl stop getty@tty1` + `echo 0 > /sys/class/vtconsole/vtcon1/bind`。

走 DRM 就没有这个问题：合成器自己 SETCRTC + PAGE_FLIP，`fbcon` 写的显存不再被扫描输出。实测接管 CRTC 后 8 秒内 fbcon 一次都没抢回去。

反过来，**退出要还回去**：合成器关掉 DRM fd 后 `drm_lastclose` 会调 `drm_fb_helper_restore_fbdev_mode_unlocked`，控制台自动恢复，不需要 root 救场。

### 2. 容器里 root 也能开 `/dev/dri/card0`，不需要 `CAP_SYS_ADMIN`

- 设备节点权限原样带进容器（`0660 root:video`），容器内 root 靠默认的 `CAP_DAC_OVERRIDE` 就能开
- 没有别的 DRM master 时，第一个 `open()` 自带 master；只有 `DRM_IOCTL_SET_MASTER` 才需要 `CAP_SYS_ADMIN`
- device cgroup 的 allow 规则由 roddare 自动生成（`devices:` 声明了就够）

### 3. 合成器都不能以 root 运行

cage 0.1.4 的 `drop_permissions()` 会 `setgid(0)`/`setuid(0)` 验证“降权后回不去”，只要 uid 是 0 就必然成功，于是它拒绝启动：

```
Unable to drop root (we shouldn't be able to restore it after setuid), refusing to start
```

光换 uid 也不够——容器默认的 14 个 capability 里有 `CAP_SETUID`，非 root 进程照样能 `setuid(0)`。要同时把 bounding set 去掉：

```sh
setpriv --reuid=1000 --regid=44 --clear-groups \
  --bounding-set=-setuid,-setgid --inh-caps=-all --ambient-caps=-all <合成器>
```

gid 必须是 **44（video）**，因为 `/dev/dri/card0` 是 `0660 root:video`。

### 4. libseat 的 builtin 后端要 `/dev/tty0`

没有 logind、没有 seatd 时，libseat 的 builtin 后端就是“把 seatd 编进客户端里”：它自己当 seat 管理器，而 Linux 上“谁拥有显示设备”的仲裁单位是 **VT**，所以它必须去动 tty。

libseat 0.7 的 `seatd/seat.c` + `common/terminal.c` 干的事：

- `terminal_open(0)` → `/dev/tty0`（“当前活动 VT”的别名），`VT_GETSTATE` 问内核现在是哪个 VT，存成 `seat->cur_vt`
- `vt_open(cur_vt)` 打开 `/dev/tty<cur_vt>`，三个 ioctl：`VT_SETMODE(VT_PROCESS)`（切换先发 SIGUSR1/SIGUSR2 让进程确认）、`KDSKBMODE(K_OFF)`（键盘不进 tty 行规程）、`KDSETMODE(KD_GRAPHICS)`（内核控制台停止文本绘制）
- 之后用 `VT_ACTIVATE` / `VT_RELDISP` / `VT_ACKACQ` 做切换应答

wlroots 要的是 **active session**，而 session 只有在 `vt_open` 成功后才 active——这就是为什么缺 `/dev/tty0` 会变成 10 秒超时而不是立刻报错：

```
[libseat] Could not open tty0 to update VT: No such file or directory
[libseat] Could not open terminal for VT 0: No such file or directory
[libseat] Could not open VT for client
[backend/backend.c:114] Timeout waiting session to become active
failed to start a session
[backend/backend.c:311] failed to add backend 'drm'
```

顺带说明了 DRM master 和 VT 的绑定：内核在 VT 切走时会 drop master，wlroots 靠 session 的 pause/resume 信号来释放、重新 SETCRTC。

两个节点的分工：`/dev/tty0` 只是“当前活动 VT”的别名，libseat 用它 `VT_GETSTATE` 问出 `cur_vt`（这台机器是 1，见 `/sys/class/tty/tty0/active`）；真正挨那三个 ioctl 的是 `/dev/tty<cur_vt>`，也就是 `/dev/tty1`。ioctl 做完 fd 就关掉了，所以在合成器的 `/proc/<pid>/fd` 里看不到 tty。控制台如果被切到别的 VT，要声明的就是那个号。

容器 `/dev` 是空 tmpfs，只有 roddare 给的 7 个标准节点，进程也没有 controlling terminal（runc `terminal:false`），所以 `/dev/tty0` 根本不存在。解法：`devices:` 里加上 `/dev/tty0`、`/dev/tty1`。

节点权限还要处理一下：宿主 `/dev/tty0` 是 **`0620 root:tty`**，组**只有写、没有读**，而 libseat 用 `O_RDWR` 打开。只把进程加进 `tty` 组不够（实测 `Permission denied`）。entrypoint 里：

```sh
chmod 660 /dev/tty0 /dev/tty1        # 组补上读；0660 而不是 0666
setpriv … --regid=$(stat -c %g /dev/dri/card0) --groups $(stat -c %g /dev/tty0) …
```

这是**宿主机上唯一的权限副作用**，但不需要宿主做任何配置：chmod 在容器 entrypoint 里执行，Keeper 每次拉起容器都会重做，所以宿主机重启后 /dev 回到 `0620` 也没关系。

顺带：没有 `CAP_SYS_TTY_CONFIG`，上面那三个 ioctl 会报 `Operation not permitted`（日志里的 `Could not set VT mode…` / `KD keyboard mode…` / `KD graphics mode…`），非致命：VT 留在文本模式、键盘模式不变，而这块屏只有合成器在画、也没有键盘。

### 5. cage 0.1.4 缺 Xwayland 直接退出

`cage.c:448` 处 `wlr_xwayland_create` 失败就 `ret = 1; goto end`，日志只有一行 `Cannot create XWayland server`。镜像里要装 `xwayland`（sway 也一样需要）。

### 6. chromium 没有 `HOME` 会立刻 SIGTRAP

容器 env 里没有 `HOME`，chromium 起来 0.4 秒就死，退出码 133，**一条日志都没有**（`--enable-logging=stderr --v=1` 也不打印）。entrypoint 里 `export HOME=/tmp` 即可。

### 7. roddare 的 `command` 是**追加**到镜像 ENTRYPOINT 后面

不是替换。写了 `ENTRYPOINT` 的镜像，声明里的 `command` 会变成 entrypoint 的参数（`/run/roddare/bundles/<name>/config.json` 里能看到 `args`）。所以 wall 镜像只用 `CMD`，不放 `ENTRYPOINT`。

### 8. 2x 面板要靠合成器的输出 scale，不能只给 chromium 加 `--force-device-scale-factor`

cage 0.1.4 从来没有设置过 `wlr_output->scale`（也没有 wlr-output-management），输出恒为 scale 1。这时 `--force-device-scale-factor=2` 会让 chromium 把 2560×1600 的 surface 当成 1280×800 CSS 像素，用 1x 缓冲画在**左上角四分之一**。

换 sway，用 `output * scale 2`：输出逻辑尺寸 1280×800、物理仍是 2560×1600，chromium 拿到 scale 2 直接光栅化 2560×1600 缓冲，页面 CSS 视口 1280×800，页面自身不需要任何缩放。

### 9. 抗锯齿：2x 上要灰度 AA

容器里 fontconfig 默认只有灰度 AA 且没有 `rgba` 项。2x 面板上开子像素（`rgba=rgb`）只会给笔画加彩边——macOS 在 Retina 上也是灰度 AA。`99-wall.conf` 里定死：

```
antialias=true  hinting=true  hintstyle=hintslight  rgba=none  lcdfilter=none  embeddedbitmap=false
```

### 10. 字体要自己放进去，还要让 fontconfig 认

容器里只有 DejaVu + Noto CJK，和 Mac 上的 SF Pro / PingFang 差别很大（观感上的“抗锯齿差距”多半来自这里）。做法：

- 把 `SF-Pro-Text-{Regular,Medium,Semibold,Bold}.otf` 和 `PingFang.ttc` 拷到 `/usr/share/fonts/mac/`，`fc-cache -f`
- `99-wall.conf` 里用 `<match target="pattern">` + `mode="prepend" binding="strong"` 把 `sans-serif`、`system-ui`、`-apple-system` 顶到 `SF Pro Text`，`lang` 含 `zh` 时顶到 `PingFang SC`

只写 `<alias><prefer>` 不够：`60-latin.conf` 已经排好了 DejaVu，`fc-match sans-serif` 仍然是 DejaVu。prepend 之后 `fc-match sans-serif` → `SF Pro Text`、`fc-match "sans-serif:lang=zh-cn"` → `PingFang SC`。

字体来自 macOS，**不可再分发**，所以不进 git（`fetch-fonts.sh` + `.gitignore`）。

### 11. 翻译气泡：chromium 156 只认托管策略

页面 HTML 写死 `lang="en"` 而内容随 `?locale=` 变中文，chromium 就会弹“翻译此页”的气泡。`--disable-features=Translate,TranslateUI`、`--disable-translate`、profile 里的 `translate.enabled=false` **全都不管用**（命令行里确认过参数在）。真正有效的是策略文件：

```json
// /etc/chromium/policies/managed/wall.json
{ "TranslateEnabled": false }
```

### 12. 外部控制不要用 DevTools

chromium 的 `--remote-debugging-port` 只监听容器内 loopback，`--remote-debugging-address=0.0.0.0` 被忽略（日志里始终是 `ws://127.0.0.1:9222`），要通还得加 socat 转发 + 发布端口，攻击面也大。用上面那个 HTTP 端点：`/nav` 就是“写文件 + 杀 chromium”，代价是换页黑屏 1–2 秒（sway 不动，面板不丢模式）。

**杀进程要匹配真正的二进制**：`/usr/bin/chromium` 是 wrapper 脚本，它 `exec` 到 `/usr/lib/chromium/chromium`，所以 `pkill -f /usr/bin/chromium` 匹配不到任何东西——`/nav` 会改文件但屏幕不动。用 `pkill -f '^/usr/lib/chromium/chromium'`。

### 13. 端口要和容器内同号，且别撞上别的 Service

roddare 的 Machine 端口就是容器内监听的端口号。8080 已被 gateway 占用（`HTTP 409: Machine port 8080 on intel-mac is already a Machine port of 'gateway'`），wall 用 8090（`WALL_CONTROL_PORT`）。

### 14. 亮度

`/sys/class/backlight/intel_backlight/brightness` 是普通文件，而 **Device** 只接受字符/块设备，声明不进去。想调亮度得走别的手段（原生 Service + root，或干脆不动）。

`consoleblank=0` 时控制台空屏定时器不会关面板；如果某台机器是 600，合成器接管 CRTC 后仍可能被 blank 掉，可以用 `DRM_IOCTL_MODE_SETPROPERTY` 周期性把连接器的 `DPMS` 设回 `On`。

## 换一个站点要看什么

1. **`WALL_URL`**：容器内地址（同一集群的 Service 直接用它的桥地址，如 `http://10.1.0.2:3430/`；走网关要 `https://<name>.<base_domain>:8443` + Access key）。
2. **登录**：cookie 存在 `/tmp/chrome-profile`（容器 overlay 里，重启后还在）。用 `?k=<secret>` 这类一次性链接的话，把 secret 用 `env: {X: {secret: name}}` 传进去，由 entrypoint 拼进 URL，别写进声明文件。
3. **页面语言**：`WALL_LOCALE` 拼到 `?locale=`；同时 `--lang=zh-CN --accept-lang=zh-CN,zh,en` 让日期、数字、字体回退都按中文来。
4. **页面自己的 `lang` 属性**：和内容不符就会触发翻译气泡（已用策略关掉，不影响别的站）。
5. **WebGL / 视频 / 动画**：现在走 `--disable-gpu`（SwiftShader 软件光栅）+ `WLR_RENDERER=pixman`，静态页和普通滚动够用；重 GPU 的页面要开 GL（见下）。
6. **字体**：站点用 `system-ui`/`sans-serif` 就直接吃 SF Pro / PingFang；自己指定 `font-family` 的站点要确认那款字体在镜像里。

## 验证手段

```bash
# 谁在驱动面板（读 CRTC，不改状态）
python3 deploy/wall/tools/crtc_read.py        # 放到 Machine 上跑，打印每个 crtc 的 fb_id/mode

# 面板上到底是什么（容器内）
roddare service exec wall -- sh -c \
  'XDG_RUNTIME_DIR=/tmp/wall WAYLAND_DISPLAY=wayland-1 grim /tmp/shot.png'
# 图片在 /var/lib/roddare/instances/wall/overlay/upper/tmp/shot.png

# 容器在跑什么参数
sudo pgrep -af /usr/lib/chromium/chromium | head -1
```

`crtc_read.py` 里 `fb=274` 是控制台的 framebuffer；`fb` 变成别的数字就说明合成器接管了。

`tools/kms_test.py` 是不用 libdrm、不用 root 的最小 KMS 接管示例（ctypes 手写 ioctl：GETRESOURCES → GETCONNECTOR → GETENCODER → GETCRTC → CREATE_DUMB → MAP_DUMB → ADDFB2 → SETCRTC → PAGE_FLIP），可以用来确认一块新面板能不能这么驱动。

## 还没验证的

- **GPU 渲染**：`WLR_RENDERER=gl` + Mesa iris 走 `/dev/dri/renderD128`。该节点是 `0660 root:render`（gid 992），和进程的 gid 44 不同，需要额外 chmod 或换 gid。
- **帧率**：pixman + 软件光栅在 2560×1600 下的实际上限没测；静态页面只重绘脏区，CPU 基本为 0。
- **其他合成器**：labwc / river 等也能设输出 scale，没试。
- **断线自愈**：sway 挂掉后容器会退出并被 Keeper 重启（约 10 秒），中间面板会回到控制台。
