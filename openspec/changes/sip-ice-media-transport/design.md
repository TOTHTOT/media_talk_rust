## Context

### 现状

SIP 通话和 ICE 通话目前是两套媒体管线：

```text
SIP/RTP:
  udpsrc(video) → rtph264depay → h264parse → avdec_h264 → tap / sink
  udpsrc(audio) → rtppcmxdepay → mulaw/alawdec → autoaudiosink
  发送: rtph264pay → udpsink；没有 RTCP，没有 SR

ICE:
  nicesrc(1) → depay → decode → tap（tap 显式 sync=false）
  发送: nicesink(1)；没有 RTCP，没有 SR
  IceConfig.components = 1
```

关键缺口：

- `call-ui/src/session/types.rs` 只绑 RTP socket，`RtpPorts` 没有 RTCP 端口。
- `ipcam-ice/src/sdp.rs::apply_ice_line` 只保留 `component == 1` 的候选；`media_endpoint` 也不区分 component。
- `call-ui/src/session/ice.rs::parse_offer_transport` 把 `a=rtcp-mux` 解析成整个 offer 一个 bool，再镜像到每条 m-line；没有 `a=rtcp:<port>`。
- `ipcam-gst/src/ice_media.rs` 的 `COMP = 1`，`nicesrc/nicesink` 只用 component 1；`IceState` 忽略 component。
- `rtp_recv/config.rs` 只有 RTP 端口；接收头是 `udpsrc → depay`，没有 jitterbuffer/SR。
- `rtp_send` 是 `payloader → udpsink`，没有 `rtpbin`，不产生 SR；PLI/FIR 没有去处。
- README 已知问题第 12（音画同步）、13（Linphone 互通）、14（component 2/RTCP）尚未完成。

### 已验证事实（2026-12，GStreamer 1.28.6；1.24.13 源码核对）

这些结论是本次设计的地基，MUST 保留在实现和回归测试里。

#### 1. `rtpbin` 能直接接收 RTP/RTCP 混流

`rtpsession.c::rtp_session_process_rtp` 在 `update_packet_info` 失败时会转 `rtp_session_process_rtcp`：

```c
if (!update_packet_info(...)) {
  GST_DEBUG ("invalid RTP packet received");
  return rtp_session_process_rtcp (sess, buffer, ...);
}
```

1.28.6 实测日志（RTCP SR 直接发到 `rtpbin.recv_rtp_sink`）：

```text
update_packet: invalid RTP packet received
rtp_session_process_rtp: invalid RTP packet received
rtp_session_process_rtcp: received RTCP packet
rtp_session_process_sr: got SR packet: SSRC ...
```

1.24.13 源码同样有这条 fallback。**不需要自己写 RTP/RTCP 拆包元素。**

#### 2. 发送 mux 用通用 `funnel`，不要用 `rtpfunnel`

本机实测可用拓扑：

```text
rtpbin.send_rtp_src_0 ─┐
                       ├─ funnel ─ udpsink/nicesink（单端口）
rtpbin.send_rtcp_src_0 ┘
```

对端 `rtpbin.recv_rtp_sink` 能收到 SR，日志出现 `received RTCP packet` / `got SR packet`。

`rtpfunnel` 实测失败：它只接受 RTP，RTCP request pad 会被释放，日志：

```text
gst_rtp_session_release_pad:<rtpsession0> releasing pad rtpsession0:send_rtcp_src
gst_rtp_session_send_rtcp:<rtpsession0> not sending RTCP, no output pad
```

对端收不到 SR。**发送 mux 一律用 `funnel`。**

#### 3. mux 接收要让 SR 参与 NTP 对齐，必须请求一个空的 `recv_rtcp_sink`

只把混流送进 `recv_rtp_sink` 时，`rtpsession` 能解析 SR，但 `sync_src` 没有 output pad，`rtpbin` 不会调用 `gst_rtp_bin_associate`，SR 只更新统计。

请求一个空的 `recv_rtcp_sink`（可接 `fakesink` 或空源）后，日志出现：

