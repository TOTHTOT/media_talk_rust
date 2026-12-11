# SIP/ICE 媒体传输改造：实现流程

> 基线：`master@7570603`。本文记录本次 SIP/ICE 媒体传输改造的协商流程、
> 媒体管线拓扑、关键类型和验证边界；设计取舍与更底层的 `rtpbin` 行为见
> [av-sync.md](av-sync.md) 与 `openspec/changes/sip-ice-media-transport/`。

## 1. 范围与结论

本次改造把通话媒体从“每路裸 `udpsrc` + 固定 depay”推进到双模式：

- **普通 RTP（SIP-only 对端，例如门口机 1002）**：offer/answer 默认非
  mux，接收侧按需用 `rtpbin`，发送侧仍是直发；1002 只收不发。
- **ICE（手机/桌面）**：Opus + H264/H265，component 2 承载非 mux RTCP，收发
  共用一个 `rtpbin`，发送侧产生 RTCP SR，对端 PLI 可回到编码器。
- **真 BUNDLE**：当前实现的是“对端 offer 满足条件时，以 BUNDLE answer
  接听”。主叫侧仍默认不提 BUNDLE。

明确不在本次范围：TURN、NACK/RTX、ICE PCMU、主动 PLI（丢包触发）、
RTCP 统计面板、板端 1.24.13 最终验收。

## 2. 关键决策

| 决策                      | 落地方式                                                                      | 源码位置                                                                                 |
| ------------------------- | ----------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- |
| 主叫默认非 mux            | `prepare(..., audio_rtcp_mux=false, video_rtcp_mux=false)`，offer 写 `a=rtcp` | `crates/call-ui/src/session/outgoing.rs:94`                                              |
| answer 镜像 offer         | `a=rtcp-mux` 按 m-line 回写，非 mux 回写本端 `a=rtcp`                         | `crates/call-ui/src/session/ice.rs:447`                                                  |
| 非 mux ICE 用 component 2 | `components = 2`，`nicesrc(2)`/`nicesink(2)`                                  | `crates/ipcam-ice/src/agent.rs:632`、`crates/ipcam-gst/src/ice_media.rs:383`             |
| 不自己拆 RTP/RTCP         | 混流直接进 `rtpbin.recv_rtp_sink`，由 `rtpsession` 分流                       | `crates/ipcam-gst/src/rtp_recv/receiver.rs:179`、`crates/ipcam-gst/src/ice_media.rs:321` |
| 发送 SR 必须              | `send_rtcp_src` 接通用 `funnel`，不使用 `rtpfunnel` 合 RTCP                   | `crates/ipcam-gst/src/ice_media.rs:449`                                                  |
| 门禁 1002                 | SIP-only，recvonly，不启动发送器；不向门口机发音频/视频                       | `crates/ipcam-sip/examples/call.rs:231`                                                  |
| 真 BUNDLE                 | 单 agent/5-tuple、单 `rtpbin` session、发送 `rtpfunnel`                       | `crates/ipcam-gst/src/ice_media.rs:174`                                                  |

## 3. 模块分工

| 模块                  | 职责                                                      | 关键入口                                                                    |
| --------------------- | --------------------------------------------------------- | --------------------------------------------------------------------------- |
| `ipcam-ice`           | ICE agent、component 2 候选/端点、按 component 发送与接收 | `crates/ipcam-ice/src/sdp.rs:185`、`crates/ipcam-ice/src/agent.rs:614`      |
| `ipcam-sip`           | 标准 SDP 解析/生成、按 m-line 的 `TransportSpec`          | `crates/ipcam-sip/src/sdp.rs:265`                                           |
| `call-ui/session`     | offer/answer 协商、BUNDLE 判定、RTCP 端口与属性注入       | `crates/call-ui/src/session/ice.rs:231`、`:526`                             |
| `call-ui/media`       | 媒体句柄生命周期、收/发器装配                             | `crates/call-ui/src/media/mod.rs:275`、`crates/call-ui/src/media/ice.rs:26` |
| `ipcam-gst/rtp_recv`  | 普通 RTP 接收；SIP 路径可选接入 `rtpbin`                  | `crates/ipcam-gst/src/rtp_recv/receiver.rs:111`                             |
| `ipcam-gst/ice_media` | ICE 收发统一管线：`nicesrc/nicesink` + `rtpbin`           | `crates/ipcam-gst/src/ice_media.rs:174`                                     |

