## Why

手机 Linphone 默认 offer 不带 `a=rtcp-mux`，而是 `a=rtcp:<port>` + component 2 候选；当前 `IceConfig { components: 1 }` 只建 component 1，手机侧连通检查失败，表现为 `ICE connectivity check failed (peer unreachable)`。客户手机不好统一改 Bundle mode，兼容性必须由本端承担。

桌面 Linphone 的 Bundle 模式会带 `a=rtcp-mux`；当前代码会镜像 mux，但 agent 仍只有 component 1，RTCP 虽然到了 RTP 同端口，却没有人把它接到同步/反馈路径。与此同时，接收管线仍是裸 `udpsrc → depay`，没有 jitterbuffer、没有 RTCP SR，音视频两路 PTS 各以首包为零点；发送管线也没有 RTCP SR，对端无法对齐我们发出的音视频。

本 change 把 SIP/ICE 的媒体传输收口成一个明确的 transport 模型：按对端 offer 选择 mux / component 2，用 `rtpbin` 统一接收与同步，用 `funnel` 完成发送侧 RTP+RTCP 合流；本期做 PLI/FIR、发送侧 SR 和真 BUNDLE，NACK/RTX 与 TURN 后置。

对应 README 已知问题第 12、13、14 项。

## What Changes

- 新增按 m-line 的 `TransportSpec`：`rtcp_mux`、`rtcp_port`、`mid`、`bundle_group`、`rtcp_fb`、`ssrc`。MUST NOT 再用整个 offer 一个 `rtcp_mux: bool`。
- ICE 双模式：
  - 对端 `a=rtcp-mux`：agent `components=1`，`nicesrc(1)` 的混流直接进 `rtpbin.recv_rtp_sink`。
  - 对端非 mux：agent `components=2`，component 1 跑 RTP、component 2 跑 RTCP；answer 带 `a=rtcp:<port>` 与 component 2 候选。
  - 主叫默认发非 mux offer（已定）；mux 只在被叫 answer 中按 offer 镜像。
- `IceAgent` 增加按 component 的收发/状态：
  - `send_on(component, data)` 或等价的 component 参数；
  - `attach_recv_on(component, f)` 供测试/RTCP 使用；
  - `IceState` 按 component 汇总，MUST NOT 任一路 Connected 就整体 Connected、任一路 Failed 就整体 Failed。
- `ipcam-ice/src/sdp.rs`：
  - 保留 component 2 候选，不再只过滤 `component == 1`；
  - `media_endpoint` 按 component 取端口；
  - 生成/解析 `a=rtcp:<port>`。
- 接收侧改用 `rtpbin`：
  - mux 流直接进 `recv_rtp_sink`；`rtpsession` 会把 RTCP 识别出来；
  - 必须额外请求一个空的 `recv_rtcp_sink`（可接 `fakesink`），否则 `rtpbin` 不建立 `sync_src` 路径，SR 只更新统计、不做 NTP 对齐；
  - 开 `ntp-sync=true`、配置 `latency`，视频 caps 补 `clock-rate=90000`；
  - ICE 路径的 tap 从 `sync=false` 改为 `sync=true`（或带 PTS 的 UI 调度，二选一）。
- 发送侧改用 `rtpbin` + `funnel`：
  - `send_rtp_src_N` 与 `send_rtcp_src_N` 接通用 `funnel`，再进一个 `udpsink`/`nicesink`；
  - MUST NOT 用 `rtpfunnel` 合 RTCP（只收 RTP，会释放 RTCP pad）；
  - 发送侧产生 SR；收发放进同一个 `rtpbin` session，PLI/FIR 的上游 `GstForceKeyUnit` 才能到编码器。
- RTCP 反馈（本期只做 PLI/FIR）：
  - PLI/FIR：SDP `a=rtcp-fb`，收到 PLI/FIR 让编码器出关键帧；检测到丢包时向对端发 PLI。
  - NACK/RTX 本期不做；`rtprtxsend` / `rtprtxreceive` / `rtpstorage` + SDP RTX PT 留作后续 change。
