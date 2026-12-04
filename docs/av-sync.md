# RTP 接收: 音画同步机制与 rtpbin 改造要点

> 本文件只讨论**接收侧**的时间戳与上屏: `ipcam-gst::rtp_recv` (SIP 通话的
> RTP 收流)、`ipcam-gst::ice_media` (ICE 通话收流), 以及视频帧交给 Slint
> 的链路. 发送侧编码 (`rtp_send`) 与摄像头观景 (`ingest`) 只在交叉引用处
> 提及. 相关背景见 [pitfalls.md](pitfalls.md) 的 "RTP 接收音画同步" 一节,
> 待办状态见根目录 [README.md](../README.md) 已知问题第 12 项.

## 1. 结论先行

- 音画同步的判定点是 **`render_time`**, 而 `render_time = base_time + (PTS - segment.start)`.
- 三个条件缺一不可: **同一个 clock** (同 pipeline 自动满足)、**两路 PTS
  在同一时间基** (需要 RTCP SR)、**sink 尊重 PTS** (`sync=true`).
- 当前代码里 SIP/RTP 路径的 sink **已经**在按 PTS 等待; 真正缺的是
  **RTCP SR 对齐**与 **jitterbuffer**, 以及 ICE 路径的 `sync=false`.
- `rtpbin` 能补上 SR/jitter/同步. RTCP 收流有两种接法: 对端声明
  `a=rtcp-mux` 时, 直接把混流喂给 `rtpbin.recv_rtp_sink` (`rtpsession`
  会自动识别 RTCP, 不需要拆包); 对端不 mux 时, 才需要单独的 RTCP 端口
  (UDP port+1) 或 ICE component 2 接到 `recv_rtcp_sink`.

## 2. GStreamer 时间模型: `render_time` 从哪来

```mermaid
flowchart TD
    P["buffer.PTS<br/>jitterbuffer / depayloader 产出"]
    S["segment.start<br/>上游 SEGMENT 事件"]
    R["running_time = PTS - segment.start<br/>sink 用 gst_segment_to_running_time 计算"]
    B["base_time<br/>pipeline 进入 PLAYING 时统一设定"]
    T["render_time = base_time + running_time<br/>另加 pipeline 级 latency 补偿"]
    C["clock.now()<br/>同 pipeline 的所有 sink 共享"]
    W{"render_time 已到?"}
    O["输出 / 丢帧"]

    P --> R
    S --> R
    R --> T
    B --> T
    T --> W
    C --> W
    W -- "否, sleep" --> W
    W -- "是" --> O
```

各输入的来源:

| 量              | 由谁产生                                                   | 源码/依据                                                                         |
| --------------- | ---------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `buffer.PTS`    | `rtpjitterbuffer` (有 rtpbin 时) 或 depayloader (当前实现) | 当前链路没有 jitterbuffer, 见 `crates/ipcam-gst/src/rtp_recv/receiver.rs:432-479` |
| `segment.start` | 上游发出                                                   | depayloader/jitterbuffer 的 SEGMENT 事件                                          |
| `base_time`     | 顶层 `gst::Pipeline`, 递归下发到所有子元素                 | pipeline 唯一, 因此同 pipeline 内一致                                             |
| `clock`         | pipeline 选定 (有音频 sink 时用声卡时钟)                   | `GstAudioBaseSink` 默认 `provide-clock=true`                                      |
| `render_time`   | sink 内部计算                                              | `render_time = base_time + running_time` (+ latency 补偿)                         |

数值例子 (假设 `base_time = 10.000s`, 两路 `segment.start = 0`):

```
音频 buffer.PTS = 1.200s → running = 1.200s → render = 11.200s
视频 buffer.PTS = 1.200s → running = 1.200s → render = 11.200s
```

- 音频块在 clock `11.050s` 到达 → 等 150ms;
- 视频帧在 clock `10.600s` 到达 → 等 600ms;
- 两者都在 `11.200s` 输出, 这就是同步.