## 4. 总体数据流

```mermaid
flowchart TD
    SDP["SDP offer/answer"] --> NEG["call-ui/session 协商"]
    NEG -->|"普通 RTP"| RTP["call-ui/media: RtpRecv/RtpSend"]
    NEG -->|"ICE"| ICE["call-ui/media: IceCallMedia"]
    RTP -->|"SipRecvConfig"| RB1["rtp_recv + rtpbin"]
    RTP -->|"udpsink 直发"| NET1["对端 RTP 端口"]
    ICE -->|"nicesrc/nicesink"| RB2["ice_media + rtpbin"]
    RB1 --> DEC1["depay/decode/tap"]
    RB2 --> DEC2["depay/decode/tap"]
    RB2 -->|"send_rtp_src + send_rtcp_src"| FUN["funnel"]
    FUN --> SINK["nicesink"]
```

核心变化是 `rtpbin` 成为 SIP/ICE 媒体的时间戳与 RTCP 中心；录像/监控
的旧接收路径仍保留原来的直连 depay 分支，只有 `SipRecvConfig` 存在时
才走新路径（`crates/ipcam-gst/src/rtp_recv/config.rs:64`）。

## 5. 协商流程

### 5.1 主叫：默认非 mux ICE

```mermaid
sequenceDiagram
    participant U as call-ui/outgoing
    participant I as session/ice::prepare
    participant A as IceAgent
    participant S as SDP
    participant P as 对端
    U->>I: prepare(controlling=true, mux=false, bundle=false)
    I->>A: components=2, gather
    A-->>I: audio/video blob + component1/2 端口
    I-->>U: LocalIce
    U->>S: build_av_offer + append_ice + a=rtcp
    U->>P: INVITE(offer)
```

- `prepare` 按 mux 标志选择 component 数；非 mux 时音频/视频各一个
  agent，并分别收集 component 1/2 端口（`crates/call-ui/src/session/ice.rs:231`）。
- `offer_sdp` 把 ICE 属性注入普通 SDP，并写入本端 `a=rtcp`（`:70`）。
- 主叫 offer 只列 Opus，避免对端按偏好选 PCMU 导致 ICE 回退（
  `crates/call-ui/src/session/outgoing.rs:94`）。

### 5.2 被叫：普通 RTP / ICE / BUNDLE 分支

```mermaid
flowchart TD
    O["收到 INVITE offer"] --> P["try_ice_answer"]
    P -->|"无 ICE/编码不匹配"| PR["plan_plain_rtp"]
    P -->|"有 ICE"| PI["prepare_incoming_ice"]
    PI --> B{"offer 带 group:BUNDLE + 两条 mid + 两条 rtcp-mux?"}
    B -->|"是"| BU["单 agent, bundle=true"]
    B -->|"否"| NB["音视频独立 agent"]
    PR --> ANS1["answer_transport_attrs"]
    BU --> ANS2["mirror_offer_transport_attrs(bundle=true)"]
    NB --> ANS3["mirror_offer_transport_attrs(bundle=false)"]
```

判定与注入：

| 场景                     | answer 行为                                    | 源码                                            |
| ------------------------ | ---------------------------------------------- | ----------------------------------------------- |
| 普通 RTP，offer 非 mux   | 每条 m-line 写本端 `a=rtcp:<port>`             | `crates/call-ui/src/session/incoming.rs:346`    |
| 普通 RTP，offer 声明 mux | 只回 `a=rtcp-mux`，不写 `a=rtcp`               | `crates/call-ui/src/session/ice.rs:575`         |
| ICE，非 BUNDLE           | 按 m-line 镜像 mux；非 mux 写 component 2 端口 | `crates/call-ui/src/session/ice.rs:434`         |
| ICE，真 BUNDLE           | 写 `a=group:BUNDLE` + `a=mid`，两路同端口      | `crates/call-ui/src/session/ice.rs:560`、`:959` |

