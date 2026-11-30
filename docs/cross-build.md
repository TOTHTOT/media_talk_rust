# 交叉编译: 用 Docker 给泰山派 (RK3566) 出 aarch64 二进制

目标板: 泰山派 RK3566 (aarch64, Ubuntu/Debian 系 rootfs, glibc 2.31).
产物: `media_talk_rust` (release, `--features hw-decode`).

## 为什么不用 cargo zigbuild

zigbuild 只解决 C 链接器和 glibc 版本号问题, **不带 sysroot**.
本项目无条件依赖 GStreamer (ipcam-gst), `glib-sys` 的 build script
要跑 pkg-config 找 aarch64 版的 GLib/GStreamer 开发库, 裸 zigbuild
直接报 `pkg-config has not been configured to support cross-compilation`.
要救 zigbuild 得手工凑一份 arm64 sysroot (deb 解包 + PKG_CONFIG_SYSROOT_DIR),
在 Windows 上路径问题一堆, 不值.

另外 `hw-decode` 目前还是 stub (`hardware-decode/src/lib.rs` 的 MPP FFI
未绑定, submit 返回 NotImplemented), 构建期**不需要** Rockchip MPP
头文件, 唯一的外部 C 依赖就是 GStreamer + ALSA.

## 方案: ARM 主机 + Docker 原生编译

构建机是 Mac M4 mini (ARM). Docker 跑 linux/arm64 容器在 Apple Silicon
上是**原生执行**, 没有 QEMU 模拟损耗 — 等于找了台 aarch64 Linux 机器
直接 cargo build, 不需要任何交叉工具链.

镜像选 `arm64v8/ubuntu:20.04`: glibc 恰好是 2.31, 和目标
`aarch64-unknown-linux-gnu.2.31` 天然对齐, 不用 zigbuild 压版本.

Dockerfile 在仓库根目录: [Dockerfile.rk3566](../Dockerfile.rk3566).

### 完整流程 (Mac 侧)

```bash
# 0. Docker Desktop 要处于运行状态 (CLI 不在默认 PATH):
export PATH="/Applications/Docker.app/Contents/Resources/bin:$PATH"

# 1. 基镜像 (国内拉不动 Docker Hub, 走 daocloud 镜像再本地 tag):
docker pull docker.m.daocloud.io/arm64v8/ubuntu:20.04
docker tag docker.m.daocloud.io/arm64v8/ubuntu:20.04 arm64v8/ubuntu:20.04

# 2. 构建 (源码整个 COPY 进镜像; 镜像内已换国内源, 见下节):
docker build -f Dockerfile.rk3566 -t media-talk-rk3566 .

# 3. 导出产物:
docker run --rm -v "$PWD/out:/out" media-talk-rk3566 cp /media_talk_rust /out/
```

产物: `./out/media_talk_rust` (ELF aarch64, stripped).

### Dockerfile 里的国内镜像三连

容器在国内网络构建, 三处都要换源, 缺一不可:

| 环节 | 默认 | 换成 | 坑 |
| --- | --- | --- | --- |
| 基镜像 | Docker Hub | `docker.m.daocloud.io` | 直连 auth.docker.io 超时 |
| apt | ports.ubuntu.com | `http://` 清华 ubuntu-ports | **必须 http**, 基础镜像没 ca-certificates, https 必败; arm64 的包在 ubuntu-ports 不是 ubuntu |
| rustup + crates.io | sh.rustup.rs / static.crates.io | rsproxy.cn | rustup-init.sh 也从 rsproxy 拉 |

### 验证产物

```bash
file out/media_talk_rust
# ELF 64-bit LSB pie executable, ARM aarch64, ... for GNU/Linux 3.7.0, stripped
ldd out/media_talk_rust   # 在容器里跑; 期望依赖见下节
```

## GUI (call-ui) 构建

`gui` 子命令 (Slint 通话界面) 在板子上走 KMS 直显, 不需要桌面环境.

### 构建期系统包

slint 的 `backend-linuxkms-noseat` 需要以下 dev 包 (已加进
Dockerfile.rk3566 的 apt 段; 手工搭构建环境时照这份装):

```bash
sudo apt install -y libgbm-dev libxkbcommon-dev libudev-dev libinput-dev libfontconfig-dev
```

