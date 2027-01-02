# 在集群里跑起一个浏览器

一台有面板的 **Machine**，没有 X、没有 Wayland、没有窗口管理器，上面只跑一个 **Container Service**，把网页铺满整块屏。

已验证环境：intel-mac（i915 / Intel Iris Plus G7，eDP-1 2560×1600，Debian 13 + t2 内核）。换别的显卡要重新过一遍下面的坑。

## 要声明的设备

| 节点 | 干什么用 |
|---|---|
| `/dev/dri/card0` | KMS：合成器自己设模式、做 page flip |
| `/dev/tty0` | 合成器经 libseat 管 VT，先打开它问「当前活动 VT 是几号」 |
| `/dev/tty1` | 真正被操作的那个 VT（本机活动 VT 是 1；控制台在别的 VT 上就声明那个号） |

- 不需要 `/dev/dri/renderD128`，除非要 GPU 渲染
- 不需要 `CAP_SYS_ADMIN`：没有别的 DRM master 时，第一个 `open()` 自带 master
- 这些节点在宿主机上是 `0660 root:<组>` 或 `0620 root:<组>`，进程降权后要对得上组（见坑 9）

## 形状

一个 Container Service：`devices` 声明上面三个节点；URL、语言走 env（要带 secret 就用 secret 引用，别写进声明文件）；要外部换页就在容器里开一个监听端口，让 gateway 加一条路由指过去。

容器里跑一个 wlroots 合成器（sway）加浏览器：合成器负责 KMS 和 page flip，浏览器作为全屏客户端铺满唯一的输出。合成器配置只要四行——输出 scale（高分屏）、黑底、无边框、启动浏览器。页面语言靠浏览器语言参数 + 页面自己的语言参数一起设，只设其中一个不生效。

## 坑

**1. 不要写 `/dev/fb0`。** 能 mmap 直写，但 `fbcon` 还绑在 tty1，控制台任何输出（登录提示、内核日志）都会把画面刷掉，根治要 root 去停 getty、解绑 vtcon。走 DRM 就没这个问题：合成器 SETCRTC 之后 fbcon 写的显存不再被扫描输出（实测接管后 8 秒内一次都没被抢回去）。反过来，合成器退出时关掉 DRM fd，`drm_lastclose` 会自动把控制台还回来，不需要 root 救场。

**2. 高分屏要设合成器的输出 scale，不能只给浏览器加缩放参数。** 输出是 scale 1 时，浏览器按 2x 渲染会把 2560×1600 的 surface 当成 1280×800 CSS 像素，用 1x 缓冲画在**左上角四分之一**。设成 `output * scale 2` 之后逻辑尺寸 1280×800、物理仍是 2560×1600，浏览器原生光栅化 2560×1600 缓冲，页面自己不需要任何缩放。

**3. 2x 上要用灰度抗锯齿。** 容器里 fontconfig 默认只有灰度 AA（连 `rgba` 项都没有）。2x 密度下开子像素只会给笔画加彩边——macOS 在 Retina 上也是灰度。要定死 `antialias=true hintstyle=hintslight rgba=none lcdfilter=none embeddedbitmap=false`。

**4. 字体要自己放进去，还要让 fontconfig 认。** 镜像里只有 DejaVu + Noto CJK，和 Mac 上的 SF Pro / PingFang 差别很明显（观感上的「抗锯齿差」多半来自这里）。把字体拷进镜像、`fc-cache -f`，然后用 `<match target="pattern">` + `mode="prepend" binding="strong"` 把 `sans-serif`、`system-ui`、`-apple-system` 顶到目标字体，`lang` 含 `zh` 时顶到中文字体。只写 `<alias><prefer>` 不够——`60-latin.conf` 早就排好了 DejaVu，`fc-match sans-serif` 还是 DejaVu。macOS 的字体不可再分发，别进 git。

**5. 翻译气泡：chromium 156 只认托管策略。** 页面 HTML 的 `lang` 和实际内容语言不一致时（比如固定 `lang="en"` 而内容随参数变中文），浏览器会弹「翻译此页」。`--disable-features=Translate,TranslateUI`、`--disable-translate`、profile 里的 `translate.enabled=false` 在 156 上**全都不管用**（命令行里确认过参数在）。有效的是策略文件 `/etc/chromium/policies/managed/*.json` 里的 `TranslateEnabled: false`。