**早到只表现为等待, 晚到才会丢帧或立即播出**; 到达时刻不参与 `render_time`
的计算, 只决定"要不要等/是否已经迟到".

## 3. 同步的三个条件与各自的归属

| 条件              | 作用                               | 谁负责                              | 失效表现                  |
| ----------------- | ---------------------------------- | ----------------------------------- | ------------------------- |
| 同一个 `GstClock` | 两处 `render_time` 指同一物理时刻  | 同一 pipeline 自动满足              | 两条 lane 固定偏移 + 漂移 |
| 两路 PTS 同基准   | `render_time` 之差等于真实采集时差 | RTCP SR (rtpbin 或手算 `ts-offset`) | 偏移随机, 抖动时更明显    |
| sink `sync=true`  | 真的等到点才输出                   | 各 sink 的 sync 属性                | 到达即输出, 完全不等      |

音频通常是主时钟 (`GstAudioBaseSink` 提供 clock): 音频不能丢也不能拉伸,
视频帧可以丢/重复, 因此让视频去适配音频.

两路各自的等待过程 (仍然没有中央协调者):

```mermaid
sequenceDiagram
    participant CLK as GstClock base_time 10.000s
    participant V as video appsink sync=true
    participant A as audio sink sync=true

    V->>V: 帧 PTS 1.2s 到达, clock 10.6s
    A->>A: 音频块 PTS 1.2s 到达, clock 11.05s
    V->>CLK: render_time = 11.2s, 等到 11.2s
    A->>CLK: render_time = 11.2s, 等到 11.2s
    Note over V,A: 两者都在 clock 11.2s 输出
```

### 如果真是两个 pipeline

同一 clock 还不够, 还必须对齐 `base_time`, 否则两条 lane 的 `render_time`
会差一个常数. 两个 pipeline 的默认时钟还可能不同 (带音频 sink 的用声卡时钟,
纯视频的用系统时钟), 所以实践中**不要拆成两个 pipeline**.

## 4. 现状核查 (以源码为准)

### 4.1 拓扑

音频与视频在**同一个 pipeline** 里 (`rtp_recv/receiver.rs:111-136`,
`build_media_tracks` 见 `:159-191`):

```mermaid
flowchart TD
    subgraph PIPE["单个 gst::Pipeline (共享 clock / base_time)"]
        AV["udpsrc 视频 RTP<br/>共享对称 socket"]
        AA["udpsrc 音频 RTP<br/>共享对称 socket"]
        VD["rtph264depay → h264parse → capsfilter byte-stream"]
        AD["rtppcmudepay → mulawdec"]
        VC["avdec_h264 → videoconvert → [videoscale] → capsfilter RGBA"]
        AC["audioconvert → audioresample"]
        VS["appsink<br/>max-buffers=1, drop=true, sync 默认 true"]
        AS["autoaudiosink<br/>async=false, sync 默认 true"]
        AV --> VD --> VC --> VS
        AA --> AD --> AC --> AS
    end
```

- 视频 tap 支路: `rtp_recv/receiver.rs:294-352`;
- 音频播放支路: `rtp_recv/receiver.rs:736-751`;
- 对称 RTP 共享 socket: `rtp_recv/receiver.rs:243-254`, socket 在
  `call-ui/src/session/types.rs:42-45` (`RecvSockets`) 定义, 由
  `bind_recv_sockets` (`:53-83`) 绑定.

### 4.2 各 sink 的 sync 现状