- TURN：本期不做；跨 NAT 场景留作后续 change（`IceConfig` TURN + relay 候选）。
- 真 BUNDLE：本期做（阶段 F）。单 agent + 单 5-tuple + 一个 `rtpbin` session 跑多 SSRC/PT；发送侧 `rtpfunnel` 合多路 RTP。阶段 F 落地前 answer MUST NOT 声明 `a=group:BUNDLE`，让对端退化；落地后 answer MUST 带 group 与 mid。
- 非目标：
  - 不写自定义 RTP/RTCP 拆包元素、RTCP 解析器、SSRC/PT 解复用或 jitterbuffer；这些用 GStreamer 现成实现。
  - 不引入 DTLS/SRTP；当前是明文 RTP/ICE。
  - 不改 SIP 注册状态机、不改注册身份热重载。
  - 不重做通话 UI；只补状态/统计/错误提示。
  - NACK/RTX 本期不做；TURN 本期不做；编解码只支持 Opus + H264/H265，PCMU/PCMA 另开范围。

## Decisions (2026-12-04)

- 主叫 offer：默认非 mux（component 2）；mux 只做被叫 answer 镜像。
- NACK/RTX：本期不做，只做 PLI/FIR。
- 真 BUNDLE：本期做（阶段 F）。
- TURN：本期不做，后置。
- 发送侧 RTCP SR：必须。
- 门口机只走 SIP；ICE 只用于手机通话。
- 编解码：门口机 SIP 走 PCMU/H264；ICE 本期只支持 Opus + H264/H265；ICE 的 PCMU 后续再评估。

## Capabilities

### New Capabilities

- `sip-ice-media-transport`: 按 m-line 解析/生成传输属性，mux 与 component 2 双模式，主叫/被叫 offer-answer 策略，component 状态，真 BUNDLE 的单 agent/单 5-tuple 收发模型。
- `rtp-av-sync`: `rtpbin` 接收拓扑、mux 流入口、空 `recv_rtcp_sink` 的同步路径、jitterbuffer/latency/ntp-sync、视频 clock-rate、发送侧 SR、tap 的 sync 语义。
- `rtcp-feedback`: SDP `a=rtcp-fb` 协商，PLI/FIR 的收发与关键帧触发；本期不做 NACK/RTX。

### Modified Capabilities

- `ice-calling`: 修正旧的“视频 component 1 / 音频 component 2、固定 PT 96/111、不协商”描述，改为“每路媒体独立 agent；RTP component 1，RTCP 按 mux 走 component 1 或非 mux 走 component 2；PT 按 SDP 协商”。

## Impact

- 受影响 crate：
  - `ipcam-ice`：`agent.rs`（component API/状态）、`sdp.rs`（component 2、`a=rtcp`）、`blob.rs`（候选展示）。
  - `call-ui`：`session/ice.rs`（双模式、端口、answer）、`session/types.rs`（RTP/RTCP socket、端口对）、`session/incoming.rs` / `outgoing.rs`（传输快照）、`media/ice.rs`（媒体句柄）。
  - `ipcam-gst`：`rtp_recv/receiver.rs`、`rtp_recv/config.rs`（`rtpbin`/SR/jitterbuffer）、`ice_media.rs`（`nicesrc(2)`/`nicesink(2)`、收发统一）、`rtp_send/*`（send session + funnel + SR）。
  - `ipcam-sip`：`sdp.rs` / `negotiate.rs`（`a=rtcp`、`rtcp-fb`、BUNDLE 属性；如走类型化 SDP）。
- 测试：
  - SDP fixture：手机默认（无 mux + component 2）、桌面 Bundle（mux + group）、普通 RTP、mux-no-ICE、audio-only。
  - headless：component 2 环回、mux 接收/发送、SR/PTS 对齐、PLI→关键帧、BUNDLE 单 session 多 PT。
  - 真机：Android 默认 offer、桌面 Linphone Bundle 开关、PBX 关/开 recording、BUNDLE 通话。
- 风险：
  - 双模式把传输分支翻倍；SDP 解析错误会把通话打回普通 RTP 或直接失败。
  - `rtpbin` 的 mux 接收是隐式行为，必须用回归测试钉住。
  - 空 `recv_rtcp_sink` 会产生 `Got data flow before segment event`，需要补 segment 或安静源。
  - GStreamer 1.24.13 与开发机 1.28.6 行为可能不同，板上必须复核。
  - 编解码矩阵：本期只支持 Opus + H264/H265；客户设备若有 PCMU 需另开范围。
