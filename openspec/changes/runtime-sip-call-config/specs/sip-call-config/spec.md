## ADDED Requirements

### Requirement: 非核心 SIP 通话配置按通话读取

`call-ui` worker SHALL 在主叫拨号和被叫来电开始时，从 kv 读取并解析当前非核心 SIP 通话配置，生成该通电话的不可变 `CallConfig` 快照。

非核心配置 MUST 至少包含：

- ICE 开关
- STUN URI
- 音频源
- 视频源
- 视频最大宽度
- 音频/视频 RTP 端口

#### Scenario: 修改 ICE 开关后下一通生效

- **WHEN** 用户修改 ICE 开关并保存，然后发起或接听下一通电话
- **THEN** 该通电话 MUST 使用保存后的 ICE 开关
- **AND** 该通电话的 SDP offer/answer MUST 按新开关附带或不附带 ICE 参数

#### Scenario: 当前通话使用启动快照

- **WHEN** 一通电话已建立，用户随后修改 ICE、媒体源、限宽或 RTP 端口
- **THEN** 当前通话 MUST 继续使用该通电话开始时的 `CallConfig` 快照
- **AND** 当前通话的媒体或 re-INVITE 行为 MUST NOT 被后续修改影响

#### Scenario: 非核心配置变更不触发重新注册

- **WHEN** 用户保存非核心 SIP 通话配置
- **THEN** `SipClient` MUST 保持原注册状态
- **AND** MUST NOT 发送 REGISTER 注销或重新注册
- **AND** MUST NOT 重建 SIP worker 线程

### Requirement: 注册身份保持启动配置

`server`、`username`、`password`、`expires`、`local_ip` SHALL 继续作为 `SipClient` 的启动配置，MUST NOT 参与每通电话的 `CallConfig` 快照。

#### Scenario: 修改注册身份不热重载

- **WHEN** 用户修改服务器地址、账号、密码、注册有效期或本机 IP 并保存
- **THEN** 当前 `SipClient` MUST 继续使用启动时的注册身份
- **AND** 界面 MUST 告知该配置需要重启后生效
- **AND** MUST NOT 声称“下一通生效”

#### Scenario: 注册状态不受非核心配置影响

- **WHEN** 用户只修改 ICE、STUN、媒体源、限宽或 RTP 端口
- **THEN** 已注册状态 MUST 保持不变
- **AND** MUST NOT 产生“注册失败”或“重新注册”事件

### Requirement: 非法通话配置拒绝本次通话

运行时读取 SHALL 在配置解析失败时返回错误，MUST NOT 沿用上一份有效配置。kv 缺失时 MUST 使用既有默认值。

- 来电入口 MUST 向 UI 投递错误通知，并以 `480 Temporarily Unavailable` 拒绝该通来电。
- 拨号入口 MUST 在占用占线槽位前读取配置；失败时通知 UI 并中止，MUST NOT 发起 INVITE 或留下占线槽位。

#### Scenario: 非法媒体源拒绝来电

- **WHEN** 用户保存的音频源或视频源无法解析，随后有来电
- **THEN** 本地 MUST 以 `480 Temporarily Unavailable` 拒绝该来电
- **AND** UI MUST 收到包含解析错误的错误通知
- **AND** MUST NOT 使用上一份有效配置接通

#### Scenario: 非法媒体源中止拨号

- **WHEN** 用户保存的音频源或视频源无法解析，随后发起拨号
- **THEN** 本地 MUST NOT 发送 INVITE
- **AND** 占线槽位 MUST 保持空闲
- **AND** UI MUST 收到包含解析错误的错误通知

#### Scenario: kv 缺失使用默认值

- **WHEN** 某个非核心配置键在 kv 中不存在
- **THEN** 运行时读取 MUST 使用与启动解析一致的默认值
- **AND** MUST NOT 返回空配置或部分初始化的 `CallConfig`

### Requirement: CLI 覆盖优先级保持不变

非核心通话配置的运行时读取 SHALL 保持 `CLI 覆盖 > kv > 内置默认` 的优先级。

#### Scenario: CLI 覆盖压过 kv

- **WHEN** 启动时某个非核心字段由 CLI 覆盖，用户随后在设置页修改同一字段
- **THEN** 下一通电话 MUST 继续使用 CLI 覆盖值
- **AND** 设置页 MUST NOT 声称该字段已经按用户输入生效

### Requirement: 设置页按生效方式提示

SIP 设置页 SHALL 区分非核心通话配置和注册身份配置的生效方式。

#### Scenario: 非核心配置保存提示

- **WHEN** 用户保存 ICE、STUN、媒体源、限宽或 RTP 端口
- **THEN** 成功提示 MUST 表达“下一通生效”

#### Scenario: 注册身份保存提示

- **WHEN** 用户保存服务器、账号、密码、注册有效期或本机 IP
- **THEN** 成功提示 MUST 表达“重启后生效”