BUNDLE 的判定条件不是“看到 group 就算”：必须同时满足
`a=group:BUNDLE`、音频和视频各自的 `a=mid` 都在组里、两条 m-line 都
声明 `a=rtcp-mux`（`crates/call-ui/src/session/ice.rs:560`）。否则仍按
两个独立 5-tuple 处理，避免出现“SDP 声称 BUNDLE、媒体却分开发”的
半吊子状态。

### 5.3 房间设备 1002 的 SIP-only 路径

```mermaid
sequenceDiagram
    participant C as call example
    participant D as 1002
    participant R as rtp_recv/rtpbin
    C->>D: INVITE(recvonly, a=rtcp 本端端口)
    D-->>C: 200 OK(PCMU/H264, a=rtcp 6001/6201)
    C->>R: SipRecvConfig(audio_pt=0, video_pt=96, mux=false)
    D-->>R: RTP/RTCP
    Note over C: recvonly 不启动 sender
```

`crates/ipcam-sip/examples/call.rs` 已把 1002 冒烟路径切到新接收器：
offer 带本端 `a=rtcp`（`:177`），接收配置带 RTCP socket（`:231`）。
实机 8 秒 recvonly 验证中，音频 session 0 / 视频 session 1 都建立了
`recv_rtp_src`，随后正常 BYE，未向 1002 发送 RTP。

### 5.4 拒路: 为什么 answer 必须回 `m=<type> 0`

SDP offer/answer 里, **answer 不是"本端能力清单", 而是对 offer 每条 m-line
的逐项答复** (RFC 3264): offer 决定这次会话有哪几条媒体流, answer 只能对
每一条"接受"或"拒绝", 不能新增或删除 m-line.

| offer 里的 m-line | 本端协商结果     | answer 行                                             |
| ----------------- | ---------------- | ----------------------------------------------------- |
| `m=audio`         | 选中某个音频编码 | 正常端口 + 选中 PT                                    |
| `m=audio`         | 没有可用编码     | `m=audio 0 RTP/AVP <offer 首个 PT>` + 一条 `a=rtpmap` |
| `m=video`         | 没有可用编码     | `m=video 0 RTP/AVP <offer 首个 PT>` + 一条 `a=rtpmap` |
| 没有该媒体行      | —                | answer 不新增 (不能凭空加 m-line)                     |

拒路由 `negotiate::rejected_media` 生成
(`crates/ipcam-sip/src/negotiate.rs:173-194`), `build_answer` 在
"offer 有该路但 `picks` 返回 `None`" 时调用 (`negotiate.rs:144-167`).
生成的形态:

```sdp
m=audio 0 RTP/AVP 111
a=rtpmap:111 opus/48000/2
```

要点:

- 端口置 0 是 RFC 3264 唯一标准化的"这一路不要"信号; 不带
  `a=sendrecv` / `a=recvonly` (注释见 `negotiate.rs:171-172`), 也不带
  候选/RTCP 属性, 因为该路没有传输;
- fmt 只回显 offer 第一个 PT, 保证 m-line 语法合法 (`parse_fmt_codecs`
  已保证 codecs 非空);
- 单测钉死两种拒路: `negotiate.rs:394-422`.

**为什么不能直接省略这一行:**

1. answer 的 m-line 数量, 顺序必须与 offer 一致, 少一行会被严格实现
   判为非法协商 (可能 488 或直接失败);
2. 如果省略但实际没监听该端口, 对端会继续向 offer 里的端口发媒体,
   形成"通话已接通, 却没有任何音视频"且无错误信号的媒体黑洞;
3. 对端需要这个信号做业务决策 (例如视频被拒时降级为语音, 或直接挂断).

**调用点与行为差异:**

| 路径          | 行为                                                                                | 源码                                             |
| ------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------ |
| 普通 RTP 来电 | 用 `build_answer`, 不支持的路一律 port 0                                            | `crates/call-ui/src/session/incoming.rs:403-427` |
| ICE 来电      | 音频必须是 Opus; 否则 `answer_sdp` 返回 `None` 回退普通 RTP, 不走 ICE 的拒路 answer | `crates/call-ui/src/session/ice.rs:112-127`      |
| re-INVITE     | 重新协商, 同样按 offer 裁剪/拒路                                                    | `crates/call-ui/src/media/mod.rs:235-239`        |

