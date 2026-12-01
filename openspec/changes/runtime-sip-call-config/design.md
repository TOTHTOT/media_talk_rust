## Context

当前 `call-ui` 启动时调用 `sip_settings::resolve()` 生成一个 `GuiSipConfig`，随后：

```text
lib.rs
  → session::spawn(cfg, ...)
    → worker::run(cfg, ...)
      → Arc<GuiSipConfig>
        → CallBase.cfg
          → 媒体 / ICE / RTP 端口 / 限宽
```

这带来两个问题：

1. **非注册参数也要重启**
   ICE 开关、STUN、媒体源、限宽、RTP 端口都在 `GuiSipConfig` 里，启动后被 `Arc` 固化。设置页保存只写 kv，下一通仍然用旧值。

2. **每通资源收尾依赖多个手动点**
   `finish_call` 清占线槽位，主叫有路由 guard，被叫手动 `routes.remove`；媒体 stop、ICE close、`video-frame` 清理分散在多个路径。正常路径可用，但异常路径和后续热加载缺少统一边界。

`SipClient` / REGISTER 必须常驻，否则来电会中断。因此本设计只拆分“通话配置”和“注册身份”，不重建 SIP 客户端。

## Goals / Non-Goals

**Goals:**

- 非核心 SIP 通话参数在**下一通电话**生效，不重启、不重新注册。
- 当前通话使用启动时快照，设置修改不影响正在进行的一通。
- 每通通话结束时，媒体、ICE、路由、占线槽位、视频帧都有确定回收路径。
- 异常/panic 路径不留下永久占线槽位或死路由。
- 设置页文案准确区分“下一通生效”和“重启后生效”。

**Non-Goals:**

- 不实现 `server` / `username` / `password` / `expires` / `local_ip` 热重载。
- 不重建 `SipClient`、不重新 REGISTER、不做双 client / 零停机。
- 不改 `ipcam-sip` 的注册状态机。
- 不重构 GStreamer 内部线程模型；`RtpReceiver` 的 bus/stats 线程 join 与 EOS 等待优化只记录为后续性能项。
- 不改变通话 UI 的页面结构。

## Decisions

### D1：每次通话从 kv 现读 `CallConfig`

在拨号/来电开始时调用 `load_call_config(&overrides)`：

```text
Store::open()
  → sip_settings::resolve_call(store, overrides)
  → CallConfig
  → Arc<CallConfig> 快照
```

不额外包一个 `CallConfigReader` 类型：它只需要 `overrides` 和一次 Store 读取，普通函数即可。也不使用：

- 全局 `CallConfigStore` + UI 推送
- worker 内缓存 + 重载命令
- 文件监听

理由：

- 设置页已经写 kv，SQLite 是唯一事实来源。
- 每通一次 SQLite 读取，相对 SIP/媒体建立成本可忽略。
- 不需要处理 UI ↔ worker 的配置状态同步。
- 与现有 `ice/ctl.rs::read_settings()` 的“每次呼叫现读”模式一致。

代价：

- CLI 覆盖仍然需要传入 `GuiSipOverrides`，保持 `CLI > kv` 语义。
- 解析失败没有旧配置可退回，调用方必须明确拒绝/中止并通知 UI。

### D2：非法配置不沿用旧值，直接让本次通话失败

`load_call_config` 在 kv 缺失时使用既有默认值；在媒体源无法解析、端口非法等错误时返回 `Err`。入口分两路处理：

- 来电：向 UI 投递错误通知，并以 `480 Temporarily Unavailable` 拒绝。
- 拨号：在占槽前读取配置，失败时通知 UI 并直接返回，不占线、不发起 INVITE。

不保留 last-good 快照：静默沿用旧配置会让设置页显示“已保存”但实际仍用旧值，坏配置还会一直潜伏。设置页在保存媒体源前做校验，减少进入坏状态的机会；已经写入的坏配置则由下一次通话的显式错误暴露出来。

### D3：拆 `SipIdentity` 和 `CallConfig`

```text
SipIdentity
  server / username / password / expires / local_ip
  → 只在 worker 启动时使用

CallConfig
  ice / stun / audio_src / video_src / max_width / rtp_ports
  → 每通电话快照
```

`CallBase.cfg: Arc<GuiSipConfig>` 改为：

```text
CallBase.call: Arc<CallConfig>
```

`media::start_incoming` / `start_outgoing` / `IceCallMedia::start` / `ice::prepare` / `ice::activate` 都改为接收 `&CallConfig` 或所需字段。

理由：

- 编译器强制所有通话代码不再误用注册字段。
- 媒体/ICE 的快照语义清晰：re-INVITE 也用本通快照，不会被设置页中途改掉。

### D4：注册身份保持启动快照

`server` / 账号 / 密码 / `expires` / `local_ip` 仍是 `SipClient` 创建参数。设置页保存时：

- 写 kv
- 提示“重启后生效”
- 不向 worker 发 reload 命令