```text
gst_rtp_bin_associate: Doing NTP sync
Calculated ts-offset +0:00:00.180507990 for SSRC ...
stream_set_ts_offset: ts-offset 180507990, prev 0
```

注意：这个 `recv_rtcp_sink` 是 GStreamer 内部 pad，**不是网络上的 component 2**。mux 时 RTCP 实际仍从 component 1 进来；空 pad 只是为了建立 `sync_src` 路径。

空源会报：

```text
Got data flow before segment event
```

不影响 `ts-offset`，但正式实现要补一个 segment 事件，或接一个安静的 RTCP 源，避免日志污染。

#### 4. PLI/FIR 在同一 session 内能到编码器

在同一 `rtpbin` session 里，PLI 从 `recv_rtcp_sink` 进入后：

```text
videoencoder: force-key-unit event
x264enc: Output keyframe
```

说明 `rtpsession` 会把 PLI/FIR 转成上游 `GstForceKeyUnit`。发送和接收分属两个 pipeline 时，这个事件没有去处。

#### 5. component 2 数据面

`ipcam-gst` 新增测试 `ice_media::tests::nice_component2_moves_rtcp_bytes`：
两个 `IceAgent(components=2)` 环回，A 侧 `appsrc(application/x-rtcp) →
nicesink(2)` 与 `nicesrc(2) → appsink`，B 侧 `attach_recv_on(2)` /
`send_on(2)`；两个方向都收到 `rtcp-ping`/`rtcp-pong`，且两侧
`selected_pair(2)` 都非空。说明 component 2 的 `nicesink`/`nicesrc`
可以直接承载 RTCP，不需要额外拆分。

#### 6. 主动发 PLI 不是自动的（0.9 spike 结论）

`rtpjitterbuffer do-lost` 会发 `GstRTPPacketLost`，`rtph264depay request-keyframe`
会向上游发 `GstForceKeyUnit`，但该事件**不带 `ssrc`/`payload`**。
`rtpsession` 的 `request_remote_key_unit` 必须从事件结构里读到这两个字段才会
调用 `rtp_session_request_key_unit`；否则事件只是继续往上游走。

实测：在 depay sink pad 探针里补 `ssrc`/`payload`，再推到
`rtpsession.recv_rtp_src` 的 peer，事件到达了 `recv_rtp_src`，但
1.28.6 仍未观察到 PLI（还需要源 RTCP 地址/发送状态）。
结论：**不能依赖 `rtph264depay request-keyframe` 自动发 PLI**。Phase D
必须实现显式桥接：

- 从最近 RTP buffer/会话拿到 media SSRC + PT；
- 要么补字段后走 `rtpsession` 的 PLI 路径，要么直接构造 RTCP PLI 从发送
  transport 发出；
- 必须用“对端已经发过 RTCP”的用例验证（否则源可能没有 RTCP 地址）。

#### 7. 真实门口机 1002 的 SDP（2026-12-04）

通过本机 rustpbx（192.168.11.17:5062，9999/changeme）呼 1002，返回 200 OK。
用 `--recv-only`（offer `a=recvonly`）且不启动 sender，门口机没有收到本端
RTP；本端仍收到 21 个视频包/4 个音频包。

answer（来自 192.168.11.168）：

- audio: PCMU/8000 + telephone-event/8000，`a=rtcp:6001`
- video: H264/90000，packetization-mode=1，`a=rtcp:6201`
- `a=sendrecv`；**没有 `a=rtcp-mux`，没有 BUNDLE**

影响：

- 已定：门口机只走 SIP 普通 RTP（PCMU/H264），不走 ICE；
  ICE 只给手机用，本期只支持 Opus + H264/H265。
- 它的 `a=rtcp:6001/6201` 正好是 SIP 普通 RTP 非 mux RTCP 的真实测试目标。
- ICE 的 PCMU 后续再评估，不在本期范围。

#### 8. 参考实现