| 链路               | sink            | sync                                     | 依据                                                             |
| ------------------ | --------------- | ---------------------------------------- | ---------------------------------------------------------------- |
| SIP 通话 音频      | `autoaudiosink` | 默认 **true** (只关了 async)             | `receiver.rs:736-751`, `gstutil.rs:163-167`                      |
| SIP 通话 视频      | tap `appsink`   | 默认 **true** (未显式设置)               | `receiver.rs:315-325`; `gst-inspect appsink` 显示 sync 默认 true |
| ICE 通话 视频      | tap `appsink`   | 显式 **false**                           | `ice_media.rs:673-702` (`.sync(false)` 在 680-684)               |
| ICE 通话 音频      | tap `appsink`   | 显式 **false**                           | `ice_media.rs:710-721`                                           |
| 监控观景 视频/音频 | tap `appsink`   | 显式 **false**                           | `ingest/track.rs:310-339` (视频), `:353-357` (音频)              |
| 发送侧             | `udpsink`       | `sync=true`, `async=false` (按 PTS 限速) | `rtp_send/chain.rs:152-158`                                      |

由此修正一个常见说法: **SIP/RTP 通话的 appsink 并不是"不等 PTS"**,
它用的是默认 `sync=true`; 缺的是两路 PTS 的共同基准 (没有 RTCP SR) 和
jitterbuffer. 而 **ICE 通话与监控观景**的 tap 是显式 `sync=false`,
这两条路径确实完全不参与同步.

### 4.3 还缺什么

| 缺失项                    | 位置                                                                                        | 影响                                           |
| ------------------------- | ------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| 没有 RTCP 输入            | `RtpRecvConfig` 只有 RTP 端口 (`rtp_recv/config.rs:11-45`), `bind_recv_sockets` 只绑 RTP 对 | 收不到 SR, 两路 PTS 各以自身首包为零点; mux 流可直接接 rtpbin, 非 mux 才需单独 RTCP 端口 |
| 没有 jitterbuffer         | 视频/音频头直接 `udpsrc → depay` (`receiver.rs:432-479`, `:673-709`)                        | 乱序/丢包时 PTS 抖动直接透传, 迟到帧无缓冲     |
| ICE 路径 `sync=false`     | `ice_media.rs:680-684`, `:717-721`                                                          | 即使 PTS 正确也不会等待                        |
| SDP 应答声明 `a=rtcp-mux` | `call-ui/src/session/ice.rs:330-355`                                                        | 对端把 RTCP 发到 RTP 同端口; 直接喂 rtpbin 即可, rtpsession 会识别 RTCP |

当前 `RtpRecvConfig` 音频路 caps 带 `clock-rate` (`receiver.rs:682-691`),
**视频路 caps 没带 `clock-rate`** (`receiver.rs:440-449`) —— 接 jitterbuffer
或 rtpbin 前必须补 `90000`, 否则无法把 RTP 时间戳换算成时间.

## 5. rtpbin 方案

### 5.1 拓扑与插入点

`rtpbin` 插在 **`udpsrc` 与 `depay` 之间**; `depay` 之后的 tap / tee /
录像分支不变:

```mermaid
flowchart TD
    AV["udpsrc 视频 RTP"] --> RV1["rtpbin.recv_rtp_sink_1"]
    AR["udpsrc 视频 RTCP"] --> RC1["rtpbin.recv_rtcp_sink_1"]
    AA["udpsrc 音频 RTP"] --> RV0["rtpbin.recv_rtp_sink_0"]
    AR2["udpsrc 音频 RTCP"] --> RC0["rtpbin.recv_rtcp_sink_0"]

    subgraph BIN["rtpbin: ntp-sync=true, latency"]
        RV0 --> S0["session 0: rtpsession + rtpjitterbuffer"]
        RC0 --> S0
        RV1 --> S1["session 1: rtpsession + rtpjitterbuffer"]
        RC1 --> S1
        S0 --> O0["recv_rtp_src_0"]
        S1 --> O1["recv_rtp_src_1"]
    end

    O0 --> AD["rtppcmudepay → mulawdec → audioconvert"] --> AS["autoaudiosink<br/>sync=true"]
    O1 --> VD["rtph264depay → parse → bs"] --> VB["现有 tap / record 分支<br/>appsink 建议保持 sync=true"]
```