**6. 浏览器没有 `HOME` 会立刻 SIGTRAP。** 容器 env 里没有 `HOME`，chromium 起来 0.4 秒就死，退出码 133，**一条日志都不打**（开 `--enable-logging=stderr --v=1` 也没有）。entrypoint 里给个 `HOME` 就行。

**7. roddare 的 `command` 是追加到镜像 ENTRYPOINT 后面的**，不是替换。镜像写了 `ENTRYPOINT`，声明里的 `command` 就变成它的参数。要用自己的启动脚本就别写 `ENTRYPOINT`，用 `CMD`。

**8. 合成器缺 Xwayland 会直接退出。** 只装合成器不装 `xwayland` 的话，起来就退（日志只有一行 `Cannot create XWayland server`）。镜像里装上。

**9. 合成器降权，并且要连 capability 一起掉。** 以 root 跑合成器没有实测（不同合成器脾气不同），稳妥的是降权到非 root：uid 1000、主组对上 `/dev/dri/card0` 的组（video），并把 `/dev/tty0` 的组加成补充组。光换 uid 不够——容器默认的 capability 里有 `CAP_SETUID`，非 root 进程照样能 `setuid(0)`，某些合成器会因此拒绝启动；要同时用 `setpriv` 把 `setuid`/`setgid` 从 bounding set 去掉。gid 从节点上 `stat` 出来，别写死。

**10. libseat 的 builtin 后端需要 tty，而且节点权限不够。** 没有 logind、没有 seatd 时，libseat 自己当 seat 管理器，而 Linux 上「谁拥有显示设备」的仲裁单位是 VT：它先打开 `/dev/tty0` 用 `VT_GETSTATE` 问出当前活动 VT，再打开 `/dev/tty<cur_vt>` 做 `VT_SETMODE(VT_PROCESS)`、`KDSKBMODE(K_OFF)`、`KDSETMODE(KD_GRAPHICS)`，做完就把 fd 关掉（所以进程的 fd 表里看不到 tty）。拿不到 tty 不会立刻报错，而是卡 10 秒 `Timeout waiting session to become active`。

权限上有个坑：`/dev/tty0` 是 **`0620 root:tty`**，组**只有写、没有读**，而 libseat 用 `O_RDWR` 打开——只把进程加进 `tty` 组不够（实测 `Permission denied`）。entrypoint 里 `chmod 660` 再让它进 `tty` 组即可。这是宿主机上唯一的权限副作用，但不需要宿主做任何配置：chmod 在容器里做，Keeper 每次拉起容器都会重做，宿主重启后 /dev 回到 `0620` 也没关系。

顺带：容器没有 `CAP_SYS_TTY_CONFIG`，那三个 ioctl 会报 `Operation not permitted`，非致命——VT 留在文本模式、键盘模式不变，而这块屏只有合成器在画、也没有键盘。

**11. 端口优先走 gateway 暴露，不要直接占 Machine port。** 外部要访问这个 Service（比如换页用的控制端点）时，在 gateway 配置里加一条路由，指向 Service 名和它监听的端口就够——TLS 由证书服务签发、域名稳定，Service 自己不需要声明 Machine port。只有测试时才直接用 Machine port，那时注意两点：机器端口号就是容器内监听的端口号；别撞上已有 Service（8080 通常被 gateway 占着，撞了 apply 返回 409）。

**12. 外部换页别用 DevTools。** chromium 的 `--remote-debugging-port` 只监听容器内 loopback，`--remote-debugging-address=0.0.0.0` 被忽略，要通得再加转发。要外部控制就自己开一个 HTTP 端点，把 URL 写进文件再让浏览器重开一轮；代价是换页黑屏 1–2 秒（合成器不动，面板不丢模式）。另外杀进程要匹配**真正的二进制**：`/usr/bin/chromium` 是包装脚本，它会 `exec` 到 `/usr/lib/chromium/chromium`，按包装脚本的名字 `pkill` 什么都杀不到。

