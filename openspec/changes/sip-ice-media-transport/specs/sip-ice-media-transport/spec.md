## ADDED Requirements

### Requirement: 按 m-line 的传输属性

SDP offer/answer 的传输属性 MUST 按每条 m-line 独立解析和生成。`a=rtcp-mux` MUST NOT 被当成整个 offer 的单一 bool 再镜像到所有 m-line。实现 SHALL 为每条 m-line 产出 `TransportSpec`，至少包含 `rtcp_mux`、`rtcp_port`、`mid`、`bundle_group`、`rtcp_fb`、`ssrc`。

#### Scenario: 混合 offer
- **WHEN** offer 的 `m=audio` 带 `a=rtcp-mux`，`m=video` 不带
- **THEN** answer 的 `m=audio` MUST 镜像 mux
- **AND** answer 的 `m=video` MUST NOT 带 `a=rtcp-mux`
- **AND** 两条 m-line 的 RTCP 入口/端口策略分别生效

#### Scenario: 缺少 mux 属性
- **WHEN** offer 的某条 m-line 没有 `a=rtcp-mux`
- **THEN** 该 m-line SHALL 按非 mux 处理
- **AND** answer MUST 提供 `a=rtcp:<本地 RTCP 端口>`

### Requirement: ICE mux / component 2 双模式

ICE 媒体 SHALL 支持两种传输模式：

- 对端声明 `a=rtcp-mux`：RTP 与 RTCP 共用 component 1，agent SHALL 使用 `components=1`。
- 对端不声明 mux：RTP 使用 component 1，RTCP 使用 component 2，agent SHALL 使用 `components=2`，answer MUST 带 component 2 候选和 `a=rtcp:<端口>`。

#### Scenario: 手机默认 offer
- **WHEN** 对端 offer 没有 `a=rtcp-mux`，并带 `a=rtcp:<port>` 与 component 2 候选
- **THEN** 本端 SHALL 建两个 component
- **AND** answer MUST 包含 component 2 候选与本地 `a=rtcp:<port>`
- **AND** component 2 的连通性检查 MUST 能完成

#### Scenario: 桌面 Bundle 模式
- **WHEN** 对端 offer 带 `a=rtcp-mux`
- **THEN** 本端 SHALL 只建 component 1
- **AND** answer MUST 镜像 `a=rtcp-mux`
- **AND** 对端把 RTCP 发到 RTP 同端口时 MUST 能被接收

#### Scenario: component 2 失败可见
- **WHEN** 非 mux 通话的 component 2 无法连通
- **THEN** 状态 MUST 反映 RTCP 通路不可用
- **AND** MUST NOT 把“RTP 已连通”误报为“媒体完全可用”

### Requirement: 主叫 offer 策略

主叫 offer SHALL 默认使用非 mux（component 2），以兼容手机默认 offer 和未开启 Bundle mode 的对端。mux SHALL 在被叫 answer 中按 offer 镜像。该策略 SHALL 有测试固定；若后续改为可配置，默认值 MUST 保持非 mux。

#### Scenario: 主叫默认 offer
- **WHEN** 本端发起 SIP 通话
- **THEN** offer MUST NOT 声明 `a=rtcp-mux`
- **AND** offer MUST 包含 component 2 候选和 `a=rtcp:<port>`

#### Scenario: 被叫镜像 mux
- **WHEN** 对端 offer 带 `a=rtcp-mux`
- **THEN** answer MUST 镜像 mux
- **AND** MUST NOT 额外声明 component 2

### Requirement: BUNDLE 的退化与支持边界

未实现真 BUNDLE 时，answer MUST NOT 声明 `a=group:BUNDLE`；对端 SHALL 退化为每条 m-line 独立传输。实现真 BUNDLE 后，MUST 使用单 agent、单 5-tuple、一个 `rtpbin` session 承载多 SSRC/PT，并 MUST 通过 `a=mid` 正确映射 m-line。

#### Scenario: 未实现真 BUNDLE
- **WHEN** offer 带 `a=group:BUNDLE`
- **THEN** answer MUST NOT 写 `a=group:BUNDLE`
- **AND** 每条 m-line MUST 保留自己的 ICE 凭据/候选
- **AND** 通话仍可用

#### Scenario: 真 BUNDLE（后续）
- **WHEN** 本端接受 BUNDLE
- **THEN** 所有 m-line MUST 共用一个 5-tuple
- **AND** RTP/RTCP MUST 按 mux 或 component 2 规则进入同一个 session
- **AND** 音频/视频 SSRC/PT MUST 能正确路由

### Requirement: TURN relay

配置 TURN 时，ICE agent SHALL 生成 relay 候选并把它们写进 SDP；未配置 TURN 时 MUST NOT 伪造 relay 候选。TURN 凭据 MUST NOT 出现在日志或 UI 明文中。

#### Scenario: 对称 NAT 走 relay
- **WHEN** 双方 host/srflx 候选无法配对，且配置了可用 TURN
- **THEN** ICE SHALL 使用 relay 候选建立通路

#### Scenario: 未配置 TURN
- **WHEN** 没有 TURN 配置
- **THEN** SDP MUST NOT 包含 relay 候选
- **AND** 跨对称 NAT 失败时 MUST 暴露为 ICE Failed

### Requirement: RTP/RTCP 端口

非 mux 的 UDP 或 ICE 传输 SHALL 为 RTP 与 RTCP 分配成对端口/socket。answer 的 `a=rtcp` MUST 等于实际绑定的 RTCP 端口；MUST NOT 依赖“RTP 端口 + 1”而不校验占用。mux 时 SHALL 复用同一个 socket/component，不额外绑定 RTCP。

#### Scenario: 非 mux UDP
- **WHEN** 对端不 mux 且使用普通 RTP
- **THEN** 本端 MUST 绑定 RTP 与 RTCP 两个 socket
- **AND** answer MUST 带实际 RTCP 端口

#### Scenario: 端口被占用
- **WHEN** 首选 RTP/RTCP 端口不可用
- **THEN** 本端 SHALL 回退临时端口
- **AND** SDP MUST 写回退后的实际端口