> 上图是 RTCP 独立端口的接法. 对端声明 `a=rtcp-mux` 时**不需要**
> 单独的 RTCP `udpsrc`: 混流直接从 RTP 的 `udpsrc` 进 `recv_rtp_sink_N`,
> `rtpsession` 会按包内容把 RTCP 分出来.

### 5.2 同步发生在 rtpbin 内部

```mermaid
sequenceDiagram
    participant U as udpsrc RTCP
    participant SE as rtpsession N
    participant JB as rtpjitterbuffer N
    participant OUT as recv_rtp_src_N

    U->>SE: RTCP SR: NTP=T, RTP ts=TS
    SE->>SE: 用本地 pipeline clock 当前值, 建立该流 RTP 与本地时间的映射
    SE->>JB: 设置 ts-offset
    JB->>JB: 每个包 PTS = (rtp_ts - base) / clock_rate + ts_offset
    JB->>OUT: 输出带统一时间基 PTS 的 buffer
```

关键点:

- 同步实质是**每个 session 各自算一个 `ts-offset`**, 都由**同一个本地 clock**
  作参照, 所以两路 PTS 之差 = 两路 SR 的 NTP 之差;
- 没有 SR 时 `ts-offset` 保持 0, jitterbuffer 各以首包为零点, 跨流同步失效;
- 相关属性: `ntp-sync` (本机 GStreamer 1.28.6 的 `gst-inspect` 显示默认
  **false**, 老版本文档为 true, 必须显式开启)、`latency`、`rtcp-sync`、
  `rtcp-sync-send-time`、`min-ts-offset` / `max-ts-offset`、
  `rtcp-sync-interval`.

### 5.3 appsink 如何"知道"要同步

它不知道也不关心音频; 它只做 `render_time = base_time + PTS`, 然后
`clock.wait_for_sync(render_time)`. 同步成立需要三条:

| 条件                          | 本仓库当前                                               |
| ----------------------------- | -------------------------------------------------------- |
| ① PTS 两路同基准              | ❌ 无 RTCP SR                                            |
| ② `sync=true`                 | SIP 路径 ✅ (默认), ICE 路径 ❌ (显式 false)             |
| ③ 同一 clock + 同一 base_time | SIP 路径 ✅ (单 pipeline), ICE 路径 ✅ (也是单 pipeline) |

> 注意: 同一 pipeline 只是"同一把尺子". 真正让两路对齐的是 PTS, 让输出
> 准时的是 `sync=true`.

### 5.4 代码触点清单

| 改动点                                  | 位置                                 | 说明                                                                             |
| --------------------------------------- | ------------------------------------ | -------------------------------------------------------------------------------- |
| 建 rtpbin 并挂进 pipeline               | `rtp_recv/receiver.rs:111-136`       | 每 pipeline 一个 rtpbin; 连 `request-pt-map`                                     |
| 拆 `VideoHead` / `AudioHead` 的链头语义 | `receiver.rs:424-479`, `:666-709`    | 链头从 `udpsrc.src` 变为 `rtpbin.recv_rtp_src_N`                                 |
| 非 mux 时增加 RTCP udpsrc               | `receiver.rs` 两个 head 构造函数     | RTP 接 `recv_rtp_sink_%u`; 独立 RTCP 接 `recv_rtcp_sink_%u`; mux 时不需要       |
| 补视频 caps 的 `clock-rate`             | `receiver.rs:440-449`                | 与音频口径对齐 (`:687`)                                                          |
| `request-pt-map` 回调                   | 新增                                 | 返回 `media/payload/clock-rate/encoding-name`                                    |
| `stop()` 的 EOS 注入                    | `receiver.rs:66-89`                  | 现按 `udpsrc.src` pad 注入; 插入 rtpbin 后需重新决定 (通话路径可只切 Null)       |
| 统计 probe 位置                         | `receiver.rs:464-470`, `:697-702`    | 保持装在 RTP `udpsrc.src` 上, 不要挪到 depay 后                                  |
| `RtpRecvConfig`                         | `rtp_recv/config.rs:11-45`           | 仅非 mux 路径需要 RTCP 端口/socket 字段; mux 复用 RTP socket                     |
| socket 绑定                             | `call-ui/src/session/types.rs:53-83` | 仅非 mux 路径需绑 `port+1`; mux 时 RTCP 与 RTP 共用同一 socket                    |
| SDP 应答                                | `call-ui/src/session/ice.rs:330-355` | mux 可继续镜像 `a=rtcp-mux`; 非 mux 时 answer 带 `a=rtcp:<port>`                  |

