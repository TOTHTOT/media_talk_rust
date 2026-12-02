## ADDED Requirements

### Requirement: 注册身份变更显式应用

`server`、`username`、`password`、`expires`、`local_ip` 的修改 SHALL 只有在用户执行“应用并重连”后才触发 `SipClient` 重建；普通编辑和保存 MUST NOT 立即注销或重连。

#### Scenario: 编辑身份字段不重连

- **WHEN** 用户编辑服务器、账号、密码、注册有效期或本机 IP 并暂时离开输入框
- **THEN** 当前 `SipClient` MUST 保持原注册状态
- **AND** MUST NOT 发送 REGISTER 注销或创建新 client

#### Scenario: 应用并重连后生效

- **WHEN** 空闲状态下用户点击“应用并重连”，且新身份通过校验
- **THEN** 系统 MUST 重建 `SipClient` 并重新注册
- **AND** 后续拨号和来电 MUST 使用新身份

### Requirement: 重载只在空闲时执行

身份重载 SHALL 在 `call_ctl_tx == None` 且 `routes` 为空时执行；通话中或通话资源回收中请求 MUST NOT 停止当前 `SipClient`。

#### Scenario: 通话中请求被拒绝

- **WHEN** 通话进行中用户请求应用新的注册身份
- **THEN** 系统 MUST 保留当前通话和当前 `SipClient`
- **AND** MUST 拒绝本次应用并提示“通话资源回收中，请稍后再试”
- **AND** MUST 记录 `slot_busy` / `route_count` 日志
- **AND** MUST NOT 排队或自动应用

#### Scenario: 挂断回收窗口请求被拒绝

- **WHEN** UI 已收到 `Terminated` 回到空闲，但 slot 或 routes 尚未清空
- **THEN** 系统 MUST 拒绝本次应用
- **AND** 日志 MUST 能看出是 `slot_busy` 还是 `route_count` 非空

### Requirement: 同一时间只有一个注册中的 client

身份重载 SHALL 保证同一时间最多一个 `SipClient` 处于 REGISTER 成功状态；新 client MUST 在旧 client 停止并完成注册循环收尾后才创建并发送 REGISTER。

#### Scenario: 新身份语法错误

- **WHEN** 新身份的 server、端口、账号、expires 或 local_ip 非法
- **THEN** 系统 MUST 报错
- **AND** 旧 client MUST 继续运行并保持注册
- **AND** MUST NOT 停止旧 client

#### Scenario: 旧 client 停止后才注册

- **WHEN** 新身份解析通过
- **THEN** 系统 MUST 先把状态栏 SIP 图标置红
- **AND** MUST 先停止旧 client
- **AND** MUST 在旧 client 注册循环退出后才创建并注册新 client
- **AND** MUST NOT 出现两个同时注册成功的 client

### Requirement: 失败保持未注册且可再次应用

新 client 创建失败或注册失败时，系统 SHALL 显示红色未注册状态，并保持 worker 可处理后续应用请求；MUST NOT 回滚旧身份，MUST NOT 退出 worker。

#### Scenario: 新 client 创建失败

- **WHEN** 新身份的 local_ip 无法绑定，或 server 无法创建 `SipClient`
- **THEN** UI MUST 显示注册失败
- **AND** 状态栏 SIP 图标 MUST 为红色
- **AND** worker MUST 继续处理下一次“应用并重连”

#### Scenario: 新身份注册失败

- **WHEN** 新 client 的 `process_register` 返回永久失败，或注册循环异常退出
- **THEN** 系统 MUST 停止新 client
- **AND** UI MUST 显示红色未注册和错误原因
- **AND** worker MUST 保持存活，等待用户修正后再次应用
- **AND** MUST NOT 自动恢复旧身份

### Requirement: 重连状态可见

身份重载期间 UI SHALL 复用状态栏 SIP 图标显示注册状态，并在应用时更新账号显示。

#### Scenario: 开始重连

- **WHEN** 身份重载开始
- **THEN** 状态栏 SIP 图标 MUST 变为红色
- **AND** 状态栏账号 MUST 切到新的 `username@server`

#### Scenario: 重连成功

- **WHEN** 新身份注册成功
- **THEN** 状态栏 SIP 图标 MUST 变为绿色
- **AND** UI MUST 显示已注册

#### Scenario: 重连失败

- **WHEN** 新身份创建或注册失败
- **THEN** 状态栏 SIP 图标 MUST 保持红色
- **AND** UI MUST 显示注册失败原因
- **AND** 状态栏账号 MUST 保留失败身份的显示，便于现场核对

### Requirement: 重载不改变通话配置语义

身份重载只重建 `SipClient`，MUST NOT 改变 `GuiSipOverrides` / `load_call_config`、每通 `CallConfig` 快照或当前通话资源。

#### Scenario: 重载后下一通配置不变

- **WHEN** 身份重载完成
- **THEN** 下一通电话 MUST 继续按当前 kv 的 `CallConfig` 读取 ICE/媒体源/端口/限宽
- **AND** MUST NOT 因身份重载重置这些配置

#### Scenario: 通话资源不被身份重载接管

- **WHEN** 身份重载在空闲状态执行
- **THEN** 当前没有 dialog/媒体/ICE 需要迁移
- **AND** MUST NOT 修改或停止任何每通通话资源

### Requirement: 重载请求串行化

多个身份重载请求 SHALL 串行执行；MUST NOT 并发创建多个 `SipClient` session。

#### Scenario: 快速连续应用

- **WHEN** 用户在一次重载完成前连续点击“应用并重连”
- **THEN** 系统 MUST 串行处理
- **AND** MUST NOT 同时运行两个 `run_session`
- **AND** 最终注册身份 MUST 是最后一次成功应用的请求