屏幕键盘中文输入还需要 `librime-dev` (头文件 + 链接 librime) 和
`librime-data-luna-pinyin` (月拼音词库), 见下节.

`libfontconfig-dev` 是 slint kms 路径经 `yeslogic-fontconfig-sys` 引入的
字体查找依赖, build script 用 pkg-config 找 `fontconfig.pc`, 容器里缺它
cargo build 必败 (focal 仓库里有这个包).

Slint 1.19 的 linuxkms 输入后端还要求 libinput >= 1.19 (滚动事件 API);
focal 仓库只有 1.15, 直接链接会报 `libinput_event_pointer_get_scroll_value*`
undefined reference. Dockerfile 因此在容器内源码安装 libinput 1.19.2,
保持 Ubuntu 20.04 / glibc 2.31 不变; 手工搭建环境时也要升级, 只装 focal 的
`libinput-dev` 不够. 发布包的 ldd 闭包会带上新版 `libinput.so.10`.

用 noseat 而不是 `backend-linuxkms`: Ubuntu 20.04 (focal) 仓库里没有
`libseat-dev` (最早 jammy 才有), 完整版后端在 focal 上装不齐依赖.
noseat 不走 libseat, 代价是进程要自己拿 DRM master — root 或
systemd unit 里 `AmbientCapabilities=CAP_SYS_ADMIN`; 板上本来就是
root 部署, 无额外成本.

### 屏幕键盘中文输入 (librime)

屏幕键盘的中文拼音输入内嵌系统 librime (`call-ui/src/keyboard/rime.rs`,
仅 linux 编译, `#[link(name = "rime")]` 直链):

```bash
sudo apt install -y librime-dev librime-data-luna-pinyin
```

- rime 数据目录默认 `/usr/share/rime-data`, Ubuntu focal 的
  `librime-data-luna-pinyin` (源包 brise) 正好装在这里 (Debian 新版
  叫 `rime-data-luna-pinyin`); 用自定义词库路径时设环境变量
  `RIME_DATA_DIR` 覆盖 (rime.rs 代码内默认值 + env 优先)
- 首次启动 librime 会做一次部署 (maintenance), 可能阻塞数秒; 之后
  会话懒加载, 不占启动时间
- 内存占用约 30-60MB (拼音引擎 + 词库), 嵌入式场景按需评估

### ICE 通话验证 (libnice)

ICE 通话的 `nicesink`/`nicesrc` 元件来自 libnice, 构建与运行分两包:

```bash
# 构建期 (Dockerfile.rk3566 的 apt 段已含):
sudo apt install -y libnice-dev
# 运行期: gstnice 插件 + libnice 共享库
sudo apt install -y gstreamer1.0-nice libnice10
```

- 部署后先在板上 `gst-inspect-1.0 nicesink` 确认插件存在; 泰山派镜像
  可能裁剪 gst 插件, 缺则按上面运行期包 apt 安装
- Windows 开发机无需另装: GStreamer msvc 捆绑包自带 `nice.lib` +
  `nice-10.dll`, 链接直接可用

无头连通性测试工具 (双机对连, 不需要 GUI):

```text
# 构建 (example 目标, 与 GUI 同一套交叉编译)
docker run --rm -v "$PWD":/src -w /src dnake-rk3566-builder \
  cargo build --release --example ice_probe --features signal --target aarch64-unknown-linux-gnu
# 板上与电脑各跑一个实例 (电脑侧用本机 cargo 出本机二进制):
./ice_probe --sig ws://电脑IP:9000 --room board-test
```

### feature 开关

- `call-ui` crate: feature `kms` = `slint/backend-linuxkms-noseat` +
  `slint/renderer-software` (见 `crates/call-ui/Cargo.toml`)
- `media_talk_rust` 转发: `kms = ["call-ui/kms"]`, 构建命令
  `cargo build --release -p media_talk_rust --features hw-decode,kms`
  (Dockerfile 已带; 不能用 `--features call-ui/kms` 直接跨包指定)

### 运行时: SLINT_BACKEND 选择渲染器

```bash
SLINT_BACKEND=linuxkms-software ./media_talk_rust gui -u 9999 --server 192.168.11.17:5062
```

- `linuxkms-software` (优先): 纯 CPU 渲染, 不依赖 GPU/EGL, RK3566 最稳
- `linuxkms-femtovg` (备选): GPU 加速, 需要 GPU/EGL 驱动可用; 板子
  Mali 驱动不齐时会起不来