### 5.5 前提与风险

1. **RTCP 输入有两条路, 不是只有拆包.** 对端声明 `a=rtcp-mux` 时,
   混流直接进 `rtpbin.recv_rtp_sink`; `rtpsession.c` 的
   `rtp_session_process_rtp` 在 RTP 解析失败时会转
   `rtp_session_process_rtcp`, 本机 1.28.6 实测和 1.24.13 源码都验证过.
   但对 mux 流要让 SR 真正参与 NTP 对齐, 还必须请求一个
   `recv_rtcp_sink` pad (可接空源), 否则 `rtpbin` 不建立 `sync_src`
   路径; 见 5.7. 对端不 mux 时, 才需要独立 RTCP 端口: UDP 绑
   `port+1`, ICE 用 component 2.
2. **对称 RTP 共享 socket 只影响非 mux 路径.** mux 时 RTCP 和 RTP 共用
   一个 socket, 不需要额外绑定; 非 mux 才需要另起 RTCP socket, 涉及
   `RecvSockets` / `bind_recv_sockets` 的结构调整.
3. **ICE 同样分两种.** mux 时 `nicesrc(1)` 的混流直接接
   `rtpbin.recv_rtp_sink`; 非 mux 时才需要 `nicesrc(2)` 接
   `recv_rtcp_sink`, 并补齐 component 2 候选和 `a=rtcp`.
4. **对端必须真的发 SR.** 若对端不发/很少发, `ntp-sync` 无输入, 退化为
   "只有 jitterbuffer"; 且首个 SR 到达前会有收敛期.
5. **延迟取舍.** `latency` 越大越抗抖动, 但通话延迟越明显; 这也是
   "验证同步精度与额外延迟"要一起做的原因.
6. **版本差异.** `ntp-sync` 默认值在版本间变过, 打包固定 1.24.13,
   本机开发环境实测是 1.28.6, 行为验证要按目标版本复核.

### 5.6 建议的落地顺序

1. **直接把现有 RTP 混流接到 `rtpbin.recv_rtp_sink`**, 日志确认 mux 的
   RTCP SR 能被解析 (不需要先加 RTCP `udpsrc`);
2. **非 mux 路径再补独立 RTCP 端口/component 2**, 接 `recv_rtcp_sink`;
3. **打开 `ntp-sync` 并请求空的 `recv_rtcp_sink`**, 用合成的 RTP+SR
   断言两路 PTS 对齐;
4. 视频侧按需求选 `appsink sync=true` (简单, 有固定延迟) 或
   "tap 带 PTS + UI 调度" (低延迟, 工作量大).

### 5.7 实测结论 (GStreamer 1.28.6)

- **接收 mux**: RTP+RTCP 混流直接送 `rtpbin.recv_rtp_sink_N`,
  `rtpsession` 会把 RTCP 识别出来; 日志是
  `invalid RTP packet received` → `received RTCP packet`.
  1.24.13 源码同样有这条 fallback.
- **发送 mux**: `rtpbin.send_rtp_src_N` + `send_rtcp_src_N` 接通用
  `funnel`, 再进一个 `udpsink`/`nicesink`; 对端能收到 SR. **不要用
  `rtpfunnel`**: 它只接受 RTP, 会把 RTCP request pad 释放掉, 对端收不到 SR.