已知偏差: 当音频和视频**全部被拒**时, `plan_plain_rtp` 仍然回 200
(answer 两条 port 0), 只打一条 `warn!` (`incoming.rs:419-421`).
RFC 3264 的期望是此时改用错误响应 (如 488 Not Acceptable Here).
该实现属于"保持会话, 不带媒体"的产品取舍, 对严格实现可能表现为
"接通但无声的异常通话".

## 6. 接收链路

### 6.1 普通 RTP：`rtp_recv` 内可选 `rtpbin`

```mermaid
flowchart TD
    AU["udpsrc audio"] --> S0["rtpbin.recv_rtp_sink_0"]
    VU["udpsrc video"] --> S1["rtpbin.recv_rtp_sink_1"]
    AR["udpsrc audio RTCP"] --> C0["recv_rtcp_sink_0"]
    VR["udpsrc video RTCP"] --> C1["recv_rtcp_sink_1"]
    S0 --> O0["recv_rtp_src_0_ssrc_pt"]
    S1 --> O1["recv_rtp_src_1_ssrc_pt"]
    O0 --> AD["rtppcmudepay → mulawdec"]
    O1 --> VD["rtph264depay → h264parse"]
```

- `SipRecvConfig` 记录 PT、RTCP socket、mux 标志、`ntp-sync` 和
  `latency`（`crates/ipcam-gst/src/rtp_recv/config.rs:12`）。
- `request-pt-map` 返回 `media/payload/clock-rate/encoding-name`；视频
  必须带 `clock-rate=90000`（`crates/ipcam-gst/src/rtp_recv/receiver.rs:179`）。
- mux 时 RTCP 与 RTP 同 socket；仍请求一个空 `recv_rtcp_sink` 建立
  `sync_src` 路径（`crates/ipcam-gst/src/rtp_recv/receiver.rs:759`）。
- 非 mux 时独立 udpsrc 接 `recv_rtcp_sink`，同时驱动 component/socket
  的连通检查。
- 动态输出 pad 名格式是
  `recv_rtp_src_<session>_<ssrc>_<pt>`；路由按 session+PT 找 depay
  （`crates/ipcam-gst/src/rtp_recv/receiver.rs:739`）。
- 录像/监控不设置 `sip`，保持旧 `VideoHead`/`AudioHead` 直连路径
  （`crates/ipcam-gst/src/rtp_recv/receiver.rs:242`）。

### 6.2 ICE：`ice_media` 内统一 `rtpbin`

```mermaid
flowchart TD
    N1["nicesrc(1)"] --> R0["rtpbin.recv_rtp_sink_0/1"]
    N2["nicesrc(2) 非 mux"] --> RC["recv_rtcp_sink_0/1"]
    R0 --> RS["recv_rtp_src"]
    RS --> D["depay → decode → tap"]
    SEND["x264enc/opusenc → pay"] --> SR["send_rtp_sink"]
    SR --> RB["rtpbin send session"]
    RB -->|"send_rtp_src"| FU["funnel"]
    RB -->|"send_rtcp_src"| FU
    FU --> NS["nicesink(1)"]
    N2 -->|"非 mux RTCP"| NS2["nicesink(2)"]
```

- `build_rtpbin` 固定 `ntp-sync=true`、`latency=200`，并为 Opus/H264/H265 建
  PT→caps 映射（`crates/ipcam-gst/src/ice_media.rs:321`）。
- 接收输入：`nicesrc(1)` 接 `recv_rtp_sink`；mux 时用空 appsrc 占住
  `recv_rtcp_sink`，非 mux 时 `nicesrc(2)` 接 RTCP（`:353`）。
- 动态接收 pad 按 session+PT 路由到音/视频 depay
  （`crates/ipcam-gst/src/ice_media.rs:525`、`:495`）。
- 视频 tap 改为 `sync=true`，按 rtpbin 算出的 PTS 渲染；仍保留 drop 和
  max-buffers 防止慢消费者积压（`:1023`）。
