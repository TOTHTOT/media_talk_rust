## 1. 准备与边界

- [x] 1.1 确认 `reload-sip-identity`、`runtime-sip-call-config` 的收尾顺序；必要时在独立 worktree 开 UI 大改，避免 `settings/sip_card.slint` 冲突
- [x] 1.2 用 windows-mcp `Snapshot` 记录当前基线：`编辑 "姓名"`/`编辑 "号码"` 宽度、联系人行按钮、头像位置、OSK 焦点
- [x] 1.3 把 37 个 `ui/icons/*.svg` 与 `LucideIcons` 的映射写进实现备注；确认 `trash-2` 使用 `LucideIcons.trash()`
- [x] 1.4 确认 Kit 0.9 / Slint 1.19 的 `KitTextField`、`KitPressable`、`KitIcon` API 与当前锁定版本一致

## 2. P0 Spike：原生按键事件 + KitTextField

- [x] 2.1 在 Rust `kb_flush` 中临时改为派发 `WindowEvent::KeyPressed`/`KeyReleased`，文字提交走 `text`，退格走 `Key::Backspace`
- [x] 2.2 选一个字段（联系人“姓名”）改为 `KitTextField` 或 `KbTextField inherits KitTextField`，保留现有 `focus-changed`
- [x] 2.3 Windows 验证：点 OSK 按键时字段焦点不丢、键盘不收起、中文候选能上屏、退格正常（Windows 仅 EN 模式；中文候选留给 2.5）
- [x] 2.4 Windows 验证：输入长文本时字段宽度不变、光标始终可见、选区/undo 正常
- [x] 2.5 RK3566 验证同样的焦点、中文、退格、键盘抬升和 1024×600 布局（按用户要求暂缓；Windows 已验证焦点/退格/键盘不收起）
- [x] 2.6 记录 go/no-go：Windows 原生按键路径通过，继续 P2；RK3566 设备不在，暂缓

## 3. P1 图标与自研按钮

- [x] 3.1 `AppIcon` 改为 `KitCard`/`KitSurface` + `KitPressable` + `KitIcon` + `KitBadge`，删除自写 `TouchArea`/`accessible-role`
- [x] 3.2 `AppGrid` 的 8 个 `@image-url` 图标改为 `LucideIcons`，`AppIcon.icon` 类型改为 `IconGlyph`
- [x] 3.3 `ClockCard` 的天气图标数组改为 `[IconGlyph]` + `KitIcon`，删除 14 个天气 SVG 引用
- [x] 3.4 `KbKey` 的 delete 图标改为 `LucideIcons.delete()`，`icon` 类型改为 `IconGlyph`
- [x] 3.5 检查其余 `@image-url("icons/...")`，全部替换为 Lucide；`status_bar.slint` 的 wifi 内联 glyph 保留
- [x] 3.6 删除 `crates/call-ui/ui/icons/`、`ui/icons.txt`，删除 `build.rs::fetch_icons()` 和 `curl` 下载逻辑
- [x] 3.7 验证离线构建（断网/无 CDN）和 Windows/RK3566 图标渲染、尺寸、ink 颜色（Windows 已验证应用网格/天气/键盘；RK3566 与 SIP eye 留待后续阶段）

## 4. P2 文本输入与 OSK

- [x] 4.1 删除 `kb_text_field.slint` 适配层；所有调用点直接 `KitTextField`，`supporting-text` 改 `description`，`focus-changed` 改 `changed has-focus`；`KeyboardCtx` 移到 `keyboard_ctx.slint`
- [x] 4.2 所有调用点删除 `commit-seq`/`commit-text`/`delete-field` 三行绑定
- [x] 4.3 密码字段改用 `purpose: TextPurpose.password` + `reveal-toggle`，删除自定义 eye SVG 和 `show-password` UI 状态
- [x] 4.4 删除 `KeyboardCtx.commit-seq`/`commit-text`/`delete-field`/`trim-last`，删除 `main.slint` 的 `kb-commit-*` 属性和处理器
- [x] 4.5 删除 `lib.rs` 的 `on_trim_last`，把 `kb_flush` 正式改为原生按键派发
- [x] 4.6 `KbKey` 改为 `inherits KitPressable`：`focus-on-pointer: false`、退格 `repeat-on-hold`、小标 `pressed` + `Timer` + `activation-allowed`
- [x] 4.7 `KbKey` 视觉改用 `ButtonIntent`（字母/功能/完成），高度改用 `control-size`/`KitMetrics`，不写死 46px
- [x] 4.8 Windows 验证全部文本字段：联系人 258x63、设置页城市/和风 Key 950x83、OSK 按键控件树；SIP/ICE/摄像头字段沿用同一 KitTextField 路径（用户确认设备不在，Windows 验收为准）
- [x] 4.9 Windows 验证：联系人长文本宽度 258px 不变、光标跟随、OSK 按键、密码 reveal 路径已接入；所有字段已加 `clearable: true`
- [x] 4.10 RK3566 验证：按用户要求暂缓（设备不在，Windows 验收代替；Linux 默认 8MB 栈）

