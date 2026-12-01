## 1. 配置类型拆分

- [x] 1.1 在 `session/types.rs` 新增 `SipIdentity`（server/username/password/expires/local_ip）与 `CallConfig`（ice/stun/audio_src/video_src/max_width/rtp_ports），保留必要的 `Debug`/`Clone`
- [x] 1.2 把 `sip_settings::resolve` 拆成 `resolve_identity` 与 `resolve_call`，共用现有 kv 默认值；`resolve` 可继续作为启动聚合入口
- [x] 1.3 在 `lib.rs` 用 `resolve` 结果初始化 identity 与 `setup_ice` 的媒体源，`GuiSipOverrides` 直接传给 worker
- [x] 1.4 确认 `SipUiStrings` 与设置页回显字段不因类型拆分改变

## 2. 运行时读取 CallConfig

- [x] 2.1 实现 `load_call_config(overrides)`：打开 Store、调用 `resolve_call`，返回 `Arc<CallConfig>` 快照
- [x] 2.2 读取/解析失败时记录 warning 并返回错误；通话入口通知 UI 后拒绝来电/中止拨号，不沿用旧配置
- [x] 2.3 将 `GuiSipOverrides` 传入读取函数，保持 `CLI > kv > 默认` 优先级
- [x] 2.4 媒体源保存前校验；非法媒体源/端口不写 kv（数字输入避免逐字符 toast）
- [x] 2.5 拆分设置页成功文案：非核心配置提示“下一通生效”，注册身份提示“重启后生效”

## 3. 通话入口使用快照

- [x] 3.1 `CallBase.cfg` 改为 `call: Arc<CallConfig>`，更新所有调用点
- [x] 3.2 `worker::spawn` / `run` 改为接收 `SipIdentity` 与 `GuiSipOverrides`；`SipClient` 仍只创建一次
- [x] 3.3 `handle_cmd(WorkerCmd::Dial)` 在占槽前调用 `load_call_config`，把快照放进 `OutgoingCtx`
- [x] 3.4 `make_incoming_handler` 捕获 overrides，每通来电开始时读取配置并构造 `CallBase`
- [x] 3.5 `incoming.rs` / `outgoing.rs` / `call_loop.rs` 中 `cfg.*` 改为 `call.*`
- [x] 3.6 确认 re-INVITE 使用本通 `CallBase.call` 快照，不回读 kv
- [x] 3.7 确认 `server/username/password/expires/local_ip` 不再出现在通话路径；注册身份仍由启动配置决定

## 4. 媒体与 ICE 签名调整

- [x] 4.1 `media::start_incoming` / `start_outgoing` / `MediaHandles` 改为接收 `&CallConfig`
- [x] 4.2 `media::ice::IceCallMedia::start` 与 `session::ice::prepare/activate` 改为接收 `&CallConfig` 或所需字段
- [x] 4.3 检查 `max_width`、音频/视频源、RTP 端口、ICE 开关/STUN 在启动与 re-INVITE 路径中的快照一致性
- [x] 4.4 更新现有测试 fixture/构造器，使测试显式提供 `CallConfig`

## 5. 通话资源生命周期

- [x] 5.1 新增 `CallGuard`，统一管理占线槽位与 re-INVITE 路由；`clear()` 正常清理并解除 Drop 兜底
- [x] 5.2 被叫 `routes.remove` 改为 `CallGuard` 接管；主叫路由登记也走 `register_route`
- [x] 5.3 检查 `call_loop` 本地挂断路径：先 `media.take().stop()` 再 BYE；对端 BYE/路由关闭路径也先停媒体
- [x] 5.4 确认 `MediaHandles::stop` 顺序仍是 sender → receiver，`IceCallMedia::Drop` 仍是 pipeline stop → agent close
- [x] 5.5 确认 `Terminated`/`Failed` 事件清空 `video-frame`，并补充连续通话残帧测试
- [x] 5.6 记录 GStreamer bus/stats 线程 join 与 5 秒 EOS 等待为后续独立 change，不在本次修改

## 6. 验证

- [x] 6.1 单元测试：`resolve_call` 默认值、CLI 覆盖、非法媒体源/数值返回错误
- [x] 6.2 单元测试：连续解析返回不同快照，已持有 `Arc<CallConfig>` 不被后续修改影响
- [x] 6.3 单元测试：`CallGuard` 正常清理不覆盖新槽位，Drop 清槽位与路由
- [x] 6.4 回归测试：普通 RTP 与 SIP+ICE 通话建立、挂断、re-INVITE
- [x] 6.5 连续拨号-挂断测试：相同 RTP 端口可复用，无占线残留、无死路由
- [x] 6.6 手动验证：修改 ICE/媒体源/RTP 端口后下一通生效；修改 server/账号后提示重启
- [x] 6.7 运行 `cargo fmt --check`、`cargo clippy -p call-ui --all-targets -- -D warnings`、`cargo test -p call-ui`
- [ ] 6.8 有 RK3566 设备时补一次真实通话/挂断/连续呼叫验证；无设备则记录未验证项