这是本 change 的明确边界。身份热重载需要重建 `SipClient` 和 `reg/incoming/state_loop`，另立 change。

### D5：通话资源用 guard + 显式收尾

增加一个每通电话的同步 guard：

```text
CallGuard
  ├─ clear() → *call_ctl_tx = None + routes.remove(dialog_id) + disarm
  └─ Drop（未被 clear）→ 同样的清理
```

主叫在 INVITE 200 OK 后 `register_route`；被叫在 dispatch 登记路由后 `watch_route`。占线槽位和 re-INVITE 路由统一由一个 guard 管理，避免多个 guard 的清理顺序和维护成本。

异步部分保持显式：

```text
call_loop 退出
  → media.take().stop()
  → 返回
handle_* 收尾
  → guard.clear()
  → finish_call()
  → UI Terminated/Failed
  → bridge 清 video-frame
```

理由：

- Rust 没有 async Drop；媒体 stop / BYE 必须在 async 路径显式执行。
- slot/routes 是同步状态，适合统一的 Drop guard 兜底 panic/任务 abort。
- 不改变现有“先 sender、再 receiver、再 ICE agent”的媒体顺序。

### D6：当前通话快照不可变

主叫/被叫在通话开始时 clone `Arc<CallConfig>`；之后设置页写 kv 不影响该 Arc。

```text
Call A 开始 → snapshot A
设置页修改 ICE
Call A 继续用 snapshot A
Call A 结束
Call B 开始 → snapshot B（新配置）
```

这避免“通话中改 RTP 端口/ICE 导致 re-INVITE 行为不一致”。

### D7：UI 文案按生效方式区分

- 非核心通话配置：`已保存, 下一通生效`
- 注册身份配置：`已保存, 重启后生效`

当前统一的“已保存, 下次呼叫生效”必须拆开，否则 ICE 开关仍然会误导。

### D8：不把 GStreamer 线程回收塞进本 change

当前 `RtpReceiver`：

- `stop()` 会 `timed_pop_filtered(5s)` 等 EOS
- bus/stats 线程是 detached
- stats 线程最多晚 2 秒退出

这些是独立的媒体生命周期优化，涉及 `ipcam-gst` 和挂断延迟。本 change 只保证业务层释放每通资源，不承诺线程立即 join。后续可单独做“RTP receiver 确定性收尾” change。

## Risks / Trade-offs

- **每通 SQLite 读取增加延迟**  
  → `Store::open` 使用 WAL + 2s busy timeout；相对 SIP INVITE/媒体建立可忽略。若实测明显，再改成 worker 内缓存 + kv revision。

- **非法配置导致本次通话失败**  
  → 这是有意行为：错误条带具体解析错误，来电回 480、拨号不占线；设置页保存媒体源前先校验。

- **CLI 覆盖导致 UI 修改无效**  
  → 保持现有 `CLI > kv` 语义，UI 对覆盖字段应在文案/回显上明确；至少不能假装已生效。

- **通话中修改设置被误认为立即生效**  
  → 明确“下一通生效”；UI 全屏通话页不提供设置入口，worker 仍按快照运行。

- **Guard Drop 与媒体 stop 重复清理**  
  → slot/routes guard 只做同步状态；媒体 stop 保持显式、幂等（`CallMedia::stop` / `RtpReceiver::stop` 已可重复调用）。

- **panic 时媒体可能未完全 stop**  
  → `CallMedia`/`RtpReceiver` 的 Drop 会兜底停管线；slot/routes guard 保证不会永久占线。完全异步 BYE 无法在 Drop 中保证，记录为已知限制。

- **注册身份仍需重启**  
  → 本 change 明确非目标；下一阶段单独做空闲时 `SipClient` 重建与重新注册。

## Migration Plan

1. 先拆类型和调用点，保持启动配置不变；此阶段行为等价。
2. 加入 `load_call_config`，主叫/被叫改为每通快照；解析失败通知 UI 并拒绝/中止。
3. 加入 slot/route guard，跑连续呼叫测试。
4. 最后改设置页文案和保存校验。
5. 无数据库 schema 迁移；kv 键不变。
6. 回滚：删除 `load_call_config`，恢复 `Arc<GuiSipConfig>` 快照；不影响已有 kv 数据。

## Open Questions

- 设置页文本输入当前是“每次编辑即写 kv”，是否需要在写入前做 `resolve_call` 校验并拒绝非法媒体源？
- 每通 `Store::open()`，还是 worker 内持有一个 `Mutex<Store>`？前者更简单，后者少一次打开；以实测延迟决定。
- 身份热重载是否作为下一个 change？如果是，需要先完成本 change 的 `SipIdentity` 拆分和空闲门控。
- `RtpReceiver` 的 5 秒 EOS 等待是否已经在实际挂断中造成可感知延迟？需要设备侧测量后再决定是否纳入后续媒体收尾 change。