- 音频播放 sink 保持 `sync=true`，两路共用同一 pipeline clock，RTCP SR
  才能转成音画对齐。

### 6.3 mux / 非 mux 对照

| 项                  | mux                               | 非 mux                                           |
| ------------------- | --------------------------------- | ------------------------------------------------ |
| RTP/RTCP socket     | 同一 socket                       | RTP socket + RTCP socket                         |
| ICE component       | 1                                 | 1 + 2                                            |
| rtpbin 输入         | 混流进 `recv_rtp_sink`            | RTP 进 `recv_rtp_sink`，RTCP 进 `recv_rtcp_sink` |
| answer 属性         | `a=rtcp-mux`                      | `a=rtcp:<本端端口>`                              |
| 空 `recv_rtcp_sink` | 需要                              | 不需要                                           |
| 发送侧 RTCP         | 与 RTP 共用 funnel 和 nicesink(1) | 单独 nicesink(2)                                 |

## 7. 发送链路与 SR

### 7.1 拓扑

```mermaid
flowchart LR
    ENC["x264enc / opusenc"] --> PAY["rtph264pay / rtpopuspay"]
    PAY --> SINK["rtpbin.send_rtp_sink_N"]
    SINK --> RTP["send_rtp_src_N"]
    SINK --> RTCP["send_rtcp_src_N"]
    RTP --> FUN["funnel"]
    RTCP --> FUN
    FUN --> NICE["nicesink(1)"]
    RTCP -->|"非 mux"| NICE2["nicesink(2)"]
```

- `build_send_channel` 先请求 `send_rtp_sink_N` 和 `send_rtcp_src_N`；
  `send_rtp_src_N` 是 sometimes pad，可能在建链前就出现，因此既要接
  `pad-added`，也要在连接后补扫现有 pad（`crates/ipcam-gst/src/ice_media.rs:525`）。
- RTP 与 RTCP 统一用通用 `funnel` 合流，再进 `nicesink`。`rtpfunnel`
  只用于 BUNDLE 的多路 RTP 合流，不用于 RTCP（`:419`、`:871`）。
- `rtpbin` 自动产生 RTCP SR；回归测试在接收端直接看到 PT=200
  （`crates/ipcam-gst/src/ice_media.rs:1693`）。
- `nicesink` 保持 `sync=true`、`async=false`，按 RTP 时间戳 pacing，
  避免发送端把文件源一口气灌完（`:951`）。

### 7.2 为什么收发必须在同一个 `rtpbin`

PLI 的 `GstForceKeyUnit` 是沿 **发送侧** `send_rtp_sink` 往上游传的。
如果接收和发送分属两个 pipeline，RTCP 收到的 PLI 没有路径到达
`x264enc`。因此 ICE 媒体把收、发放进同一个 `rtpbin` session：

```mermaid
sequenceDiagram
    participant B as 对端
    participant RB as rtpbin session N
    participant E as x264enc
    participant S as 发送链
    B->>RB: RTCP PLI
    RB->>E: GstForceKeyUnit(upstream)
    E-->>S: 下一帧 IDR
    S-->>B: RTP 关键帧
```

回归测试先收 A 的 RTP 拿 SSRC，再向 A 发 RTCP PLI，断言后续 RTP 出现
IDR（`crates/ipcam-gst/src/ice_media.rs:1878`）。

## 8. 真 BUNDLE

### 8.1 协商

- 仅当对端 offer 满足 `group:BUNDLE + 两条 mid + 两条 rtcp-mux + 两条
  sdes:mid extmap` 时，`prepare` 建 **一个** `IceAgent`，音频/视频共用
  同一 blob 和端口（`crates/call-ui/src/session/ice.rs:231`）。缺
  sdes:mid 的 BUNDLE offer 回退为分开的 5-tuple，避免 answer 声称
  BUNDLE 却无法按 MID 分流。
- answer 写 `a=group:BUNDLE` 和两条 `a=mid`，两路 m-line 端口相同；
  同时按 offer 原样回写 `a=extmap:<id> ...sdes:mid`，ID 不重新编号。
- answer 只为选中的 PT 回写本端能处理的 `a=rtcp-fb`（`nack pli` /
  `ccm fir`）；通用 NACK/REMB 等没有实现，不回写。
