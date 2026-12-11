# media_talk_rust

[![Rust CI](https://github.com/TOTHTOT/media_talk_rust/actions/workflows/rust.yml/badge.svg)](https://github.com/TOTHTOT/media_talk_rust/actions/workflows/rust.yml)

`media_talk_rust` 是 Linux 设备上跑的网络摄像头媒体服务。它在局域网内
通过 ONVIF 发现 IP 摄像头、拉 RTSP 流、做 (可选) 硬件解码、把 H.264 重新打成
fMP4 通过 WebSocket 推到浏览器里用 `MediaSource` 播放。

- **目标板**: `radxa-cm3-rpi-cm4-io` (SoC `rk356x`,aarch64,GNU libc 2.31)
- **工具链**: `cargo zigbuild --target aarch64-unknown-linux-gnu.2.31 --release`
  (备选: `Dockerfile.rk3566` 在 Apple Silicon 上原生 aarch64 编译,见 Quickstart 3)
- **运行时**: 板端 `librockchip_mpp.so` 必须位于动态链接器搜索路径 (见
  `media_talk_rust.service` 注释)

## 仓库结构

```text
media_talk_rust/
├── Cargo.toml              # workspace
├── crates/
│   ├── media_talk_rust/        # 二进制入口 (clap subcommands)
│   ├── ipcam-core/         # 共享类型 + Decoder/Sink trait
│   ├── ipcam-discovery/    # ONVIF WS-Discovery + Device Management
│   ├── ipcam-gst/          # GStreamer RTSP 拉流引擎
│   ├── hardware-decode/    # Rockchip MPP (hw-decode) + SoftwareDecoder (sw-decode)
│   ├── web-display/        # axum + WS + fMP4 muxer
│   ├── ipcam-alsa/         # ALSA 设备枚举 / PCM (仅 Linux)
│   └── v4l2-device-cap/    # V4L2 capture 能力探测 (仅 Linux)
├── web/                    # 前端 index.html + play.js
├── scripts/smoke.sh        # 烟雾测试
├── media_talk_rust.service     # systemd unit
├── Dockerfile.rk3566       # 泰山派 RK3566 原生 aarch64 构建镜像
├── .dockerignore           # 构建上下文瘦身 (排除本机 target/ 等)
├── .github/workflows/      # CI: fmt / clippy / test / cross-check
└── openspec/changes/       # OpenSpec change specs
```

## Quickstart

### 1. 开发主机 (x86_64 Linux / macOS / Windows)

```bash
# 编译 + 跑测试 (不需要 RKMPP / ALSA / V4L2)
cargo build --workspace --features sw-decode
cargo test  --workspace --features sw-decode

# 列出本机音频 / V4L2 设备 (仅 Linux 下有内容)
cargo run --bin media_talk_rust -- audio list-devices
cargo run --bin media_talk_rust -- v4l2 list
```

### 2. 交叉编译到板端

```bash
rustup target add aarch64-unknown-linux-gnu
# Windows:
choco install zig
# macOS:
brew install zig
cargo install cargo-zigbuild

cargo zigbuild --target aarch64-unknown-linux-gnu.2.31 \
               --release --features hw-decode

# 产物: target/aarch64-unknown-linux-gnu.2.31/release/media_talk_rust
```

### 3. Docker 原生编译 (泰山派 RK3566, 推荐在 Apple Silicon 上)

`Dockerfile.rk3566` 用一个 aarch64 的 Ubuntu 20.04 容器直接 `cargo build`,
**容器本身就是 aarch64-linux, 是原生编译, 不走 QEMU 模拟**。相比
`cargo zigbuild`, 不用自己攒 sysroot: GStreamer / ALSA / fontconfig / librime
等依赖由 apt 装进镜像, `pkg-config` 天然指向正确路径。

选 Ubuntu 20.04 是因为它的 glibc 是 **2.31**, 正好对齐
`aarch64-unknown-linux-gnu.2.31` 这个目标, 编出来的二进制在板子上不会
`GLIBC_2.xx not found`。

#### 3.1 构建命令

```bash
# 在仓库根目录执行 (首次要拉基础镜像 + apt 装依赖, 视网络 10~20 分钟)
docker build --network host -f Dockerfile.rk3566 -t media_talk_rust:rk3566 .
```

实测: Apple M4 (arm64 Docker Desktop 29.4.1), 从空 target 完整编译约 **2m23s**
(Dockerfile 没有挂 cargo cache mount, 改代码后重跑仍会重编全部依赖)。

两个容易踩的点:

- **`--network host` 不能省**。Docker Desktop 的
  `~/.docker/config.json` 里配了 `host.docker.internal:7890` 代理, 但构建
  容器连不到宿主机 ClashX 的 7890(会报
  `Unable to connect to host.docker.internal:7890`, apt 的 deb 全部下载失败)。
  用 `--network host` 让构建容器共享宿主网络, 走 `127.0.0.1:7890` 就通了。
  如果你本机没配代理, 这个参数去掉也无妨。
- **基础镜像拉不动时先手动拉国内源**:

  ```bash
  docker pull docker.m.daocloud.io/arm64v8/ubuntu:20.04
  docker tag  docker.m.daocloud.io/arm64v8/ubuntu:20.04 arm64v8/ubuntu:20.04
  ```

构建上下文会排除 `target/` 等目录 (本机 `target/` 有 5G+, 不排会白等很久),
规则在 `.dockerignore`。

#### 3.2 镜像里做了什么

| 阶段     | 内容                                                                                                                                                                                                                                                           |
| -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 基础镜像 | `arm64v8/ubuntu:20.04`, 提供 glibc 2.31                                                                                                                                                                                                                        |
| apt 源   | 换成清华 `ubuntu-ports`(arm64 的包在 ports 仓库), 先 `http:` 装好 `ca-certificates` 再走 https                                                                                                                                                                 |
| 构建依赖 | `build-essential` `curl` `git` `pkg-config`、GStreamer dev(`libgstreamer1.0-dev` + `plugins-base`)、`libasound2-dev`、`libfontconfig-dev`、`libgbm-dev`、`libinput-dev`、`libxkbcommon-dev`、`libudev-dev`、`librime-dev` + `librime-data-luna-pinyin`(输入法) |
| Rust     | rustup 走 rsproxy 镜像, 默认 toolchain 即 `stable-aarch64-unknown-linux-gnu`; crates.io 换 rsproxy sparse 源                                                                                                                                                   |
| 编译     | `cargo build --release -p media_talk_rust --features hw-decode,kms`                                                                                                                                                                                            |
| 产物位置 | 镜像内 `/media_talk_rust`                                                                                                                                                                                                                                      |

`kms` 特性 = Slint 的 `backend-linuxkms-noseat` + 软件渲染: 板子 (Armbian
无桌面) 上 `gui` 子命令直接画到 DRM/KMS, 不依赖 X11/Wayland。用 `noseat`
是因为 focal 没有 `libseat-dev`; `noseat` 后端需要进程持有 DRM master,
所以 `gui` 要以 **root** 跑 (`serve` 不需要, 默认 unit 仍以 mediatalk 用户
跑 serve)。

`call-ui/build.rs` 会在构建时联网下载 lucide 图标, 所以构建机必须能出网
(容器内如走不通, 就是上面代理那个问题)。UI 组件来自 crates.io 的
`slint-kit`, 不再在构建时下载 material 组件。

Slint 编辑器插件不会读取 `build.rs`, 所以预览 `@kit` 前需要先执行
`cargo vendor --locked target/slint-editor/vendor`, 并在 VS Code 的
`.vscode/settings.json` 配置 `slint.libraryPaths`，或在 Zed 的
`.zed/settings.json` 给 Slint LSP 加 `-L kit=...` 参数；`kit` /
`kit-icons` / `kit-fonts` 三个别名都指向
`target/slint-editor/vendor/slint-kit-slint/ui/...`。修改 `Cargo.lock` 或
`cargo clean` 后需要重新 vendor。

Zed 的 Slint 扩展目前内置 1.18.1，无法解析 Kit 的 Slint 1.19 库；需要下载
1.19.0 的 `slint-lsp`，并在 `.zed/settings.json` 的 `lsp.slint.binary.path`
用项目相对路径指向它（本仓库放在
`target/slint-editor/bin/slint-lsp.exe`）。`cargo clean` 会删掉 `target/`，
需要重新放回 LSP 和重新 vendor；扩展更新到 1.19 后可以删掉这个覆盖。

#### 3.3 取出并验证二进制

```bash
mkdir -p dist
cid=$(docker create media_talk_rust:rk3566)
docker cp "$cid:/media_talk_rust" dist/media_talk_rust
docker rm "$cid"

file dist/media_talk_rust
# → ELF 64-bit LSB pie executable, ARM aarch64, dynamically linked,
#   interpreter /lib/ld-linux-aarch64.so.1 ... for GNU/Linux 3.7.0, stripped
ls -lh dist/media_talk_rust   # ≈ 30M

# 容器内跑一下, 确认子命令都在
docker run --rm --entrypoint /media_talk_rust media_talk_rust:rk3566 --help
```

#### 3.4 板端运行时依赖

二进制是**动态链接**的 (约 54 个 `.so`), 板子上要有对应运行库
(Debian/Armbian 系):

```bash
sudo apt install -y \
  libgstreamer1.0-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-alsa libasound2 \
  libfontconfig1 libgbm1 libinput10 libxkbcommon0 libudev1 \
  librime1 librime-data-luna-pinyin
# 检查有没有漏
ldd dist/media_talk_rust | grep "not found"
```

`librockchip_mpp.so` (hw-decode 用) 的路径配置见下一节。缺库/缺 GStreamer
元件的排查方式见 [GStreamer 拉流](#gstreamer-拉流) 一节。

### 4. 部署到板端

```bash
# 上传二进制 + systemd unit
# (zigbuild 产物在 target/aarch64-unknown-linux-gnu.2.31/release/,
#  Docker 构建的产物在 dist/, 二选一)
scp dist/media_talk_rust \
    radxa@radxa-cm3-rpi-cm4-io:/usr/local/bin/
scp media_talk_rust.service radxa@radxa-cm3-rpi-cm4-io:/etc/systemd/system/

# 板端需要 librockchip_mpp.so
# 注意: 不能用 LD_LIBRARY_PATH (systemd 沙箱会吞),改走 ld.so.conf.d:
ssh radxa@radxa-cm3-rpi-cm4-io
echo '/opt/mediatalk/lib' | sudo tee /etc/ld.so.conf.d/mediatalk.conf
sudo ldconfig

# 专用账户 (service file 默认以 mediatalk 身份运行)
sudo useradd --system --home /var/lib/media_talk_rust --shell /usr/sbin/nologin mediatalk

sudo systemctl daemon-reload
sudo systemctl enable --now media_talk_rust
journalctl -u media_talk_rust -f
```

### 5. 浏览器播放

打开 `http://<板子>:8080/`,左侧列出发现的摄像头,点 profile 后右侧 `<video>` 走
`MediaSource` 拉 WebSocket 上的 fMP4 帧。

## CLI 子命令

| 子命令               | 作用                                                |
| -------------------- | --------------------------------------------------- |
| `discover`           | WS-Discovery 探活,可带凭据验证 ONVIF 凭据有效性     |
| `serve`              | 启 HTTP/WS 服务器,前端 + 摄像头流聚合               |
| `decode-bench`       | 单文件 H.264 → 解码器 → 吞吐估算 (调试解码器性能用) |
| `audio list-devices` | ALSA 设备枚举 (仅 Linux)                            |
| `v4l2 list`          | V4L2 capture 设备能力 (仅 Linux)                    |

```bash
media_talk_rust discover --timeout-secs 5 --json \
  --username admin --password changeme

# 标准 ONVIF 走法
media_talk_rust serve --bind 0.0.0.0:8080 \
  --username admin --password changeme

# 绕过 ONVIF,直接喂 RTSP URL (允许多次传入多路)
media_talk_rust serve --bind 0.0.0.0:8080 \
  --rtsp-url rtsp://admin:changeme@192.168.1.10/Streaming/Tracks/101
media_talk_rust serve --bind 0.0.0.0:8080 \
  --rtsp-url rtsp://camera-a/track1 --rtsp-url rtsp://camera-b/track1

media_talk_rust decode-bench path/to/clip.h264 --max-frames 300
```

## GStreamer 拉流

拉流引擎 `ipcam-gst` (rtspsrc → depay/parse → appsink, 替代旧 `ipcam-rtsp::play_loop`)
是**无条件依赖**——构建机必须装有 GStreamer + pkg-config。

- **目标板运行时**: 需要 `gstreamer1.0-plugins-good` (rtspsrc / rtp depay)、
  `gstreamer1.0-plugins-base` (audioconvert 等)、`gstreamer1.0-alsa` (alsasink);
  AAC 扬声器播放另需 `gstreamer1.0-libav` (`avdec_aac`)。
  用 `gst-inspect-1.0 rtspsrc` 等逐个验证,缺元件时程序以
  `GstStreamError::Init` 报错并指明元件名。
- **Windows 开发机调试**: 装 GStreamer 官方 MSVC runtime + devel 两个 MSI,
  把 `C:\gstreamer\1.0\msvc_x86_64\bin` 放到 PATH **最前** (自带 pkg-config.exe
  必须优先),然后 `cargo build -p media_talk_rust` 即可。
- **交叉编译 (WSL2/Docker 内)**: sysroot 含 `libgstreamer1.0-dev` 与
  `libgstreamer-plugins-base1.0-dev` (可直接用目标板 rootfs),然后:

```bash
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR=/path/to/rk356x-sysroot
export PKG_CONFIG_PATH=$PKG_CONFIG_SYSROOT_DIR/usr/lib/aarch64-linux-gnu/pkgconfig
cargo build --release --target aarch64-unknown-linux-gnu
```

板端扬声器播放摄像机现场声音 (G.711/AAC 管线内解码):

```bash
media_talk_rust serve --rtsp-url "rtsp://..." --audio-out hw:0,0
```

断流自动重连默认开启: bus ERROR/EOS/RTSPSrcTimeout 后按 1s→30s 指数退避
重建整条管线,无限重试; 401 认证失败不重试直接标记 `Failed`。

## 架构

```text
+----------+   UDP/Multicast   +----------------+   UDP/Unicast  +-----------+
|  ONVIF   |  WS-Discovery    | ws_discovery    |                |   IP      |
| Camera ──┼─────────────────▶│ probe loop      │                |  network  |
|          |  3702            +----------------+                │           │
+----------+                   │ xaddr + auth    │                │           │
                              ▼                  ▼                │           │
                              +------------------+   RTSP        │           │
                              │ DeviceManagement │   ───────────▶ +-----------+
                              │ (GetProfiles,    │
                              │  GetStreamUri)   │   OPTIONS/DESCRIBE/SETUP/PLAY
                              +------------------+
                                            │
                                            ▼
+----------+    EncodedPacket    +-----------+    DecodedFrame    +-------------+
|  rtspsrc | ───────────────────▶| Hardware  | ──────────────────▶|  fMP4 muxer |
|  depay   |  ipcam-gst (gst)   | Decoder   |  ipcam-core        | (web-display)|
|  appsink |                    |  (MPP)    |                    | + axum + WS |
+----------+                    +-----------+                    +------+------+
                                                                         │
                                                                         ▼
                                                                  +------+------+
                                                                  |  Browser    |
                                                                  |  MSE/Player |
                                                                  +-------------+
```

**运行时特性:**

- **发现层** — `ipcam-discovery` 在每块非 loopback IPv4 网口分别绑 UDP socket
  发 multicast probe,合并所有 ProbeMatch;带凭据时再并发去做 `GetProfiles`
  验证账号可读。
- **拉流层** — `ipcam-gst` 用 GStreamer `rtspsrc` 动态分流 +
  depay/parse + appsink 回调,音视频统一走管线;断流自动退避重连。
- **解码层** — `hw-decode` 板端用 Rockchip MPP (目标板 FFI 由 `mpp-bindgen`
  子命令板子上生成),其它平台走 `SoftwareDecoder` stub;通过 `Decoder` trait
  抽象。
- **呈现层** — `web-display` 把 NAL 拼成 access unit 后整组写进 `mdat`
  (这是 MSE H.264 唯一接受的样本格式),`init segment` 走 `avcC` 自动嵌
  SPS/PPS,WebSocket 推流。
- **视频处理链路** — `rtp_send`（SIP 发送前）、`rtp_recv`（SIP 接收 tap 分支）、
  `ingest`（RTSP 拉流 tap 分支）三处均使用 `videoconvert + videoscale +
capsfilter`，但目的不同、不构成重复：`rtp_send` 在编码前统一 I420 方像素
  - 限宽防门口机黑屏；`rtp_recv`/`ingest` 在解码后转 RGBA + 限宽省 Slint
    纹理上传带宽。三路数据流不同（GST Па/BGR 域 vs 编码域），GStreamer 元件链
    各司其职。限宽时必须同步锁 `pixel-aspect-ratio=1/1`，否则 videoscale
    只压宽度导致画面变形（踩坑记录见 `docs/pitfalls.md`）。

## OpenSpec 工作流

1. `/opsx:explore` — 探索项目并梳理项目框架
2. `/opsx:propose <name>` — 提议变更,会生成 `proposal.md` / `design.md` /
   `tasks.md` / `specs/**/*.md`
3. `openspec validate <name> --strict` — 严格校验
4. `/opsx:apply <name>` — 按 tasks 清单逐项实现
5. `/opsx:archive <name>` — 变更归档

## 常用命令

1. 没有摄像头的情况下用本地视频替代, 发送音视频

```shell
cargo run --release --bin media_talk_rust gui --video-src file:./assets/oceans.mp4 --audio-src file:./assets/oceans.mp4 --server 192.168.2.113:5060 -u 1003 --local-ip 192.168.2.109
```

2. 用 Docker 镜像重编板端二进制并取出 (详见 Quickstart 3)

```shell
docker build --network host -f Dockerfile.rk3566 -t media_talk_rust:rk3566 .
docker create --name media_talk_tmp media_talk_rust:rk3566 \
  && docker cp media_talk_tmp:/media_talk_rust dist/media_talk_rust \
  && docker rm media_talk_tmp
file dist/media_talk_rust   # ARM aarch64
```

## 已知问题

1. [x] **RTSP Digest 鉴权** — 已实现 (7.8.1)。`RtspConfig::with_credentials(u,p)`
       传入凭据;`send_method` 收到 401 + `WWW-Authenticate: Digest ...` 时按
       RFC 7616 计算 `HA1/HA2/response` 自动重发原请求,覆盖 qop=auth 与无 qop
       两种形态。
2. [ ] **暂停** — 当前实现 `OPTIONS / DESCRIBE / SETUP / PLAY / TEARDOWN`,
       仍未实现 `PAUSE`。
3. [x] **音频** — 板端扬声器支持 G.711/AAC; 网页播放已改走 WebRTC/Opus,
       浏览器可接收音频。旧 fMP4 音轨不再是当前播放路径。
4. [x] **重连** — `gst` 路径下 bus ERROR/EOS 触发指数退避整管线重建 (1s→30s,
       默认无限); 旧自研 `play_loop` 已随 T018 退役删除。
5. [ ] **MPP FFI** — dev 主机上是 decoder stub; `mpp-bindgen` 目前也只打印
       stub 提示,尚未真正生成板端 FFI 绑定。
6. [x] **H.265** — 当前 WebRTC 链路已支持 `rtph265depay + h265parse`,
       本地 tap 解码使用 `avdec_h265`; 旧 fMP4 复用器不再是当前播放路径。
7. [ ] **WebRTC / metrics / `/api/sessions` 鉴权**
   - [x] WebRTC — 已由 `webrtcsink` 和浏览器 WebRTC 客户端实现。
   - [ ] metrics 与 `/api/sessions` 鉴权 — 仍未实现。
8. [ ] **电话拨打一段时间会自动挂断** — 尚未确认修复,需要按实际通话日志定位。
9. [x] **拨打时本端无画面和声音** — 已通过共享 GSocket 实现对称 RTP
       (commit `e7f87f9`),保证 SDP 声明端口、发包源端口和监听端口一致;
       `ipcam-sip/tests/self_call.rs` 覆盖双向音视频接收。
10. [x] **分析 commit `e7f87f9`** — 根因、互通条件与实现已记录在
        `docs/pitfalls.md` 的“对称 RTP: udpsrc/udpsink 必须共享 socket”。
11. [x] **UI 框架与 GUI 启动参数整合** — `call-ui/src/sip_settings.rs`
        的 `resolve` 已实现 CLI 参数优先,缺省读取 kv 配置,再回退内置默认值。
12. [ ] **通话接收端音画同步** — `rtp_recv` 的视频/音频两路仍各自独立,
        没有引入 `rtpbin` 的 jitter buffer / PTS 对齐机制; 网络抖动时可能出现
        音画错位。发送侧 `udpsink sync=true` 按 PTS 限速,录像可保证 TS 流内
        PTS 正确。机制与各 sink 的 sync 现状见 `docs/av-sync.md`。
13. [ ] **ICE 与 Linphone 互通** — 桌面音频已通,PBX 要 SDP 透传必须关
        `[recording]`; 视频 BUNDLE/双 agent 和手机 component 2/NAT 仍待解决,
        见 `docs/pitfalls.md` 的“SIP + ICE 互通”。
14. [ ] **component 2 与 RTCP 命令解析** — `ipcam-ice` 底层已有 components
        参数,但 GUI 通话仍只用 component 1,RTCP component 2 建链及 RTCP 命令
        解析尚未实现。
15. [x] call-ui下的源码文件有些可以整理到 misc 模块下
16. [x] 通讯录列表头像没居中, 而且按钮没生效, 拨号界面参考280m, 添加联系人的输入框宽度会随着内容边长（0.3.1 已修复输入框宽度、联系人行按钮和头像居中；拨号界面布局继续按 280m 方向调整）
17. [x] 警告提示有bug 目前是全屏, 考虑直接复用toast
18. [x] ContactsCard优化一下 体感上翻找联系人更常用一些 添加联系人改为图标按钮然后点击后出现弹窗添加联系人包含名称和sip id, 然后联系人支持搜索
19. [x] 手动添加ipc功能的输入框不会唤出键盘, 添加联系人点空白不会失去焦点隐藏键盘要点取消才行
20. [x] 屏幕软件盘界面抬升依然有问题, 没被遮盖依然抬升屏幕

## 代码索引 (repowise)

本仓库用 [repowise](https://github.com/repowise-dev/repowise) 建代码索引:
代码图谱 + git 信号 + **模型写的文档页**,并通过 MCP 暴露给 AI agent
(`search_codebase` / `get_context` / `get_answer` / `get_why` / `get_risk`)。

### 日常使用

```shell
repowise status                 # 索引状态 / 页数 / 覆盖率
repowise update                 # 增量更新 (post-commit hook 也会自动跑)
repowise update --full          # 索引 + 文档全量重建 (首次)
repowise search "关键词"          # 混合检索 (全文 + 向量 + 符号)
repowise doctor                 # 健康检查
```

`/.repowise/` 是 gitignore 的本地状态目录,不入库。

### LLM 接入

文档页由模型写。默认走 `opencode` provider(复用本机 opencode 的登录态,
无需另配 key):

```shell
repowise update --full --provider opencode --model minimax-m3/MiniMax-M3.1-Flash --yes
```

`--model` 需指定:opencode provider 的默认模型在本机可能余额不足或受
地域限制,报错形如 `Insufficient balance` / `not available in your country`。

### 嵌入器 (语义搜索)

向量索引决定 `search_codebase` 的语义腿能否命中。本机用的是 **MiniMax
`embo-01`** (1536 维)——它的 `/v1/embeddings` **不是 OpenAI 形状**(要
`texts` 而非 `input`,返回 `vectors` 而非 `data[].embedding`),所以 repowise
内置的 `openai` / `openrouter` embedder 都接不上。

因此装了一个原生插件(`repowise.plugins` entry point,装上即自动发现):

```shell
pip install -e ~/.repowise/plugins/minimax-repowise-embedder
```

仓库 `.repowise/.env` 里选它(该文件 gitignore):

```text
REPOWISE_EMBEDDER=minimax
MINIMAX_API_KEY=sk-cp-...
```

插件自己也会从 `~/.config/opencode/opencode.jsonc` 里找 `sk-cp-` 开头的
key,所以 `MINIMAX_API_KEY` 通常可省。

> **注意**:仓库 `.repowise/config.yaml` 的 `embedder:` 是"谁写的向量表"
> 的 pin —— 读的时候也按它解析,改 pin 而不重嵌,查询向量维度对不上,语义
> 搜索会静默返回空。换了 embedder 就要 `repowise reindex`。
>
> 插件的 entry point 只在**进程启动时**扫一次。装了插件之后,已在运行的
> MCP server 不认识新 embedder,需要重启才生效。
>
> 自定义 embedder 必须实现完整协议:`embed(texts, *, kind="document")`
> (缺 `kind` 会 TypeError,**向量腿静默失效**,只表现为 MCP 返回
> `degraded: ["retrieval:vector"]`),且向量要 L2 归一化(点积才等于余弦
> 相似度)。

## License

仓库内尚未声明 license。所有权保留,在补 `LICENSE` 文件前请勿重新分发。