- `rtpbin` 文档明确：多个 RTP session 用 RTCP SR 做同步。
- `webrtcbin` 内部也是 `rtpbin` + `rtprtxsend/rtprtxreceive` + PLI/FIR/NACK，是架构参考；不能直接复用，因为它外层是 DTLS/SRTP。
- `sdpdemux` 是 SDP → RTP session 的参考，不直接用于 SIP。
- `gst-plugins-rs` 没有可直接复用的 RTP/RTCP mux 元素；本 change 不引入自研拆包/解析器。

## Goals / Non-Goals

**Goals:**

- 手机默认 offer（无 mux + component 2）能建立 ICE 媒体，不再要求客户改 Bundle mode。
- 桌面 Linphone Bundle（mux）能建立媒体，并且 RTCP SR 能参与 NTP 对齐。
- 普通 RTP / PBX 媒体锚定场景仍可用。
- 接收侧音画同步：jitterbuffer + RTCP SR + `ntp-sync`；视频/音频共享同一 clock/base_time。
- 发送侧产生 SR；对端能对齐我们发出的音视频。
- PLI/FIR 能触发关键帧；真 BUNDLE 本期落地；NACK/RTX、TURN 后续。
- 所有传输分支都有 SDP fixture 和 headless 回归测试。

**Non-Goals:**

- 不写自定义 RTP/RTCP 拆包器、RTCP 解析器、SSRC/PT 解复用、jitterbuffer。
- 不引入 DTLS/SRTP；当前是明文 RTP/ICE。
- 不改 SIP 注册状态机、不做注册身份热重载。
- 不重做通话 UI；只补状态/统计/错误提示。
- NACK/RTX、TURN 不在本期；真 BUNDLE 本期做。

## Transport Model

### 矩阵

| 信令 | RTCP | BUNDLE | 入口 | ICE components | rtpbin session |
| --- | --- | --- | --- | --- | --- |
| UDP | 独立 `port+1` | 否 | 两个 `udpsrc` | — | 每路媒体一个 |
| UDP | mux 同口 | 否 | 一个 `udpsrc` | — | 每路媒体一个 |
| ICE | component 2 | 否 | `nicesrc(1)` + `nicesrc(2)` | 2 | 每路媒体一个 |
| ICE | mux 同 component | 否 | `nicesrc(1)` 混流 | 1 | 每路媒体一个 |
| ICE | component 2 | 是 | 一个 agent，两个 component | 2 | 整组一个 |
| ICE | mux 同 component | 是 | 一个 agent，一个 component | 1 | 整组一个 |

原则：**一个 5-tuple 对应一个 `rtpbin` session**。非 BUNDLE 时音频/视频各有 5-tuple，所以两个 session；BUNDLE 时整组共用一个 5-tuple，所以一个 session 里跑多个 SSRC/PT。

### 架构

```mermaid
flowchart LR
    SDP["SDP offer/answer<br/>TransportSpec"] --> ING{"Ingress"}
    ING -->|"UDP / ICE 分离"| RTP["RTP"]
    ING -->|"UDP / ICE mux"| MIX["RTP+RTCP 混流"]
    MIX --> RB["rtpbin.recv_rtp_sink"]
    RTP --> RB
    ING -->|"非 mux RTCP"| RC["rtpbin.recv_rtcp_sink"]
    RB --> BIN["rtpbin session<br/>jitterbuffer / ntp-sync"]
    RC --> BIN
    BIN --> OUT["depay / decode / tap"]
```

### SDP 模型

新增按 m-line 的 `TransportSpec`，至少包含：

```rust
struct TransportSpec {
    mid: Option<String>,
    rtcp_mux: bool,
    rtcp_port: Option<u16>,    // 非 mux 时 answer 的 a=rtcp
    bundle_group: Option<String>,
    rtcp_fb: Vec<RtcpFeedback>,// nack pli / ccm fir / nack ...
    ssrc: Vec<u32>,            // BUNDLE/多 SSRC 时可选
}
```

已落地（2026-12-04，Phase 1）：