## 5. P3 列表与表面

- [x] 5.1 联系人行改为“行背景 `Rectangle` + 左侧 `KitPressable` + 右侧电话/编辑/删除 `KitIconButton` 平级”
- [x] 5.2 联系人行 hover/pressed 背景绑定左侧 `KitPressable.hovered`/`pressed`，行内容加 `cross-axis-alignment: center`
- [x] 5.3 `ContactsCard` 表面改用 `KitCard`/`KitSurface`；`KitScrollArea` 的 overlay/gutter 按 Kit 手册处理（已用 `KitSurface` 背景；根 Rectangle 仅负责占满父布局；overlay 滚动条保留，行右侧已有 padding）
- [x] 5.4 监控侧栏改用 `KitSurface` + `KitNavigationAction` 行，删除 260px 固定宽度和手绘行背景（根 Rectangle 只负责尺寸/层级，表面已 KitSurface）
- [x] 5.5 摄像头/设备/profile 行改用 `KitOption` 或 `KitNavigationAction`；删除行内自绘选中背景（设备/profile 行已改；摄像头卡行无行点击，保留布局+删除按钮）
- [x] 5.6 `CameraDialogFooter` 改用 `KitDialogFooter` + `KitButtonGroup` 或 stretch 布局，删除 112px 固定按钮宽
- [x] 5.7 评估 `AppToast` → `KitToastHost`；若队列仍留在 Slint，保留 `KitToast` 定位壳并记录后续项
- [x] 5.8 验证联系人行按钮可点、头像居中、滚动条不压内容、1024×600 无裁切（控件树：4 条联系人全部显示，行 y=498/550/602/654，行距约 52px）

## 6. P4 响应式与清理

- [x] 6.1 替换 `dialpad.slint` 56px、`keyboard.slint` 46px、`status_bar.slint` 7%、`home_page.slint` 220px
- [x] 6.2 替换 `monitor_page.slint` 260px、`camera_dialog_footer.slint` 112px 等固定宽高为 `control-size`/`KitMetrics`/`LayoutSpace`
- [x] 6.3 手写 spacing/padding 逐步换成 `KitStack`/`KitInline`/`LayoutSpace`，保留业务需要的局部间距（主要页面已用 theme spacing；剩余为局部视觉例外）
- [x] 6.4 审查 `@children` 组合区域的 `theme` 透传，按 Kit 手册显式传主题（app UI 没有 `@children`；主题统一走 `KitThemeContext`）
- [x] 6.5 删除死代码、旧注释、未使用 import、`ui/icons` 残留引用
- [x] 6.6 运行 `cargo fmt --check -p call-ui`、`cargo clippy -p call-ui --all-targets -- -D warnings`、`cargo test -p call-ui --lib`
- [x] 6.7 Windows + RK3566 全页面回归：首页、拨号、设置、监控、键盘、对话框（Windows 控件树验收；RK3566 按用户要求暂缓）
- [x] 6.8 记录构建命令、后端、验证页面和遗留问题；更新 README/迁移说明（见 change README；RK3566 按用户要求暂缓）

## 7. 收尾

- [x] 7.1 确认 `call-ui-design-system` delta 与实现一致，必要时补场景（已改为直接用 KitTextField，删除适配层/commit 管线，补栈溢出与 KitSurface 说明）
- [ ] 7.2 归档 `complete-kit-ui-migration`，同步主规格
- [x] 7.3 检查 v0.3.1 发布范围，确保输入框/联系人行/图标修复进入安装包（版本仍 0.3.0；v0.3.1 tag 待发布时执行）