- 运行时还需要板上有 gbm/xkbcommon/udev/input/fontconfig 的运行库
  (装对应 `-dev` 包的系统一般已带; 精简 rootfs 需补
  `libgbm1 libxkbcommon0 libudev1 libinput10 libfontconfig1`)

### SIP 通话 ICE (可选, 默认关闭)

```bash
# 开启: offer/answer 带标准 ICE 属性, 媒体走 nicesink/nicesrc
SLINT_BACKEND=linuxkms-software ./media_talk_rust gui -u 9999 \
  --server 192.168.11.17:5062 --ice

# 指定 STUN (缺省 stun://stun.miwifi.com:3478; 传空串仅 host 候选)
SLINT_BACKEND=linuxkms-software ./media_talk_rust gui -u 9999 \
  --server 192.168.11.17:5062 --ice --stun "stun://stun.miwifi.com:3478"
```

- ICE 媒体链按 SDP 协商结果动态取 PT: 音频必须是 Opus (Linphone 常用
  96, 本端 offer 用 111), 视频可选 H264 (PT 可能是 96/97); 对端
  audio-only 时只建音频 agent, 不再要求视频
- 对端没有 ICE / 没有 Opus / 端口不可用会自动回退普通 RTP
- 目标板需要 GStreamer `nicesink`/`nicesrc` (gst-plugins-bad) 与
  libnice 运行库; 缺库时发起端回退普通 RTP, 被叫端不会回 ICE
- 当前 ICE agent 只有 component 1; Linphone 默认 offer 没有
  `a=rtcp-mux` 时会要求 component 2, 需要开 Bundle mode/rtcp-mux,
  或后续补 component 2
- 非 Linux 的 ICE 音频接收走 `autoaudiosink` (`AudioRecv::Auto`);
  音频发送源支持 Mic/File/Rtsp, `LocalCamera` 不是合法音频源

### 退路: winit + weston

linuxkms 后端在 slint 里仍是实验特性, 若编译或运行不过, 退路是板子装
最小 weston, 然后 `SLINT_BACKEND=winit-femtovg` 跑 (winit 后端是默认
feature, 不需要 kms 编译开关). 这里只记方案, 不实现.

## 板端运行时依赖

二进制是动态链接, 泰山派上只需运行库 (不用 dev 包):

```bash
sudo apt install -y libgstreamer1.0-0 \
    gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
    gstreamer1.0-libav gstreamer1.0-nice gstreamer1.0-alsa libasound2
```

缺元件时程序以 `GstStreamError::Init` 报错并指明元件名, 可用
`gst-inspect-1.0 <元件名>` 逐个核对 (README 运行时依赖一节有清单).

## 部署 (README §3 的泰山派版)

```bash
scp out/media_talk_rust root@<泰山派>:/usr/local/bin/
scp media_talk_rust.service root@<泰山派>:/etc/systemd/system/
ssh root@<泰山派> '
  useradd --system --home /var/lib/media_talk_rust --shell /usr/sbin/nologin mediatalk
  systemctl daemon-reload
  systemctl enable --now media_talk_rust
  journalctl -u media_talk_rust -f
'
```

## 附: Windows Git Bash 调远程 Mac 的坑

从本仓库的 Windows 开发机用 paramiko 驱动 Mac 时, **单独的绝对路径参数**
会被 MSYS 路径转换吃掉: `put local /Users/yyy/file` 里的远程路径会被改写成
`C:/Program Files/Git/Users/yyy/file`, 服务端报 ENOENT. 绕法: 把路径写进
Python 脚本字符串里 (不参与参数转换), 或给命令加 `MSYS_NO_PATHCONV=1` 前缀.

## 发布打包: 自包含运行环境 (客户机零安装)

上面是"把二进制弄出来"的开发流程; 对外发布用**自包含包**: 运行库
(gstreamer/glib/librime/libav + kms 栈)、gst 插件白名单、拼音词库、
中文字体全打进包, 客户机不需要 apt 装任何东西.

### 设备端 (scripts/package-rk3566.sh + install-rk3566.sh)