- `ipcam-sip/src/sdp.rs` 的 `TransportSpec` 已按 m-line 解析/生成；
  `OfferMedia` / `PeerMedia` 各带一个 `transport`，不再有全局 `rtcp_mux`。
- 已覆盖 fixture：手机默认（非 mux + `a=rtcp`）、桌面 Bundle（mux + mid +
  group + rtcp-fb）、真实 1002（PCMU + 非 mux `a=rtcp`）、mux-no-ICE、
  混合 m-line（`call-ui` mirror 测试）。
- `call-ui` 的 `mirror_offer_transport_attrs` 已改成按 m-line 镜像
  `a=mid` / `a=rtcp-mux`；混合 offer 只给 audio 回 mux。
- 仍未接：answer 的本地 `a=rtcp:<port>`（等 Phase A 的 RTCP 端口）、
  component 2 候选注入（Phase A）、真 BUNDLE 的 answer group（Phase F）。

规则：

- `a=rtcp-mux` MUST 按 m-line 解析，MUST NOT 用一个全局 bool 镜像到所有 m-line。
- 非 mux answer MUST 带 `a=rtcp:<本地 component 2 端口>`；只带 `m=` 端口会让对端把 RTCP 发到错误端口。
- 非 mux ICE answer MUST 带 component 2 候选；只保留 component 1 会让手机侧检查失败。
- 未实现真 BUNDLE 前，answer MUST NOT 声明 `a=group:BUNDLE`；对端会退化为每条 m-line 独立传输。
- `a=rtcp-fb` MUST 按 PT 解析/生成；没有协商的反馈类型 MUST NOT 主动发送。
- 编解码 PT MUST 按 SDP 协商结果设置，MUST NOT 写死 96/111。

## Decisions

### D1：按 m-line 的 mux，不走全局开关

`rtcp_mux` 是 m-line 属性；混合 offer（音频 mux、视频不 mux）必须分别处理。当前 `OfferTransport` 的全局 bool 是隐患，先改成 `Vec<TransportSpec>`。

替代方案：整个 offer 只支持一种模式。代价是遇到混合 offer 必须拒绝或猜错，不可取。

### D2：主叫默认发非 mux offer（已定）

非 mux 是 RFC 默认，手机默认就是它；桌面 Linphone 也支持。主叫发非 mux 可以最大化兼容性；mux 只在被叫 answer 里按 offer 镜像。

替代方案：主叫发 mux，少一个 component/端口。代价是手机默认 offer 可能接不住，且需要客户改配置，违背“兼容性由本端承担”的原则。

已定（2026-12-04）：主叫默认非 mux；不增加配置项。

### D3：mux 接收直接用 `rtpbin`，不写拆包器

已验证 `rtpsession` 会识别混流里的 RTCP。`rtpbin.recv_rtp_sink` 直接收混流；不为 mux 写自定义元素，也不引 `rtpdemux`（本机没有）。

替代方案：`appsink → 分类 → appsrc` 或自定义 RTP/RTCP split。只在 `rtpbin` 行为不满足时作为退路；当前不需要。

### D4：mux 接收请求空 `recv_rtcp_sink` 以建立 sync_src

这是 `rtpbin` 的实现细节：`complete_session_rtcp` 才创建 `sync_src` 并连到 `rtpssrcdemux.rtcp_sink`。不请求该 pad，SR 只进统计。

实现上请求 pad 并接 `fakesink`（或留空），不喂网络数据。空源可能报 `Got data flow before segment event`；正式实现补 segment 事件或安静源。

替代方案：自己调用 `rtpsession` 并手接 `sync_src`。代价是重写 `rtpbin` 的内部拓扑，不做。

### D5：发送 mux 用 `funnel`，`rtpfunnel` 只用于多路 RTP

`funnel` 接受 ANY caps，能把 `application/x-rtp` 和 `application/x-rtcp` 合到一个 sink。`rtpfunnel` 只处理 RTP，会释放 RTCP pad。