- **NTP 对齐**: `rtpbin ntp-sync=true` 下, 收到 SR+SDES 会触发
  `gst_rtp_bin_associate` 并写入 `ts-offset`. 但 mux 接收时还必须请求一个
  `recv_rtcp_sink_N` pad (可接空源/`fakesink`), 否则 `rtpbin` 不建立
  `sync_src` 路径, SR 只更新统计、不做音画对齐. 空源会报
  `Got data flow before segment event`; 不影响 `ts-offset`, 但正式实现
  最好补一个 segment 事件或接一个安静的 RTCP 源.
- **PLI/FIR**: 在同一个 `rtpbin` session 里, PLI 从 `recv_rtcp_sink` 进入后,
  `rtpsession` 会向上游发 `GstForceKeyUnit`; `x264enc` 实测输出关键帧.
  发送和接收分属两个 pipeline 时, 这个事件没有去处.

### 5.8 落地状态 (2026-12)

已落地并有无头回归覆盖:

- **接收 (SIP 普通 RTP)**: `RtpRecvConfig.sip = Some(SipRecvConfig)` 时
  `rtp_recv` 建一个 `rtpbin`; 音频 session 0、视频 session 1, mux 流直接进
  `recv_rtp_sink`, 非 mux 的 RTCP 走独立 udpsrc + `recv_rtcp_sink`. mux 时
  用空 `appsrc` 占住 `recv_rtcp_sink` 建立 `sync_src`. 不开 `sip` 的录像/
  监控路径仍是原来的直连 depay, 行为不变.
- **接收/发送 (ICE)**: `ice_media` 改为单 `rtpbin`: 每路媒体一个 session,
  `nicesrc(1)` 收 RTP、`nicesrc(2)` 收非 mux RTCP, 发送侧
  `send_rtp_src` + `send_rtcp_src` 经通用 `funnel` 进 `nicesink(1)`.
  `x264enc`/`opusenc` 与 rtpbin 同 pipeline, PLI 能直接送达编码器.
- **SR**: ICE 发送侧由 rtpbin 自动产生 SR; 回归测试在对端收到 PT=200.
- **BUNDLE**: `IceMediaConfig.bundle=true` 时音视频共用一个 agent/5-tuple、
  一个 rtpbin session, 发送侧 `rtpfunnel` 合两路 RTP 再进 `send_rtp_sink_0`;
  SIP answer 只有在 offer 带 `a=group:BUNDLE` + 两条 `a=mid` 且都声明
  `a=rtcp-mux` 时才走该路径, 否则维持分开的 5-tuple.
- **视频 tap**: ICE 的 appsink 改为 `sync=true`, 按 rtpbin 的 PTS 渲染;
  仍保留 drop/max-buffers 防止慢消费者积压.

未落地: 普通 RTP `rtp_send` 还没有接 rtpbin (ICE 发送已接); 主动 PLI
(丢包触发) 与 PLI/FIR 统计仍未做. 板上 1.24.13 复核见 tasks 0.11.

完整实现流程（模块、时序、测试证据、review 顺序）见
[sip-ice-media-transport.md](sip-ice-media-transport.md).

## 6. 附: 视频帧交给 Slint 上屏的拷贝次数

`video-frame` 是 `MainWindow` 上的 `in property <image>`
(`crates/call-ui/ui/main.slint:26`), 分别下发给通话页
(`main.slint:443-447`) 和监控页 (`main.slint:439-443`), 由
`Image { source: root.video-frame; image-fit: contain; }` 消费
(`ui/in_call_page.slint:4-15`).

