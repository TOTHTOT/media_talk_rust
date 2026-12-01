## Why

当前 SIP 设置页保存后只写 kv，但 `GuiSipConfig` 在程序启动时被整体解析并移入 SIP worker。结果是 ICE 开关、STUN、媒体源、限宽、RTP 端口这些**非注册参数**也要重启程序才生效，设置页却提示“下次呼叫生效”。

同时，每通通话的资源回收依赖多个手动收尾点：媒体停止、路由摘除、占线槽位清空、视频帧清理。正常路径可用，但异常/panic 路径缺少统一兜底，热加载和连续呼叫时容易出现状态残留。

本 change 让非核心 SIP 通话设置每通现读、下一通生效，并把通话资源回收收敛到明确的 `CallSession` 生命周期；不重建 `SipClient`，不改变注册。

## What Changes

- 拆分 SIP 配置为：
  - `SipIdentity`：`server` / `username` / `password` / `expires` / `local_ip`，只在启动时使用。
  - `CallConfig`：ICE 开关、STUN、音频源、视频源、最大宽度、RTP 端口。
- 新增 `load_call_config`：每次拨号/来电时打开 kv、解析 `CallConfig` 并生成快照；解析失败直接返回错误，不沿用旧配置。
- 配置非法时通知 UI（错误条）并拒绝来电 / 中止拨号，避免带着坏配置起媒体。
- 设置页保存继续只写 kv；不再需要通知 worker、重载命令或共享配置状态。
- 主叫和被叫在通话开始时取 `Arc<CallConfig>` 快照；当前通话使用快照，后续设置修改只影响下一通。
- `CallBase` / 媒体 / ICE 调用点从 `GuiSipConfig` 改为 `CallConfig`。
- 通话收尾统一为 `CallSession`：
  - 占线槽位与 re-INVITE 路由用统一的 `CallGuard`，任意退出路径（含 panic）都会清空。
  - 被叫路由与主叫一样使用 RAII guard。
  - 保持“先停 sender，再停 receiver，再关 ICE agent”的顺序。
  - `Terminated` / `Failed` 时清空 `video-frame`。
- 设置页文案区分：
  - 通话配置：`已保存, 下一通生效`
  - 注册身份配置：`已保存, 重启后生效`
- **非目标**：
  - 不实现 `server` / 账号 / 密码 / `expires` / `local_ip` 的热重载；这些字段需要重建 `SipClient` 并重新注册，另立 change。
  - 不做双 client、零停机切换。
  - 不改变 GStreamer 内部线程模型；`RtpReceiver` 的 bus/stats 线程回收优化只做验证，不在本 change 扩大范围。
  - 不改变 SIP 注册状态机和 `ipcam-sip` 的公开 API。

## Capabilities

### New Capabilities

- `sip-call-config`: 非核心 SIP 通话配置的运行时读取、每通快照、下一通生效语义，以及注册身份配置的边界说明。
- `sip-call-lifecycle`: 每通通话的资源所有权、统一收尾顺序、占线/路由的异常安全，以及配置快照不被后续修改影响。

### Modified Capabilities

_无。`sip-registration` 的注册行为不变；本 change 明确不触碰注册状态机。_

## Impact

- 受影响代码：
  - `crates/call-ui/src/session/types.rs`：新增 `SipIdentity` / `CallConfig` / `load_call_config`，调整 `CallBase`。
  - `crates/call-ui/src/session/worker.rs`：启动只解析 identity；通话入口读取 `CallConfig` 快照。
  - `crates/call-ui/src/session/dispatch.rs`、`incoming.rs`、`outgoing.rs`：`cfg` 改为 `CallConfig`；配置错误时通知 UI 并拒绝/中止通话。
  - `crates/call-ui/src/session/ice.rs`、`media/mod.rs`、`media/ice.rs`：ICE/媒体参数改取 `CallConfig`。
  - `crates/call-ui/src/sip_settings.rs`：拆分解析；保存后不再需要 worker 通知。
  - `crates/call-ui/src/lib.rs`：把 `GuiSipOverrides` 传给 worker，不再持有配置读取器。
  - `crates/call-ui/ui/settings/sip_card.slint` 及通知文案：区分“下一通”和“重启”。
- 不修改 `ipcam-sip`、`ipcam-gst` 的公开接口。
- 数据：仍使用 `kv` 表；每通呼叫增加一次 SQLite 读取，量级可忽略。
- 风险：
  1. CLI 覆盖与 kv 的优先级需要保持“CLI > kv”；被 CLI 覆盖的字段在 UI 修改后仍不会生效。
  2. 非法媒体源/端口会让该通电话失败；必须把解析错误明确通知 UI，避免用户以为只是“没接通”。
  3. 通话中修改设置只能影响下一通；当前通话必须使用本通开始时的快照。
  4. `CallGuard` 的 Drop 顺序要避免与媒体 stop 交叉导致重复清理。
- 验证：
  - `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test -p call-ui`。
  - 连续“拨号-挂断”循环后无占线残留、端口可复用、无视频残帧。
  - 修改 ICE/媒体源/RTP 端口后下一通生效，当前通话不受影响。