`rtpfunnel` 仅用于真 BUNDLE 的发送侧：把多路 RTP 合进一个 `rtpbin.send_rtp_sink_0`，再由 `funnel` 把 RTP 与 RTCP 合到一个 `nicesink`。

### D6：一个 5-tuple 一个 `rtpbin` session；收发同 session

- 非 BUNDLE：音频/视频各一个 session。
- BUNDLE：整组一个 session，多 SSRC/PT。
- 发送与接收放进同一个 session：PLI/FIR 的 `GstForceKeyUnit` 才能从接收侧到发送侧编码器；后续 NACK/RTX 也能复用同一 session 的 storage/缓存。

替代方案：收发继续分离，用桥接把 RTCP 反馈转成 `force_keyframe()` 调用。可行但只能覆盖 PLI/FIR，后续 NACK/RTX 仍需要共享 session/storage；不作为主方案。

### D7：component 2 用 `nicesrc(2)`/`nicesink(2)`，状态按 component 汇总

- mux：agent `components=1`，`nicesrc(1)` 混流。
- 非 mux：agent `components=2`，`nicesrc(1)` RTP、`nicesrc(2)` RTCP；发送同理。
- `IceState` 不能再用“任一 component Connected 即整体 Connected”；至少区分 RTP/RTCP，或提供 `component_state(1/2)`。

替代方案：mux 时也建 2 个 component，RTCP 走 component 2。这会让手机默认 offer 的 answer 多出 component 2，和 mux 语义冲突；不做。

### D8：本期只做 PLI/FIR，NACK/RTX 不做

PLI/FIR 的链路已验证：`rtpsession` 解析 → `GstForceKeyUnit` → x264 关键帧。本期补 SDP `a=rtcp-fb` 和发送侧 PLI。

NACK/RTX 需要 `rtprtxsend`/`rtprtxreceive`/`rtpstorage`、RTX PT、发送缓存；工作量大，且取决于对端是否要求。已定（2026-12-04）：本期不做，后续单独立项。

### D9：真 BUNDLE 本期做（阶段 F）；阶段 F 前显式退化

真 BUNDLE 需要单 agent + 单 5-tuple + 收发两侧复用，是最大的一次重构。已定（2026-12-04）：本期做（阶段 F）。阶段 F 落地前 answer 不写 `a=group:BUNDLE`，对端退化为每条 m-line 独立传输；阶段 F 完成后 answer MUST 带 group 与 mid。

### D10：TURN 本期不做

`IceConfig` 增加 TURN URI/凭据，libnice 生成 relay 候选，SDP 透传。TURN 不改变 `rtpbin`/SDP 主体；可与 component 2 并行。已定（2026-12-04）：本期不做，后续单独立项。

### D11：不自己写 RTCP；NACK/RTX 不在本期

`rtpsession` 已经解析 SR/RR/SDES/PLI/FIR/NACK；`rtprtxsend`/`rtprtxreceive`/`rtpstorage` 已实现 RFC 4588。本期只接 PLI/FIR；NACK/RTX 留作后续，不重复造轮子。

## Risks / Trade-offs

- **[双模式分支翻倍]** → `TransportSpec` 用 fixture 驱动；mux/非 mux 各一组 SDP 测试；分支在 ingress 收口，后面的 `rtpbin` 逻辑共用。
- **[`rtpbin` mux 接收是隐式行为]** → 加回归测试：RTCP SR 直接进 `recv_rtp_sink`，断言 `received RTCP packet`/`ts-offset`；升级 GStreamer 时先跑这条。
- **[空 `recv_rtcp_sink` 的 segment 警告]** → 补 segment 事件或接安静源；不把 warning 当失败，但要在日志里可区分。
- **[1.24.13 vs 1.28.6 行为差异]** → 板上复核 mux 接收、`funnel` 发送、`nicesrc(2)`、PLI/FIR；1.24.13 源码已有 fallback。
- **[component 2 端口/SDP 不一致]** → `media_endpoint` 按 component 取端口；answer 的 `a=rtcp` 必须等于 component 2 实际端口；加 SDP round-trip 测试。
- **[发送 mux 的 caps/segment]** → `funnel` 已验证；`nicesink` 仍需 spike；必要时在 `funnel` 前加 capsfilter/queue。
- **[BUNDLE 的 SSRC/PT 路由]** → 一个 session 多 PT 需要 `request-pt-map` 返回正确 clock-rate；先做单 session 双 PT spike。
- **[编解码矩阵]** → 本期只支持 Opus + H264/H265；客户设备若有 PCMU，另开范围。
- **[发送侧 SR 与 pacing]** → `funnel` + `udpsink sync=true` 已验证可用；文件源/非 live 源的 pacing 需复核。