- 单 component 的 BUNDLE agent 喂入远端 SDP 前，先裁掉 component 2
  候选；对端即使开了 rtcp-mux 也可能继续带 component 2，直接喂会让
  libnice 整份拒绝。
- gather 后只保留 `c=` 选定本机地址的 host 候选和对应 srflx，避免
  libnice 为其它网卡生成递增端口。
- `into_media` 关闭独立视频 agent，只把音频 agent 传入媒体层；媒体层
  再把同一个 agent 同时用于音视频（`:161`、`crates/call-ui/src/media/ice.rs:26`）。

### 8.2 媒体管线

```mermaid
flowchart TD
    VA["video pay + MID=vs"] --> RF["rtpfunnel"]
    AA["audio pay + MID=as"] --> RF
    RF --> S0["rtpbin.send_rtp_sink_0"]
    S0 --> RTP["send_rtp_src_0"]
    S0 --> RTCP["send_rtcp_src_0"]
    RTP --> FU["funnel"]
    RTCP --> FU
    FU --> N1["nicesink(1) 单 5-tuple"]
    N1 --> RR["recv_rtp_sink_0 + recv_rtcp_sink_0"]
    RR --> ROUTE["按 PT 路由到 audio/video depay"]
```

- `bundle=true` 时 `video_session = 0`，`rtpbin` 只建一个 session；
  `request-pt-map` 同时返回 Opus 111 和 H264/H265 对应 PT 的 caps
  （`crates/ipcam-gst/src/ice_media.rs:321`）。
- BUNDLE 的 payloader 通过 `RTPHeaderExtension::create_from_uri` 挂
  `rtphdrextmid`，ID/mid 来自 answer 的 extmap/`a=mid`。只有 SDP 声明
  而没有实际 RTP 扩展头，Linphone 会判定 BUNDLE 协商不完整。
- 发送侧 `rtpfunnel` 把两路 RTP 合进 `send_rtp_sink_0`；RTCP 仍走通用
  `funnel`（`:419`、`:871`）。
- 回归测试在同一个组件 1 上同时看到 H264/H265、Opus 和 SR，并解析
  RTP 扩展头断言音频 `MID=0`、视频 `MID=1`
  （`crates/ipcam-gst/src/ice_media.rs:1995`）。

当前限制：主叫 offer 仍不主动提 BUNDLE；BUNDLE 只在被叫 answer 路径
实现。

## 9. 生命周期与线程模型

| 对象                 | 运行位置                         | 纪律                                                          |
| -------------------- | -------------------------------- | ------------------------------------------------------------- |
| `IceAgent`           | 内部 glib mainloop 线程          | 所有 `nice_*` 调用 marshal 回该线程；句柄可跨线程传递         |
| `nicesrc`/`nicesink` | 各自内部 GMainContext + 迭代线程 | 元件启动后接管 component I/O；必须先停媒体再关 agent          |
| `rtpbin`             | pipeline 流线程                  | 动态 pad 回调里只做 link/sync，不阻塞                         |
| `RtpReceiver`        | 独立 pipeline                    | `stop()` 先注入 EOS，再切 Null；录像路径等 muxer 收尾         |
| `IceMediaHandle`     | 独立 pipeline                    | `stop()` 切 Null 并等状态切换，再允许 `IceCallMedia` 关 agent |

`IceCallMedia::drop` 先 `handle.stop()`，再关闭 agent
（`crates/call-ui/src/media/ice.rs:150`）。`LocalIce::into_media` 一旦
把 agent 所有权交给媒体句柄，调用方不得再单独关闭 agent
（`crates/call-ui/src/session/ice.rs:174`）。

## 10. 关键类型