**13. 亮度调不了。** `/sys/class/backlight/*/brightness` 是普通文件，而 **Device** 只接受字符/块设备，声明不进去；容器里 `/sys` 还是只读挂载。详见下面「让屏幕只在部分时段亮」。

**14. 别指望自动熄屏逻辑。** 控制台的空屏定时器（`consoleblank`）在合成器接管 CRTC 之后仍可能把面板 blank 掉；这台机器是 `consoleblank=0`，没这个问题。若是 600，可以周期性把连接器的 `DPMS` 设回 `On`。

## 让屏幕只在部分时段亮

### 关屏：合成器把输出 disable 掉

最省电、且不需要 root 也不需要动宿主的做法，就是让合成器关掉自己的输出。sway 1.7 的子命令是 `output <name> disable` / `enable`（`power off` 在 1.7 里还不存在，会报 `Invalid output subcommand: power`）。

实测效果：`disable` 之后 CRTC 变成 `fb=0 active=0`，`/sys/class/backlight/*/actual_brightness` 从 6825 直接掉到 **0**（i915 在禁用输出时同时断背光），`enable` 后模式、framebuffer、亮度全部回来。容器内以普通用户就能做，命令通过合成器的 IPC socket 发出。

DRM 连接器的 `DPMS` 属性（0=On…3=Off）也能关，但会跟合成器抢状态，不如直接让合成器自己关。

### 调亮度（不是关，只是调暗）

唯一入口是 `/sys/class/backlight/<name>/brightness`（这台机器 0–17777，当前 6825），三个限制叠在一起：

- 容器里 `/sys` 是只读挂载（写入返回 `Read-only file system`）
- DRM 连接器属性里**没有**亮度项（枚举出来只有 EDID、DPMS、link-status、non-desktop、TILE、scaling mode、panel orientation、Broadcast RGB、max bpc、Colorspace、HDR_OUTPUT_METADATA、vrr_capable）
- 它是普通文件，**Device** 只收字符/块设备，声明不进去

所以调亮度只能在 Machine 上以 root 做：要么一个 **Native Service**（直接跑在 Machine 上、无隔离），要么宿主的 systemd timer。两者都不需要落任何持久配置，`/sys` 重启就还原。

### 定时

roddare 的 **Task** 在 CONTEXT.md 里带“按时间表启动”的概念，但当前实现还不接受 `kind: task` 的声明，所以时间表要自己算：容器里一个小循环，按一份时段表算出下一个边界、睡到那时候再 disable/enable；或者给控制端点加一个开/关的动作，让外部（cron、以后接上的 Task）来打。

两个要注意的：**容器重启后合成器会把面板重新点亮**，所以循环启动时要先按当前时间设一次状态；另外关屏只是关输出，浏览器进程还在跑，页面有动画的话 CPU 照样在烧。

### 到底省多少

`/sys/class/power_supply/*/power_now` 接着电源时是 0（`status: Not charging`），要量得拔掉电源；RAPL 只有 CPU 包功耗，测不到面板。背光是大头，`actual_brightness` 归零基本就是面板功耗的下限。

## 怎么确认它在跑

- 读 CRTC：控制台自己的 framebuffer 有个固定 id，`fb` 变成别的数字就说明合成器接管了面板（顺带能看到模式是不是 2560×1600@60）
- 容器内用 `grim` 截一张图，看面板上到底是什么（Wayland socket 一般是 `wayland-1`，不是 0）
- 看浏览器进程的实际命令行，确认 scale、语言、策略等参数真的生效

## 还没验证

- **GPU 渲染**：走 Mesa + `/dev/dri/renderD128`（该节点是 `0660 root:render`，组和 video 不同，要额外处理）。现在是软件光栅（pixman + SwiftShader），静态页面够用
- **帧率上限**：软件光栅在 2560×1600 下没测过；静态页面只重绘脏区，CPU 基本为 0
- **其他合成器**：只要能把输出 scale 设成 2、能全屏跑一个客户端就行，没试过别的
- **合成器挂掉**：容器会退出、被 Keeper 重启（约 10 秒），中间面板回到控制台