## Migration Plan

按阶段落地，每阶段可独立验证/回滚。

### Phase 0：spikes（不写产品代码）

1. component 2：`IceAgent::new(components=2)` + `nicesrc(2)` 收 RTCP，`nicesink(2)` 发 RTCP；确认 caps 和 per-component 状态。
2. BUNDLE：一个 `rtpbin` session，音频 48k + 视频 90k，`request-pt-map` + `recv_rtp_src` 路由；发送侧 `rtpfunnel` 合两路 RTP。
3. 主动发 PLI：`rtph264depay request-keyframe=true` + jitterbuffer/`rtpbin` 是否把 PLI 发给对端。
4. 1.24.13 板上复核：mux 接收、`funnel` 发送、`nicesrc(2)`、PLI/FIR。
5. `funnel` + `nicesink`（本机只验证了 `udpsink`）。

### Phase A：传输模型 + component 2

- `TransportSpec`/per-m-line mux/`a=rtcp`/component 2 候选。
- `IceAgent` component API + per-component 状态。
- `RtpPorts`/`RecvSockets` 增加 RTCP 端口；非 mux answer 带 `a=rtcp`。
- 验收：手机默认 offer fixture；双 component 环回；RTCP 收包计数。

### Phase B：接收 `rtpbin` + 同步

- `rtp_recv`/`ice_media` 接 `rtpbin`；mux 流进 `recv_rtp_sink`；空 `recv_rtcp_sink`。
- `ntp-sync=true`、`latency`、视频 `clock-rate=90000`、tap `sync=true`。
- 验收：合成 RTP+SR 断言 `ts-offset`/PTS；真实通话唇音同步。

### Phase C：发送 `rtpbin` + `funnel` + SR

- `rtp_send`/`ice_media` 接 send session；RTP+RTCP `funnel` 到一个 sink；`rtpfunnel` 只用于 BUNDLE。
- 收发同 session，PLI/FIR 有去处。
- 验收：对端收到 SR；丢包后 PLI 能触发关键帧。

### Phase D：RTCP 反馈（只做 PLI/FIR）

- SDP `a=rtcp-fb`；PLI/FIR 收发。
- 验收：PLI 往返、关键帧。

### Phase E：TURN（后置，不在本期）

- 本期不做；后续单独立项：`IceConfig` TURN、SDP relay、coturn 测试。

### Phase F：真 BUNDLE（本期做）

- 单 agent/单 5-tuple；一个 `rtpbin` session；发送 `rtpfunnel`。
- 验收：BUNDLE offer/answer；音频+视频同一 transport。
- 阶段 F 前 answer 不写 `a=group:BUNDLE`；完成后写 group+mid。

## Test Plan

### SDP fixtures

- 手机默认：`m=audio`/`m=video`，无 `a=rtcp-mux`，`a=rtcp:<port>`，component 1/2 候选。
- 桌面 Bundle：`a=group:BUNDLE` + `a=rtcp-mux` + `a=mid`。
- 普通 RTP：无 ICE，RTP/RTCP 端口。
- mux-no-ICE：`a=rtcp-mux` 但无 ICE。
- audio-only、video-only、port 0 拒路。
- 混合 m-line：音频 mux、视频非 mux。

### Headless