| 类型                       | 作用                                       | 位置                                         |
| -------------------------- | ------------------------------------------ | -------------------------------------------- |
| `TransportSpec`            | 每条 m-line 的 mid/mux/rtcp/fb/extmap/ssrc/bundle | `crates/ipcam-sip/src/sdp.rs:265`      |
| `OfferMedia` / `PeerMedia` | 携带 `TransportSpec` 的媒体描述            | `crates/ipcam-sip/src/sdp.rs:349`、`:315`    |
| `RtpPorts`                 | 本端音频/视频 RTP 端口                     | `crates/call-ui/src/session/types.rs:26`     |
| `RecvSockets`              | RTP + RTCP 共享 socket                     | `crates/call-ui/src/session/types.rs:42`     |
| `LocalIce`                 | 本端 agent、blob、端口、mux/bundle 标志    | `crates/call-ui/src/session/ice.rs:32`       |
| `SipRecvConfig`            | SIP 接收的 rtpbin 开关与 RTCP/PT 参数      | `crates/ipcam-gst/src/rtp_recv/config.rs:12` |
| `RtpRecvConfig`            | 接收器配置；`sip=None` 走旧路径            | `crates/ipcam-gst/src/rtp_recv/config.rs:50` |
| `IceMediaConfig`           | ICE 收发分支、mux/bundle、MID、tap 配置    | `crates/ipcam-gst/src/ice_media.rs:79`       |
| `IceCallMedia`             | ICE 媒体句柄：先停管线再关 agent           | `crates/call-ui/src/media/ice.rs:17`         |

## 11. 验证与证据

### 11.1 无头回归

| 测试                                               | 覆盖点                                         | 位置                                             |
| -------------------------------------------------- | ---------------------------------------------- | ------------------------------------------------ |
| `keeps_component2_candidates_and_endpoints`        | component 2 候选保留、按 component 取端点      | `crates/ipcam-ice/src/sdp.rs:571`                |
| `non_mux_prepare_writes_component2_and_rtcp_ports` | 非 mux offer 的 component 2 与 answer `a=rtcp` | `crates/call-ui/src/session/ice.rs:935`          |
| `bundle_offer_answer_uses_single_agent`            | BUNDLE 单 agent、同端口、group/mid、连通       | `crates/call-ui/src/session/ice.rs:993`          |
| `bundle_answer_mirrors_mid_extmap_and_rtcp_fb`      | answer 回写 sdes:mid 与 PLI/FIR 反馈           | `crates/call-ui/src/session/ice.rs`              |
| `bundle_offer_without_mid_extmap_falls_back`        | 缺 sdes:mid 的 BUNDLE offer 回退独立传输       | `crates/call-ui/src/session/ice.rs`              |
| `one_component_accepts_remote_component2_candidate` | 单 component agent 裁剪远端 component 2        | `crates/ipcam-ice/src/agent.rs`                  |
| `retain_candidate_component_keeps_one_and_uses_lf`  | 候选裁剪后保持 LF, 避免 libnice 整份拒绝       | `crates/ipcam-ice/src/blob.rs`                   |
| `retain_local_interface_keeps_host_and_matching_srflx` | 只保留选定接口, 消除端口递增                | `crates/ipcam-ice/src/blob.rs`                   |
| `sip_rtpbin_receives_video_and_rtcp_non_mux`       | 普通 RTP + rtpbin + 非 mux RTCP                | `crates/ipcam-gst/src/rtp_recv/receiver.rs:1353` |
| `sip_rtpbin_receives_muxed_rtp`                    | mux 混流 + 空 RTCP 源                          | `crates/ipcam-gst/src/rtp_recv/receiver.rs:1423` |
| `video_tap_receives_h265_frames`                   | 旧直连路径 H265 接收                           | `crates/ipcam-gst/src/rtp_recv/receiver.rs:1256` |
| `video_file_h265_track_emits_packets`              | H265 发送链出包                                | `crates/ipcam-gst/src/rtp_send/sender.rs:430`    |
| `start_ice_media_receives_h265_through_rtpbin`     | ICE H265 接收                                  | `crates/ipcam-gst/src/ice_media.rs:1602`         |
| `start_ice_media_receives_video_through_rtpbin`    | ICE 接收 + 动态 depay                          | `crates/ipcam-gst/src/ice_media.rs:1513`         |
| `start_ice_media_sends_rtcp_sr_with_mux`           | 发送 mux、对端收到 RTP 与 PT=200 SR            | `crates/ipcam-gst/src/ice_media.rs:1693`         |
| `start_ice_media_sends_h265_with_sr`               | ICE H265 发送 + SR                             | `crates/ipcam-gst/src/ice_media.rs:1787`         |
| `ice_rtcp_pli_forces_keyframe`                     | RTCP PLI → IDR                                 | `crates/ipcam-gst/src/ice_media.rs:1878`         |
| `bundle_sends_audio_video_and_sr_on_one_transport` | BUNDLE 单 transport 音视频 + SR + MID 扩展     | `crates/ipcam-gst/src/ice_media.rs:1995`         |

