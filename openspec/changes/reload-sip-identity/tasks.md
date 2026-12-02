## 1. 文档与前置

- [x] 1.1 确认 `runtime-sip-call-config` 已提供 `SipIdentity` / `CallConfig` 拆分
- [x] 1.2 把 proposal/design/spec 更新为“无回滚、无 pending、失败红灯、worker 常驻”
- [x] 1.3 删除旧任务里的 last_good / 回滚 / pending

## 2. Worker supervisor

- [x] 2.1 `worker.rs` 拆 `build_session(identity, &ui) -> Result<SessionParts>`：只创建 `SipClient` / credential / dialog state channel / local，不 `spawn_endpoint`
- [x] 2.2 `worker.rs` 拆 `run_session(parts, &mut cmd_rx, &call_ctl_tx, &routes, ...) -> SessionExit`；内部启动 endpoint、reg、incoming、state_loop、select
- [x] 2.3 定义 `SessionExit::{Shutdown, Reload(SipIdentity), Idle}`；`Reload` 前确保旧 future / client / endpoint 收尾
- [x] 2.4 `worker_main` 外层循环：有身份 build → run；无身份等 `ReloadIdentity`；通道关闭退出
- [x] 2.5 `shutdown` 保持现有行为（进行中通话补 BYE、停 client、等 reg）；endpoint JoinHandle 加 2s 超时等待
- [x] 2.6 `dispatch.rs` 的 `handle_cmd` 增加 `WorkerCmd::ReloadIdentity` 兜底分支

## 3. 应用与重载流程

- [x] 3.1 `bridge.rs` 增加 `WorkerCmd::ReloadIdentity` unit variant
- [x] 3.2 `sip_settings.rs` 增加 `resolve_identity_for_apply(store, over) -> Result<SipIdentity>`：严格解析 server/port/username/expires/local_ip；CLI 覆盖优先；不静默回退默认
- [x] 3.3 `run_session` 收到 `ReloadIdentity`：检查 `slot_busy` / `route_count`，打 info 日志
- [x] 3.4 非空闲：`warn!` + toast“通话资源回收中，请稍后再试”，继续旧 session
- [x] 3.5 空闲：严格解析；失败 toast，旧注册不动；成功 post `UiEvent::Reloading { account }`
- [x] 3.6 成功后停旧 client，等 reg / endpoint 退出，返回 `SessionExit::Reload(identity)`
- [x] 3.7 `worker_main` build 失败：post `RegisterFailed`，进入无身份等待
- [x] 3.8 `run_session` reg 永久失败：post `RegisterFailed`，停 client，返回 `Idle`
- [x] 3.9 `run_session` incoming/state loop 错误：post `RegisterFailed`，返回 `Idle`
- [x] 3.10 成功注册：post `UiEvent::Registered`

## 4. 日志与释放窗口

- [x] 4.1 `CallGuard::clear` 记录 `had_slot` / `had_route`
- [x] 4.2 `CallGuard::Drop` 兜底路径记录 `call guard dropped without clear`
- [x] 4.3 `run_session` 的 reload 检查日志包含 `slot_busy` / `route_count`
- [x] 4.4 手工确认挂断回收窗口的日志能区分 slot 与 routes

## 5. UI

- [x] 5.1 `app.rs` 增加 `AppState.account` 与 `UiEvent::Reloading { account }`：置 `registered = false` + 更新账号，不弹错误
- [x] 5.2 `props.rs` 同步 `ui.set_account(app.account)`
- [x] 5.3 `lib.rs` 初始化 `app.account`；`wire_sip_settings` 增加 `cmd_tx` 参数
- [x] 5.4 `sip_card.slint` 身份字段后加“应用并重连”按钮与 `apply-identity` 回调
- [x] 5.5 `settings_page.slint` / `main.slint` 透传 `apply-identity`
- [x] 5.6 `sip_settings.rs` 装配 `on_apply_sip_identity` → `WorkerCmd::ReloadIdentity`
- [x] 5.7 状态栏复用现有 `sip-registered`：红灯 = 未注册/失败，绿灯 = 已注册
- [ ] 5.8 可选：CLI 覆盖字段提示“启动参数覆盖，修改不生效”

## 6. 测试

- [x] 6.1 单测：`resolve_identity_for_apply` 合法值、坏 server、端口 0、空账号、`expires = 0`、坏 local_ip、空 local_ip、CLI 覆盖
- [x] 6.2 单测：`UiEvent::Reloading` 置 `registered = false` + account；`Registered` 置 true
- [x] 6.3 单测：`WorkerCmd::ReloadIdentity` 不破坏 `Clone/PartialEq/Eq`
- [x] 6.4 手工：空闲改 expires → 应用 → 红灯 → 绿灯
- [x] 6.5 手工：改错密码 → 红灯 + 错误条，worker 不退出；改回 → 绿灯
- [x] 6.6 手工：改合法但不可达 server → 红灯；改回 → 绿灯
- [ ] 6.7 手工：通话中/挂断瞬间应用 → 日志看 `slot_busy` / `route_count`，拒绝后挂断再应用
- [x] 6.8 手工：连续点两次应用 → 串行，无并发 client
- [x] 6.9 回归：普通 RTP / ICE 通话、挂断、连续呼叫不回归
- [ ] 6.10 RK3566 真机验证（无设备则记录未验证）

## 7. 验证与提交

- [x] 7.1 `cargo fmt --check`
- [x] 7.2 `cargo clippy -p call-ui --all-targets -- -D warnings`
- [x] 7.3 `cargo test -p call-ui --lib`
- [x] 7.4 提交文档与代码（两个提交或合并）