- `rtpbin` mux 接收：RTP+RTCP 同端口，断言 `received RTCP packet`/`ts-offset`。
- 发送 mux：`rtpbin.send_rtp_src` + `send_rtcp_src` → `funnel` → `udpsink` → 对端 `rtpbin`，断言 SR。
- `rtpfunnel` 负例：断言 RTCP 不到对端（防止回归到错误元素）。
- component 2 环回：两个 agent，component 1/2 都能收发。
- PLI/FIR：PLI → `GstForceKeyUnit` → 关键帧。
- BUNDLE（本期做）：单 session 双 PT/SSRC，`request-pt-map` 正确。

### 真机

- Android Linphone 默认 offer（无 mux + component 2）。
- 桌面 Linphone Bundle 开/关。
- PBX `[recording]` 关（SDP 透传）/开（媒体锚定）。
- BUNDLE 通话（本期）。
- 跨 NAT（TURN 后置）。
- RK3566：ALSA 时钟、CPU、jitterbuffer latency。

## Open Questions

### 已决（2026-12-04）

1. **主叫 offer**：默认非 mux（component 2）；mux 只做 answer 镜像。
2. **NACK/RTX**：本期不做，只做 PLI/FIR。
3. **真 BUNDLE**：本期做（阶段 F）。
4. **TURN**：本期不做，后置。
5. **发送侧 SR**：必须。
6. **编解码**：门口机 SIP 走 PCMU/H264；ICE 只给手机用，本期只支持 Opus + H264/H265。
7. **门禁机 1002 的 PCMU**：已定门禁机只走 SIP 普通 RTP，现有链路已支持 PCMU；
   ICE 的 PCMU 后续再评估，不在本期范围。

### P1（实现前 spike）

1. `nicesrc(2)`/`nicesink(2)` + caps + per-component 状态。
2. BUNDLE 单 session 多 PT（本期做，必跑）。
3. 主动发 PLI（`rtph264depay request-keyframe`）。
4. 1.24.13 板上复核。
5. `funnel` + `nicesink`。
6. 空 `recv_rtcp_sink` 的 segment 事件处理。

### P2（互通验收）

- 手机默认、桌面 Bundle、PBX、BUNDLE、跨网。
- 编解码：本期只 Opus + H264/H265；PCMU/PCMA 另开范围。

## Appendix: 复现要点

### 接收 mux

```text
udpsrc port=6000 caps="application/x-rtp,media=audio,clock-rate=48000,encoding-name=OPUS,payload=111" \
  ! r.recv_rtp_sink_0
rtpbin name=r
```

向 6000 发 RTP 与 RTCP SR；`GST_DEBUG=rtpsession:5` 应出现
`invalid RTP packet received` → `received RTCP packet` → `got SR packet`。

### 接收 mux + NTP 对齐

```text
rtpbin name=r ntp-sync=true
udpsrc port=6000 caps=... ! r.recv_rtp_sink_0
udpsrc port=6001 caps="application/x-rtcp" ! r.recv_rtcp_sink_0   # 空源，仅为建立 sync_src
```

收到 SR+SDES 后应出现 `gst_rtp_bin_associate: Doing NTP sync` 和
`stream_set_ts_offset`。空源可能报 `Got data flow before segment event`。

### 发送 mux

```text
rtpbin name=s ... ! s.send_rtp_sink_0
s.send_rtp_src_0  ! f.
s.send_rtcp_src_0 ! f.
funnel name=f ! udpsink host=127.0.0.1 port=5008 sync=true async=false
```

对端 `udpsrc port=5008 ! rtpbin.recv_rtp_sink_0` 应收到 SR。
把 `funnel` 换成 `rtpfunnel` 时 RTCP pad 会被释放，对端收不到 SR。

### PLI

向 sender 的 `recv_rtcp_sink` 端口发送 12 字节 RTCP PSFB PLI：

```text
81 CE 00 02 <sender-ssrc> <media-ssrc>
```

`sender-ssrc` 任意，`media-ssrc` 必须等于发送视频的 SSRC。日志应出现
`force-key-unit event`，`x264enc` 输出 `Output keyframe`。
