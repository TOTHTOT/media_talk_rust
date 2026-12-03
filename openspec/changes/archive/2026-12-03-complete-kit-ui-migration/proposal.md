## Why

`call-ui` 已经接入 Slint Kit 的主题和部分组件，但仍保留了一层自研控件与图标体系：裸 `TextInput` 的 `KbTextField`、`Rectangle + TouchArea` 的 `KbKey`、自己处理无障碍的 `AppIcon`、37 个手写 SVG，以及 `KeyboardCtx.commit-*` 逐字段上屏管线。输入框变宽、光标被裁、联系人行按钮点不到、头像不居中，都是这层自研代码与 Kit 行为重叠产生的症状。继续逐点打补丁只会扩大两套控件体系的分歧，因此本次直接完成迁移：控件行为交给 Kit，自研只保留屏幕键盘引擎、视频表面和业务组合。

## What Changes

- **文本输入改为 `KitTextField`**：删除 `KbTextField` 及适配层，所有调用点直接使用 `KitTextField`；`focus-changed` 改为 `changed has-focus`，`supporting-text` 改为 Kit 的 `description`；密码 reveal、光标滚动、选区、undo、IME、无障碍名称由 Kit 负责。
- **OSK 改为原生按键事件**：屏幕键盘不再写 `kb-commit-seq`/`kb-commit-text`/`kb-delete-field`，而是由 Rust 侧向窗口派发 `WindowEvent::KeyPressed { text }` 与 `Key::Backspace`，由当前聚焦的原生编辑器消费。**BREAKING（内部）**：删除 `KeyboardCtx.commit-*`、`trim-last` 和约 30 个字段的三行 `commit-*` 绑定。
- **键盘按键改为 `KitPressable`**：`KbKey` 继承 `KitPressable`，使用 `focus-on-pointer: false` 保持输入焦点，退格使用 `repeat-on-hold`，小标长按用 `pressed` + `Timer` + `activation-allowed` 抑制主键。
- **应用图标改为 Kit 组合**：`AppIcon` 不再自己实现 `TouchArea`/`accessible-role`，改为 `KitCard`/`KitSurface` + `KitPressable` + `KitIcon` + `KitBadge` 的组合。
- **图标统一为 Lucide**：全部 `@image-url` 图标改为 `LucideIcons` + `KitIcon`；删除 `crates/call-ui/ui/icons/`、`ui/icons.txt` 和 `build.rs` 的 `fetch_icons()`，移除构建期联网下载。
- **联系人行重排**：行背景只负责视觉；左侧 `KitPressable` 负责选号；电话/编辑/删除三个 `KitIconButton` 与左侧平级，不再嵌套在 `KitPressable` 内；行内容补 `cross-axis-alignment: center` 修正头像居中。
- **列表/表面收口**：联系人卡、监控侧栏、摄像头行、对话框 footer、toast 逐步改用 `KitCard`/`KitSurface`/`KitNavigationAction`/`KitDialogFooter`/`KitToastHost` 等 Kit 组合。
- **响应式清理**：拨号盘、键盘、状态栏、最近通话、监控侧栏等固定像素高度/宽度改为 `control-size`、`KitMetrics`、`LayoutSpace` 或内容 `preferred-height`，保证 1024×600 与文本放大不裁切。
- **验证方式**：用 windows-mcp `Snapshot`/UIAutomation 读取控件树验证，不靠截图猜坐标；每个阶段在 Windows 与 RK3566 上验证。

## Capabilities

### New Capabilities

无新增能力；本次是对现有 `call-ui-design-system` 的迁移收口。

### Modified Capabilities

- `call-ui-design-system`：把“文本字段必须走 `KbTextField`/`KeyboardCtx`”改为“文本字段走 `KitTextField`，OSK 通过原生按键事件上屏”；新增“原生控件优先”“Lucide 图标唯一来源”“文本缩放/响应式”要求；更新分阶段迁移与清理任务。

## Impact

- 主要代码：`crates/call-ui/ui/**`（`keyboard_ctx.slint`、`keyboard.slint`、`components.slint`、`dial/contacts_card.slint`、`monitor_page.slint`、`settings/**`、`main.slint`）。
- Rust：`crates/call-ui/src/lib.rs` 的键盘回调改为派发窗口按键事件；删除 `trim_last` 相关 wiring。`crates/media_talk_rust/build.rs` 为 Windows 设置 8MB 主线程栈，避免设置页字段多时布局递归溢出。
- 构建：删除 `crates/call-ui/build.rs` 的 `fetch_icons()`，删除 `ui/icons.txt` 与 `ui/icons/`；不再需要构建期访问 CDN。
- 规格：修改 `openspec/specs/call-ui-design-system/spec.md`；归档变更 `2026-11-26-adopt-slint-kit-ui` 的 D4（禁止 Kit 文本控件）由本变更取代。
- 后端行为不变：SIP 注册、ICE 通话、媒体收发、摄像头监控、联系人/通话记录持久化、天气、熄屏控制、键盘引擎算法均不改。
- 与进行中的 `reload-sip-identity`、`runtime-sip-call-config` 在 `settings/sip_card.slint` 有文件重叠，实施前需收尾或明确边界。
