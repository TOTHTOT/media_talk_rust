## ADDED Requirements

### Requirement: SDP 反馈协商

SDP offer/answer SHALL 按 PT 解析和生成 `a=rtcp-fb`。实现 MUST 记录对端支持的反馈类型（至少 `nack pli`、`ccm fir`、`nack`），并按协商结果决定是否发送对应反馈。未协商的反馈类型 MUST NOT 主动发送。

#### Scenario: 对端支持 PLI
- **WHEN** 对端 SDP 包含 `a=rtcp-fb:<pt> nack pli`
- **THEN** 本端 MAY 向对端发送 PLI
- **AND** 本端 answer MUST 按自身能力声明是否支持接收 PLI

#### Scenario: 对端不支持反馈
- **WHEN** 对端 SDP 没有对应 `a=rtcp-fb`
- **THEN** 本端 MUST NOT 发送该类型反馈

### Requirement: 接收 PLI/FIR 触发关键帧

收到对端的 PLI 或 FIR 时，`rtpsession` SHALL 把它转成上游 `GstForceKeyUnit`；发送侧编码器 MUST 在合理时间内输出关键帧。该链路要求发送与接收在同一个 `rtpbin` session；若分离，实现 MUST 提供等价的桥接，MUST NOT 让反馈事件静默丢失。

#### Scenario: PLI 到达编码器
- **WHEN** 对端发送 PLI 且本端正在发送视频
- **THEN** 编码器 MUST 输出新的关键帧
- **AND** 日志/统计 MUST 能看到 PLI 计数

#### Scenario: 收发分离
- **WHEN** 发送和接收使用不同 pipeline/session
- **THEN** 实现 MUST 显式桥接反馈到编码器
- **AND** MUST NOT 依赖 `GstForceKeyUnit` 自动跨 pipeline

### Requirement: 主动发送 PLI

接收侧检测到视频丢包/解码失败时，SHALL 能向对端发送 PLI（或 FIR），请求关键帧。发送 MUST 受 SDP 协商约束，并 MUST 有速率限制，避免反馈风暴。

#### Scenario: 丢包触发 PLI
- **WHEN** 视频接收检测到持续丢包且对端支持 PLI
- **THEN** 本端 SHALL 发送 PLI
- **AND** 对端 SHOULD 返回关键帧

#### Scenario: 反馈限速
- **WHEN** 连续丢包
- **THEN** PLI 发送 MUST 限速/去重
- **AND** MUST NOT 每帧都发

### Requirement: NACK/RTX（后续阶段）

若启用 NACK/RTX，发送侧 SHALL 使用 `rtprtxsend`/`rtpstorage` 缓存已发 RTP，接收侧 SHALL 使用 `rtprtxreceive` 还原重传包；SDP MUST 协商 RTX PT（`a=rtpmap:<rtx-pt> rtx/90000`、`a=fmtp:<rtx-pt> apt=<media-pt>`）。未启用时 MUST NOT 声明 RTX。

#### Scenario: NACK 重传
- **WHEN** 接收侧发现丢包且双方协商了 NACK/RTX
- **THEN** 发送侧 SHALL 按 NACK 重传对应包
- **AND** 接收侧 SHALL 用 RTX 流恢复原包

#### Scenario: 未协商 RTX
- **WHEN** 双方没有协商 RTX
- **THEN** 实现 MUST NOT 发送 RTX 包
- **AND** 丢包恢复只能依赖 PLI/FIR 关键帧

### Requirement: 反馈可观测

通话状态/统计 SHALL 能显示 PLI/FIR/NACK 的发送/接收计数，便于判断“画面花了但没请求关键帧”还是“请求了但对端没响应”。

#### Scenario: 统计可读
- **WHEN** 通话中发生 PLI/FIR/NACK
- **THEN** 计数 MUST 单调增长
- **AND** 挂断后 MUST 复位
