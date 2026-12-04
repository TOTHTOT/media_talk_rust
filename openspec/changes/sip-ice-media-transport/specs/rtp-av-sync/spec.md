## ADDED Requirements

### Requirement: 接收侧统一走 rtpbin

SIP/RTP 与 ICE 接收侧 SHALL 用 `rtpbin` 统一管理 RTP session、jitterbuffer 与 RTCP。每路 5-tuple SHALL 对应一个 `rtpbin` session；MUST NOT 继续使用裸 `udpsrc/nicesrc → depay` 且没有 jitterbuffer 的拓扑。

#### Scenario: 普通 RTP 接收
- **WHEN** 收到 SIP/RTP 的音频/视频
- **THEN** 每路媒体 SHALL 进入各自的 `rtpbin` session
- **AND** RTCP SHALL 进入同一个 session 的 `recv_rtcp_sink`

#### Scenario: ICE 接收
- **WHEN** ICE 连通且媒体管线启动
- **THEN** `nicesrc(1)` 的 RTP SHALL 进入 `rtpbin.recv_rtp_sink`
- **AND** 非 mux 时 `nicesrc(2)` 的 RTCP SHALL 进入 `recv_rtcp_sink`

### Requirement: RTP/RTCP 混流接收

对端 `a=rtcp-mux` 时，RTP 与 RTCP 混流 SHALL 直接进入 `rtpbin.recv_rtp_sink`；`rtpsession` 会按包内容识别 RTCP。MUST NOT 为 mux 写自定义拆包元素或引入不可用的 `rtpdemux`。

#### Scenario: mux 流中的 SR
- **WHEN** 对端把 RTCP SR 发到 RTP 同端口/同 component
- **THEN** `rtpbin` MUST 解析出 SR
- **AND** MUST NOT 因“不是 RTP”而丢弃或报错

#### Scenario: mux 流中的 PLI/FIR
- **WHEN** 对端把 PLI/FIR 发到 RTP 同端口/同 component
- **THEN** `rtpsession` MUST 识别反馈
- **AND** 后续 SHALL 能触发关键帧逻辑

### Requirement: mux 接收的同步路径

mux 接收时，实现 MUST 额外请求一个 `recv_rtcp_sink` pad（可接空源/`fakesink`），以建立 `rtpbin` 的 `sync_src` 路径。该 pad 是 GStreamer 内部 pad，MUST NOT 被描述成网络上的 component 2。未请求该 pad 时，SR 只更新统计、MUST NOT 被当作已完成音画对齐。

#### Scenario: 请求空 pad 后 SR 生效
- **WHEN** mux 接收且请求了空 `recv_rtcp_sink`
- **THEN** 收到 SR+SDES 后 `rtpbin` MUST 计算并写入 `ts-offset`

#### Scenario: 未请求空 pad
- **WHEN** mux 接收但没有 `recv_rtcp_sink`
- **THEN** 实现 MUST 不宣称已做 NTP 对齐
- **AND** 测试 MUST 覆盖这条负例，防止误判

### Requirement: NTP 同步与 jitterbuffer

接收 session SHALL 开启 `ntp-sync=true`，配置合理的 `latency`，并为每个 PT 提供正确的 `clock-rate`。视频 caps MUST 带 `clock-rate=90000`；音频 MUST 使用协商的采样率（当前 Opus 为 48000）。两路 MUST 共享同一个 pipeline clock/base_time。

#### Scenario: 两路 PTS 同基准
- **WHEN** 音视频两路都收到有效 SR
- **THEN** 两路 PTS MUST 映射到同一时间基
- **AND** 合成测试 MUST 能断言两路 `ts-offset` 或输出 PTS 差

#### Scenario: 对端不发 SR
- **WHEN** 对端长时间不发 SR
- **THEN** 实现 SHALL 退化为只有 jitterbuffer
- **AND** MUST 在日志/状态中可区分“未同步”与“已同步”

### Requirement: 发送侧 SR

发送侧 SHALL 通过 `rtpbin` send session 或等价机制产生 RTCP SR。MUST NOT 只发 RTP 而不发 SR；否则对端无法把我们的音频/视频映射到共同时间基。

#### Scenario: 对端收到我们的 SR
- **WHEN** 本端发送音视频
- **THEN** 对端 MUST 能收到 SR
- **AND** 对端 MUST 能把两路映射到同一时间基

#### Scenario: 文件/非 live 源
- **WHEN** 发送源不是实时采集
- **THEN** 发送 pacing MUST 保持可用
- **AND** SR 的 NTP/RTP 对应关系 MUST 正确

### Requirement: 视频 tap 尊重 PTS

视频 tap/appsink SHALL 在同步模式使用 `sync=true`，或改为携带 PTS 由 UI 调度；MUST NOT 在需要同步的通话路径继续使用 `sync=false` 且不携带 PTS。

#### Scenario: 通话视频 tap
- **WHEN** 通话中视频帧进入 Slint tap
- **THEN** 帧的呈现 MUST 尊重 PTS
- **AND** MUST NOT 到达即显示、绕过同步

#### Scenario: 监控观景
- **WHEN** 摄像头监控页使用 tap
- **THEN** 它可以保持 `sync=false`（低延迟优先）
- **AND** 该行为 MUST 与通话路径区分
