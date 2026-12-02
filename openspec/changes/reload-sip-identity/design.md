## Context

`SipClient` 的身份参数在构造时固定：

```text
server_addr
client_addr（local_ip 决定）
register_name / username / password
registration_duration（expires）
sip_server_uri
contact
```

`process_register(&self)` 和 `run_incoming_loop(&self, ...)` 都借用 `SipClient`。当前 `worker::run` 把 client 和这些 future 放在同一个函数作用域里，因此不能原地替换 client。

同时，设置页当前是“编辑即保存 kv”，没有“应用并重连”的动作。身份字段如果每输入一个字符就重建 client，会造成频繁注销/注册。

本设计在 `runtime-sip-call-config` 的 `SipIdentity` 拆分基础上实现显式、空闲时、失败红灯的 client 重建；不做回滚，也不做通话中 pending。

## Goals / Non-Goals

**Goals:**

- `server` / 账号 / 密码 / `expires` / `local_ip` 变化后，用户点击“应用并重连”即可生效，无需重启程序。
- 重建期间不出现两个同时注册的 `SipClient`。
- 通话中/回收中不能重载；请求被拒绝并提示。
- 新配置语法错误时旧 client 保持运行；创建/注册失败时状态栏红灯，worker 保持存活，可再次应用。
- UI 复用状态栏 SIP 图标：绿 = 已注册，红 = 未注册/失败。
- 不影响 `runtime-sip-call-config` 的每通 `CallConfig` 快照。

**Non-Goals:**

- 不做双 client 零停机。
- 不做 last_good 回滚。
- 不做通话中 pending / 排队。
- 不修改 `ipcam-sip` 的 `SipClient` 公开 API。
- 不改变注册状态机的 `process_register` 返回值语义。
- 不处理 GStreamer 线程回收优化。

## Decisions

### D1：稳定 worker，按 session 重建 client

把当前 `worker::run` 拆成：

```text
worker_main（线程 + tokio runtime + 稳定 cmd_rx，常驻）
  └─ build_session(identity, &ui) → SessionParts
  └─ run_session(parts, &mut cmd_rx, ...) → SessionExit
        SipClient
        process_register
        run_incoming_loop
        state_loop
        select 循环
```

`run_session` 返回：

```rust
enum SessionExit {
    Shutdown,
    Reload(SipIdentity),
    Idle,
}
```

- `Shutdown`：命令通道关闭 / 窗口退出。
- `Reload(identity)`：旧 session 已停止，外层用新身份创建下一轮 session。
- `Idle`：建 client 或注册失败，旧 client 已停止，外层等待下一次 `ReloadIdentity`。

`routes` / `call_ctl_tx` / `cmd_rx` 都由外层稳定持有，`run_session` 通过引用使用。`build_session` 只创建 `SipClient`、credential、dialog state channel 和 `local`，不 `spawn_endpoint`；endpoint 在 `run_session` 开始时才启动。

理由：

- `Box::pin(client.process_register())` 仍借用 client；不能在 future 存活时 move/drop client。
- 函数作用域结束是最可靠的 future 先于 client 销毁方式。
- 不需要重建 UI 命令通道，也不需要重绑 UI 回调。

### D2：身份通过 kv + 显式命令

```text
身份字段编辑 → 写 kv（保持现状）
“应用并重连” → WorkerCmd::ReloadIdentity
worker 收到命令 → resolve_identity_for_apply(store, overrides)
```

- `WorkerCmd` 不携带 `SipIdentity`；它目前派生 `Clone/PartialEq/Eq`，unit variant 不破坏这些派生。
- worker 在应用时现读 kv，并叠加 CLI 覆盖，保证 `CLI > kv > 默认` 的优先级不变。
- 不需要额外的 `SipIdentityStore`，避免 UI 与 worker 两份身份状态漂移。

### D3：显式“应用并重连”，不逐字符重载

身份字段仍然可以编辑并保存 kv，但只有点击“应用并重连”才触发 client 重建。

理由：

- 文本输入逐字符更新，不能每个字符都注销/注册。
- 用户需要明确知道“会短暂断线”。
- 通话中不能应用，UI 可以禁用/提示。

### D4：空闲门控在 worker，拒绝而非 pending

重载前必须检查：

```text
call_ctl_tx == None
routes 为空
```

如果 UI 全屏通话页遮住设置页，仍然要在 worker 再检查一次，防止自动化、竞态或未来 UI 变化绕过。

策略：

- 不满足时 `warn!` 并提示“通话资源回收中，请稍后再试”，旧 session 继续运行。
- 不做 pending、不做轮询；用户挂断后重新点一次即可。
- 每次检查记录 `slot_busy` / `route_count`，用于确认挂断回收窗口的竞态。

