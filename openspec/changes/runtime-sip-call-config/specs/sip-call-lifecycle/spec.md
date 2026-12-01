## ADDED Requirements

### Requirement: 每通通话资源有明确所有权

`call-ui` SHALL 把每通电话的 dialog、媒体管线、RTP socket、ICE agent、re-INVITE 路由和占线槽位归属到该通电话的生命周期；SIP worker、`SipClient`、注册状态和视频 tap MUST 跨通话保留。

#### Scenario: 本地挂断释放通话资源

- **WHEN** 用户在已接通通话中点击挂断
- **THEN** 发送端媒体 MUST 先停止
- **AND** 接收端媒体 MUST 随后停止
- **AND** RTP socket 与端口 MUST 在该通话任务结束后释放
- **AND** 占线槽位 MUST 清空

#### Scenario: 对端挂断释放通话资源

- **WHEN** 对端发送 BYE 或取消当前 dialog
- **THEN** 本地 MUST 停止该通电话的接收与发送媒体
- **AND** MUST 摘除该 dialog 的 re-INVITE 路由
- **AND** 占线槽位 MUST 清空

#### Scenario: 呼叫失败也释放资源

- **WHEN** 主叫 INVITE 被拒、超时或媒体启动失败
- **THEN** 已绑定的 RTP socket MUST 释放
- **AND** 已创建的 ICE agent MUST 关闭
- **AND** 占线槽位 MUST 清空

### Requirement: 收尾顺序固定

通话媒体收尾 SHALL 保持“先发送端、再接收端、最后 ICE agent”的顺序，避免挂断后仍向对端发送 RTP。

#### Scenario: 普通 RTP 顺序

- **WHEN** 通话使用普通 RTP 并结束
- **THEN** `RtpSender::stop` MUST 先于 `RtpReceiver::stop`
- **AND** 接收端 MUST 注入 EOS 并把 pipeline 置为 `Null`

#### Scenario: ICE 顺序

- **WHEN** 通话使用 ICE 并结束
- **THEN** nicesink/nicesrc 媒体管线 MUST 先停止
- **AND** 音频与视频 ICE agent MUST 随后关闭

### Requirement: 占线槽位异常安全

通话任务 SHALL 使用 `CallGuard` 管理占线槽位；无论正常返回、提前返回还是 panic，槽位 MUST 最终回到 `None`。

#### Scenario: 正常结束清空槽位

- **WHEN** 通话任务正常结束
- **THEN** `call_ctl_tx` MUST 为 `None`

#### Scenario: 异常路径清空槽位

- **WHEN** 通话任务在未显式调用收尾函数前退出
- **THEN** `CallGuard` 的 Drop MUST 清空 `call_ctl_tx`
- **AND** 后续来电/拨号 MUST NOT 被误判为占线

### Requirement: re-INVITE 路由异常安全

主叫与被叫 SHALL 都使用 `CallGuard` 管理 `CallRoutes` 条目；任意退出路径 MUST 摘除对应 dialog 的路由。

#### Scenario: 主叫所有退出路径摘路由

- **WHEN** 主叫通话被拒、失败、正常挂断或 panic
- **THEN** `routes` 中对应 `DialogId` 的条目 MUST 被移除

#### Scenario: 被叫所有退出路径摘路由

- **WHEN** 被叫拒接、超时、对端取消、正常挂断或 panic
- **THEN** `routes` 中对应 `DialogId` 的条目 MUST 被移除

### Requirement: UI 媒体残留清理

通话进入 `Terminated` 或 `Failed` 终态时，SHALL 清空 `video-frame`，避免上一通最后一帧残留到主页或下一通。

#### Scenario: 挂断后黑屏

- **WHEN** 通话结束事件到达 UI
- **THEN** `video-frame` MUST 被设置为空图像
- **AND** 返回主页或进入下一通时 MUST NOT 显示上一通最后一帧

### Requirement: RTP 端口可复用

同一进程内连续通话 SHALL 能在上一通结束后重新绑定相同的本机 RTP 端口。

#### Scenario: 连续通话复用端口

- **WHEN** 第一通电话使用配置端口并结束，随后第二通电话开始
- **THEN** 第一通占用的 RTP socket MUST 已释放
- **AND** 第二通 MUST 能绑定同一组配置端口，或按既有策略回退临时端口