打包脚本**在构建容器里跑** (所有 .so 的原产地), ldd 递归收集二进制 +
每个 gst 插件的依赖闭包, 板子系统自带的 glibc 族跳过; 插件按白名单
拷 (名单与代码里 `ElementFactory::make` 的元件清单同步维护, 见脚本
头注释), 装不到的gst版本自动按存在性过滤 (1.16 的 videoconvert/
videoscale 与 1.20+ 的 videoconvertscale 都列着, 谁存在拷谁):

```bash
docker build -f Dockerfile.rk3566 -t media-talk-rk3566 .
mkdir -p dist
docker run --rm -e RELEASE_VERSION=1.2.3 -v "$PWD/dist:/out" \
    media-talk-rk3566 bash /src/scripts/package-rk3566.sh
```

板端安装 (root, 幂等可重复执行 = 覆盖升级):

```bash
tar xzf media_talk_rust-1.2.3-rk3566-aarch64-glibc2.31.tar.gz
cd media_talk_rust-1.2.3-rk3566-aarch64-glibc2.31
sudo sh install.sh        # 库进 /opt/mediatalk, ldconfig, 装 service
```

包内 service 副本已注入 `GST_PLUGIN_PATH` /
`GST_PLUGIN_SCANNER` / `GST_REGISTRY` 三个环境变量 (仓库原文件
保持手装场景不变, 打包时用 sed 改副本). 拼音词库合并到
`/usr/share/rime-data` (rime.rs 默认路径), 字体合并到
`/usr/local/share/fonts` 后 `fc-cache`.

注意: **glibc 下限 2.31** (容器是 ubuntu 20.04, 包名里已标), 客户
rootfs glibc 更低会起不来; 已知 focal 的 gst 是 1.16, 没有 webrtcsink
(web 显示功能), 板端若要用需换 gst >= 1.20 的 rootfs 或另行处理.

### Windows (scripts/package-windows.ps1)

官方 MSI 装 runtime+devel 后 `cargo build --release`
(`RUSTFLAGS="-C target-feature=+crt-static"` 静态链 CRT, 免 vcredist),
脚本拷 bin 下全部 gstreamer DLL (宁可多带不可漏) + 同一份插件白名单
+ `gst-plugin-scanner.exe` + `run.bat` (设好 GST_PLUGIN_PATH) +
LGPL 归属声明, 打成 zip:

```powershell
powershell -File scripts/package-windows.ps1 -Version 1.2.3
```

绿色 ZIP 与安装版共用同一份运行库目录。安装 NSIS 后生成当前用户安装版：

```powershell
powershell -File scripts/package-windows-installer.ps1 -Version 1.2.3
```

输出 `media_talk_rust-1.2.3-windows-x86_64-setup.exe`。默认安装到
`%LOCALAPPDATA%\Programs\MediaTalk`, 无需管理员权限; 开始菜单通过最小化的
`run.bat gui` 启动。卸载默认保留 `%APPDATA%\media_talk`, 用户勾选"同时删除
用户数据"时才删除配置、通讯录和通话记录。CI 使用
`scripts/verify-windows-installer.ps1` 分别验收默认保留和选择删除两条路径。

### GitHub Actions (推荐长期方案)

打包流在 [release.yml](../.github/workflows/release.yml): 手动触发
(可填版本号) 或打 `v*` tag, 两个 job 并行 —— rk3566 走上面同一套
Docker + 容器内打包脚本, windows 装官方 MSI (版本号在工作流 env
`GST_WINDOWS_VERSION`) 后打包. 产物名带平台和版本:
`media_talk_rust-<ver>-rk3566-aarch64-glibc2.31.tar.gz`,
`media_talk_rust-<ver>-windows-x86_64.zip` 与
`media_talk_rust-<ver>-windows-x86_64-setup.exe`, 进 Artifacts; 打 tag
时由 release job 统一挂到同名 GitHub Release.

和 Mac 构建的差异:

- runner 直连 Docker Hub, 基镜像不用 daocloud 预拉
- Dockerfile 里的国内源 (tuna/rsproxy) 在 CI 上也能用, 不拆两套
- glibc 版本由容器里的 ubuntu:20.04 保证, 与 runner 宿主 (24.04,
  glibc 2.39) 无关 — 这正是用容器而不是直接在 runner 上 cargo build
  的原因
- 私有仓库的 arm runner 计费, 届时退回 Mac 构建即可 (本机跑的
  打包脚本与 CI 是同一个, 无差异)