```mermaid
flowchart TD
    A["avdec_h264 输出 I420/NV12"] -->|"copy 1: videoconvert → RGBA"| B["appsink pull_sample<br/>VideoFrame 只做 map"]
    B --> C["RawVideoFrame: &[u8] 借用<br/>零拷贝"]
    C -->|"copy 2: 逐行 memcpy"| D["SharedPixelBuffer"]
    D --> E["invoke_from_event_loop<br/>移动 Arc 指针"]
    E --> F["Image::from_rgba8<br/>零拷贝包装"]
    F --> G["set_video_frame<br/>属性引用, 零拷贝"]
    G --> H["femtovg 上传纹理<br/>copy 3: CPU → GPU"]
    H --> I["GPU 采样/缩放/绘制"]
```

| 环节                                     | 位置                                | 拷贝            |
| ---------------------------------------- | ----------------------------------- | --------------- |
| 解码后转 RGBA (含可选 `videoscale` 限宽) | GStreamer `videoconvert`            | ✅ 全帧         |
| appsink 取帧                             | `rtp_recv/receiver.rs:327-347`      | ❌ refcount/map |
| 回调控件                                 | `crates/call-ui/src/misc/video.rs:16-49` | ❌              |
| 逐行拷入 `SharedPixelBuffer`             | `misc/video.rs:34-39`                    | ✅ 全帧         |
| `invoke_from_event_loop`                 | `misc/video.rs:43`                       | ❌ 指针移动     |
| `Image::from_rgba8` / `set_video_frame`  | `misc/video.rs:45`                       | ❌ 句柄         |
| 渲染器上传纹理                           | femtovg                             | ✅ CPU → GPU    |

逐行拷贝必须存在的原因: `RawVideoFrame.data` 是借用 (生命周期到回调结束),
`SharedPixelBuffer` 要求紧凑排列 (GStreamer 行可能有 stride padding), 且
`slint::Image` 不是 `Send`, 跨线程只能传 `SharedPixelBuffer`. 限宽由
`tap_max_width` 在 GStreamer 侧完成, 后续拷贝按小尺寸计价
(`rtp_recv/config.rs:28-38`).

真正的零拷贝路径是借用 OpenGL 纹理
(`slint::BorrowedOpenGLTextureBuilder`, Slint 1.19 导出), 前提是
GStreamer 侧 `glupload` 出纹理并与 Slint 共享 GL context; 当前未采用.

## 7. 关键文件

| 文件                                        | 作用                                                      |
| ------------------------------------------- | --------------------------------------------------------- |
| `crates/ipcam-gst/src/rtp_recv/receiver.rs` | RTP 接收管线: 两条轨、tap/录像/播放分支、统计、EOS 收尾   |
| `crates/ipcam-gst/src/rtp_recv/config.rs`   | `RtpRecvConfig`: 端口/codec/tap/共享 socket 配置          |
| `crates/ipcam-gst/src/ice_media.rs`         | ICE 收流管线 (`nicesrc`), tap appsink 显式 `sync=false`   |
| `crates/ipcam-gst/src/ingest/track.rs`      | 监控观景管线, tap appsink 显式 `sync=false`               |
| `crates/ipcam-gst/src/rtp_send/chain.rs`    | 发送链, `udpsink sync=true` 按 PTS 限速                   |
| `crates/ipcam-gst/src/gstutil.rs`           | `disable_sink_async` 等样板 (只关 async, 不动 sync)       |
| `crates/call-ui/src/media/mod.rs`           | `start_receiver`: 把协商结果组装成 `RtpRecvConfig`        |
| `crates/call-ui/src/session/types.rs`       | `RecvSockets` / `bind_recv_sockets`: RTP 对称 socket 绑定 |
| `crates/call-ui/src/session/ice.rs`         | SDP answer 的 `a=mid` / `a=rtcp-mux` 镜像                 |
| `crates/call-ui/src/misc/video.rs`               | 帧 → `SharedPixelBuffer` → Slint 属性                     |
| `crates/call-ui/ui/main.slint`              | `video-frame` 属性与页面下发                              |
| `docs/pitfalls.md`                          | 已有的同步待办与 ICE/RTCP 踩坑记录                        |
