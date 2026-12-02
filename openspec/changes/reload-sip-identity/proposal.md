## Why

`server`、账号、密码、`expires`、`local_ip` 是 `SipClient` 的注册身份。当前这些值在程序启动时固化，设置页保存后必须重启程序才能重新注册；对现场调试、换服务器、换账号非常不友好。

`runtime-sip-call-config` 已经把非核心通话配置拆出来按通话读取，但注册身份仍是启动快照。本 change 补齐第二阶段：在用户明确执行“应用并重连”时重建 `SipClient` 并重新注册，不要求重启整个程序。

失败策略是“红灯即失败”：不维护 last_good，不回滚旧身份；注册失败只把状态栏 SIP 图标置红，worker 保持存活，用户修正配置后可再次应用。

## What Changes

- 新增 `SipIdentity` 的“应用并重连”操作；覆盖：
  - `server`
  - `username`
  - `password`
  - `expires`
  - `local_ip`
- SIP worker 增加 session supervisor：
  - 外层持有稳定的 worker 线程、命令通道和 `call_ctl_tx` / `routes`。
  - 内层 `run_session` 持有一个 `SipClient` 和它的 `process_register` / `run_incoming_loop` / `state_loop`。
  - reload 时先结束旧 session，再由外层按新身份创建新 session。
- 重载只在空闲时执行：
  - `call_ctl_tx == None` 且 `routes` 为空才允许。
  - 不排队、不 pending；不满足时拒绝并提示“通话资源回收中，请稍后再试”。
  - 后端必须再次校验，不能只依赖“通话页遮住设置页”。
  - 每次检查记录 `slot_busy` / `route_count` 日志。
- 重载流程：
  1. 严格解析 kv + CLI 覆盖，构造新 `SipIdentity`。
  2. 解析失败：toast 报错，旧注册不动。
  3. 解析成功：状态栏 SIP 图标置红，账号切到新值。
  4. 停止旧 client，等注册循环 / endpoint 收尾。
  5. 外层用新身份创建 client 并注册。
  6. 注册成功：状态栏转绿；失败：保持红色，worker 继续等待下一次应用。
- 失败处理：
  - 新配置语法错误：旧 client 继续运行。
  - 新 client 创建失败或注册失败：状态栏红灯，worker 不退出；用户修正后可再次应用。
  - 不做 last_good 回滚。
- UI：
  - 注册身份字段与通话配置字段分开提示。
  - “应用并重连”按钮/确认动作；不能每输入一个字符就重建 client。
  - 状态栏 SIP 图标复用现有 `sip-registered`：绿 = 已注册，红 = 未注册/重连失败。
  - 应用时账号显示切到 `username@server`，避免红灯旁边仍显示旧账号。
- 身份字段保持“编辑即写 kv”；应用时由 worker 现读 kv 并叠加 CLI 覆盖。
- **BREAKING**：无公开 API 破坏；`SipClient` 公开接口保持不变。
- **非目标**：
  - 不做双 client、零停机切换。
  - 不做注册失败回滚 / last_good。
  - 不做通话中 pending；通话中/回收中直接拒绝。
  - 不做同一 AOR 双注册或来电双路由。
  - 不改变注册状态机的公开语义。
  - 不改变 `runtime-sip-call-config` 的每通 `CallConfig` 快照语义。
  - 不处理 GStreamer 线程 join / EOS 等待优化。

## Capabilities

### New Capabilities

- `sip-identity-reload`: 注册身份（server/账号/密码/expires/local_ip）的显式重载、空闲门控、client 重建、重新注册、失败红灯和 UI 状态。

### Modified Capabilities

_无。`sip-registration` 的注册状态语义不变；本 change 只改变 `SipClient` 的创建/替换时机。_

## Impact

- 受影响代码：
  - `crates/call-ui/src/session/worker.rs`：拆 `worker_main` + `build_session` + `run_session`；处理 reload 命令、空闲门控、失败后常驻。
  - `crates/call-ui/src/session/dispatch.rs`：`WorkerCmd::ReloadIdentity` 的兜底分支。
  - `crates/call-ui/src/session/types.rs`：`CallGuard::clear` / `Drop` 释放日志。
  - `crates/call-ui/src/bridge.rs`：`WorkerCmd::ReloadIdentity`。
  - `crates/call-ui/src/app.rs`：`AppState.account`、`UiEvent::Reloading { account }`。
  - `crates/call-ui/src/props.rs`：状态栏账号同步。
  - `crates/call-ui/src/sip_settings.rs`：`resolve_identity_for_apply` 严格解析；应用按钮回调。
  - `crates/call-ui/src/lib.rs`：初始化账号、传 `cmd_tx` 给设置页。
  - `crates/call-ui/ui/settings/sip_card.slint`、`settings_page.slint`、`main.slint`：应用按钮与回调透传。
- 不修改 `ipcam-sip` 的 `SipClient` API；使用 `SipClient::new` / `stop` / `process_register` 重组 session。
- 依赖关系：
  - 依赖 `runtime-sip-call-config` 的 `SipIdentity` 拆分（已完成）。
- 风险：
  1. 旧 client 停止到新 client 注册成功之间存在注册空窗，可能漏一个来电。
  2. 通话中不能迁移 dialog；必须拒绝。
  3. 新配置注册失败后不回滚，设备会保持未注册，直到用户修正；状态栏红灯提示。
  4. 同一 AOR 的快速连续重连可能触发服务器限流/旧 contact 残留。
  5. CLI 覆盖仍优先于 kv；被 CLI 覆盖的字段在 UI 修改后不会生效。
- 验证：
  - `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test -p call-ui`。
  - 空闲时改服务器/账号并应用，确认重新注册成功、来电可用。
  - 改错密码/不可达服务器，确认红灯、worker 不退出，修正后可再次应用。
  - 通话中/挂断回收窗口发起 reload，确认被拒绝、有日志、旧注册不动。
  - 连续多次应用，确认没有双 client、没有残留 session/线程。