### D5：先严格解析，再停旧 client

顺序：

```text
1. resolve_identity_for_apply(store, overrides)
   失败 → toast 报错，旧 client 继续运行，结束
2. UI 事件 Reloading { account }
   → 状态栏 SIP 图标变红，账号切到新 username@server
3. 旧 client.stop()
4. 等待旧 run_session 退出 / 注册循环收尾 / endpoint 收尾
5. 返回 SessionExit::Reload(new_identity)
6. 外层 build_session(new_identity)
   失败 → RegisterFailed，进入无身份等待
7. 新 session spawn_endpoint + process_register + run_incoming_loop
8. 注册成功 → Registered（绿灯）
   注册失败 → RegisterFailed（红灯），返回 Idle 等待
```

第 6 步之前旧 client 已经停止，所以不会出现两个同时注册的 client。新 client 只在旧 session 退出后创建。

### D6：失败不退出 worker

- 新 client 创建失败、注册永久失败（401/403/404）、incoming/state loop 错误：停 client，`RegisterFailed`，回到无 session 的 `worker_main`。
- `worker_main` 继续处理 `ReloadIdentity`，用户修正配置后无需重启程序。
- 初始启动失败同样走这条路径：红灯，设置页改完再应用。

### D7：失败语义

- 语法错误（server 非法、端口 0、空账号、`expires = 0`、local_ip 非法）：toast 报错，旧注册不动（绿灯）。
- 格式合法但建 client/注册失败：红灯；不回滚；worker 继续等下一次应用。
- 状态栏账号在 `Reloading` 时切到新 `username@server`；注册失败时红灯旁显示的就是失败的身份。

### D8：CallGuard 释放日志

`CallGuard::clear()` 记录 `had_slot` / `had_route`；`Drop` 兜底路径记录 `call guard dropped without clear`。

用途：确认“UI 已收到 `Terminated` 回到 Idle，但 slot/routes 尚未清空”的窗口是否真的被触发。正常顺序是：

```text
finish_call()  → ui.post(Terminated)   // UI 可以进设置页
guard.clear()  → slot=None + routes.remove
```

### D9：与 CallConfig 解耦

身份 reload 只重建 `SipClient`，不改变：

```text
GuiSipOverrides / load_call_config
每通 CallConfig 快照
媒体/ICE 参数
```

通话中的媒体和 dialog 不会被迁移；reload 只发生在空闲时。

## Risks / Trade-offs

- **注册空窗漏来电**
  → UI 明确红灯；空窗通常为一个 REGISTER RTT；设备侧可接受时使用。不能接受则需要双 client，另立 change。

- **新配置注册失败后不回滚**
  → 设备保持未注册，直到用户修正；状态栏红灯提示。符合现场调试“看到红灯就知道配置有问题”的用法。

- **通话中/回收中请求 reload**
  → 拒绝 + toast + 日志；不迁移 dialog；不清空当前通话资源。

- **快速连续点击“应用并重连”**
  → worker 串行处理；不并发 `run_session`。若第二次请求在 reload 途中到达，新 session 会再处理一次；最终身份是最后一次成功应用的请求。

- **旧 client 停止时 Expires:0 与注册循环收尾**
  → `client.stop()` + 等待 `process_register` future；`run_session` 作用域确保 future 先于 client drop。Expires:0 是 best-effort，服务器未收到时旧绑定可能残留到自然过期；不同账号/服务器不受影响。

- **CLI 覆盖**
  → 保持 `CLI > kv`；被 CLI 覆盖的字段在 UI 修改后不会生效。本轮先保证后端覆盖语义，UI 提示可后续补。

- **同 AOR 快速重连**
  → 串行化 reload；不在同一时刻启动第二个注册。

## Migration Plan

1. 更新 change 文档到 v2（本文件）。
2. 重构 worker 为 `worker_main + build_session + run_session`，行为保持不变（只允许 Shutdown）。
3. 加入 `ReloadIdentity`、严格解析、空闲门控与日志。
4. 加入失败后 Idle 等待与再次应用。
5. 接入 UI“应用并重连”、`Reloading` 事件、账号同步。
6. 无数据库 schema 迁移；kv 键不变。
7. 回滚：保留启动时 `SipIdentity` 路径，关闭 UI 应用入口即可恢复“重启生效”。

## Open Questions

无。待实现验证：

- 挂断回收窗口是否真的会被触发（看 `slot_busy` / `route_count` 日志）。
- 同一 AOR 快速重连是否触发服务器限流。
