## MODIFIED Requirements

### Requirement: 媒体经 nicesink / nicesrc 收发

媒体 SHALL 经 ICE 选定通路收发: 发送走 nicesink, 接收走 nicesrc. 非 BUNDLE 时每路媒体 MUST 使用独立 agent/stream；BUNDLE 时所有 m-line SHALL 共用一个 agent/stream。RTP SHALL 使用 component 1；RTCP SHALL 在 `a=rtcp-mux` 时使用 component 1，非 mux 时使用 component 2。视频 SHALL 为 H264/H265，音频 SHALL 为 Opus 48kHz 双通道（当前媒体链能力）；PT 与 clock-rate MUST 按 SDP 协商结果设置，MUST NOT 写死 96/111。

#### Scenario: 连通后双向收发
- **WHEN** ICE 状态可达且两端媒体管线已启动
- **THEN** 视频与音频数据 SHALL 在选定通路上双向流动

#### Scenario: 编码参数按协商
- **WHEN** 构造 ICE 媒体管线
- **THEN** 视频/音频的 PT 和 clock-rate MUST 取自 SDP 协商结果
- **AND** MUST NOT 写死视频 96、音频 111

#### Scenario: RTCP 走 component 1 或 2
- **WHEN** 对端 offer 带 `a=rtcp-mux`
- **THEN** RTCP MUST 走 component 1
- **WHEN** 对端 offer 不带 `a=rtcp-mux`
- **THEN** RTCP MUST 走 component 2
- **AND** answer MUST 带 component 2 候选与 `a=rtcp:<port>`

#### Scenario: 挂断清理媒体通路
- **WHEN** 通话挂断
- **THEN** pipeline MUST 先置 `Null` 再 close agent
- **AND** MUST NOT 残留收发