### 11.2 命令与结果

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --features sw-decode -- -D warnings
cargo test --workspace --features sw-decode
```

本次收尾时全部通过；`call-ui` 89 个测试、`ipcam-gst` 47 个测试通过
（4 个需要音频设备的测试保持 ignored）。

### 11.3 真机 1002

使用 `ipcam-sip --example call -- 1002 --recv-only --duration 8`，无头
`fakesink`：

- offer 带本端 `a=rtcp`；
- 1002 answer 为 PCMU/H264 + `a=rtcp:6001/6201`；
- rtpbin 建立音频 session 0（PT 0）和视频 session 1（PT 96）的接收
  pad；
- 正常收到两路 RTP 后发 BYE，未启动发送器，门口机没有收到本端媒体。

## 12. 已知边界

| 项                   | 状态         | 说明                                                                |
| -------------------- | ------------ | ------------------------------------------------------------------- |
| 普通 RTP 发送 SR     | 未接         | `rtp_send` 仍直发 `udpsink`；ICE 发送已接 rtpbin                    |
| 主动 PLI             | 未做         | 接收 PLI 已能触发关键帧；丢包检测后主动发 PLI 未实现                |
| FIR                  | 未单独验证   | PLI 路径已验证；FIR 依赖相同 `GstForceKeyUnit` 路径，但未写独立回归 |
| PLI/FIR 统计         | 未做         | `sent-pli`/`recv-pli` 等计数未加                                    |
| `a=rtcp-fb` 门控     | 未接         | SDP 已能解析/生成，媒体层尚未按协商结果禁用反馈                     |
| BUNDLE 主叫          | 未做         | 仅支持对端 offer 后的 BUNDLE answer                                 |
| 多 SSRC              | 限制         | 同一 media 的额外 SSRC 当前忽略并打 warn                            |
| `ts-offset` 直接断言 | 未做         | 已测 SR 到达与 tap 出帧，未直接断言 jitterbuffer 数值               |
| 板端 1.24.13         | 未验         | 本机 1.28.6 通过，RK3566 需按 tasks 0.11 复核                       |
| H265 编码器          | 已接、未上板 | 优先 `mpph265enc`，开发机回退 `x265enc`；板上延迟/CPU 未测          |

## 13. 相关提交

| 提交      | 内容                                                  |
| --------- | ----------------------------------------------------- |
| `3b5a403` | 记录 SIP/ICE 媒体传输设计与实测结论                   |
| `db2b2ae` | 定稿范围与决策                                        |
| `e385345` | 验证 component 2 与 BUNDLE 单 session                 |
| `0c43754` | call example 支持 recvonly 与自动挂断                 |
| `48bdcc7` | 明确门口机 SIP-only 与 ICE 编解码边界                 |
| `8978e02` | SDP `TransportSpec` 按 m-line 解析与生成              |
| `42f3cd4` | component 2、rtpbin 同步/SR、PLI、BUNDLE 主体实现     |
| `d34c73d` | call 示例接入 rtpbin 并声明 RTCP 端口                 |
| `7570603` | 统一 `RtpCodec`，H264/H265 双向收发，H265 SR/统计回归 |

## 14. Review 建议顺序

1. `crates/ipcam-gst/src/ice_media.rs:174`：先看单 `rtpbin` 的装配和 bundle 分支。
2. `crates/ipcam-gst/src/rtp_recv/receiver.rs:179`：再看普通 RTP 的 gated 路径与旧路径隔离。
3. `crates/call-ui/src/session/ice.rs:231`：最后看 SDP/agent 端口与 BUNDLE 判定。
4. 对照第 11 节测试和第 12 节边界，确认哪些需要上板复测。
