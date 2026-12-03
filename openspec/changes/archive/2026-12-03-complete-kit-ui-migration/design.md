## Context

`call-ui` 已完成 Slint 1.19 + Slint Kit 0.9 的接入，但迁移只完成了一半：页面视觉用了 Kit 主题和部分 Kit 组件，交互层仍保留一套自研控件。

当前自研层包括：

- `kb_text_field.slint`：裸 `TextInput` + 自绘字段壳 + 手写光标平移 + `commit-seq` 上屏。
- `keyboard.slint` 的 `KbKey`：`Rectangle + TouchArea`，自己实现按下、连发、焦点和小标长按。
- `components.slint` 的 `AppIcon`：自己实现 `TouchArea`、`accessible-role`、hover/pressed。
- `components/icon_text_button.slint`：为绕开 `KitButton` 两侧对称图标预留而做的紧凑按钮。
- `ui/icons/*.svg` 37 个图标 + `build.rs::fetch_icons()` 构建期下载。
- `KeyboardCtx.commit-seq/commit-text/delete-field` 逐字段上屏管线。

这些代码与 Kit 的 `KitTextField`、`KitPressable`、`KitIcon` 行为重叠，导致输入框宽度、光标滚动、行按钮点击、头像居中等问题反复出现。继续逐点修补会持续扩大两套控件体系的差异。

约束：

- 目标设备是 1024×600 触摸屏（RK3566，linuxkms-software），没有系统级屏幕键盘。
- 中文输入依赖现有 Rime 引擎和自绘 OSK；本次不替换引擎。
- Slint 1.19 / Kit 0.9；Kit 的 GPL-3.0-or-later 已在原迁移中接受。
- 当前有 `reload-sip-identity`、`runtime-sip-call-config` 两个进行中的变更，会与 `settings/sip_card.slint` 重叠。

## Goals / Non-Goals

**Goals:**

- 可交互控件全部使用 Kit 控件或继承 Kit 原语；不再用裸 `TouchArea`/裸 `TextInput` 重写点击、焦点、无障碍或编辑行为。
- 文本字段统一为 `KitTextField`，OSK 通过原生按键事件上屏，删除逐字段 `commit-*` 管线。
- 图标统一为 `@kit-icons` 的 Lucide，删除 `ui/icons/`、`ui/icons.txt` 和构建期下载。
- 联系人行、监控侧栏、摄像头行、对话框 footer、toast 等剩余自研组合改用 Kit 原语。
- 输入框宽度、光标滚动、行按钮、头像居中在 Windows 和 RK3566 上可验证。
- 固定像素高度改为 `control-size`/`KitMetrics`/`LayoutSpace`/内容高度，保证 1024×600 和文本放大不裁切。
- 后端行为不变：SIP、ICE、媒体、监控、联系人、天气、熄屏、键盘引擎算法都不改。

**Non-Goals:**

- 不替换 Rime 输入法引擎，不做平台级 IME。
- 不改变 Kit 主题的视觉语言，不引入第二套品牌色/字体。
- 不重写视频渲染、SIP 信令、ICE、摄像头发现或存储层。
- 不在本次强制迁移 `KitToastHost`/`KitSidebar`；先保留能工作的 Kit 组合，必要时后续单独做。
- 不追求 100% 零自定义组件；允许“只组合 Kit 原语、不重写交互行为”的适配层。

## Decisions

### D1：OSK 改为派发原生按键事件，删除逐字段上屏管线

现状：

```text
OSK 按键 -> KeyboardController -> kb-commit-seq -> KeyboardCtx
                                                    |
                                                    v
                                         KbTextField（裸 TextInput）
```

目标：

```text
OSK 按键 -> KeyboardController -> WindowEvent::KeyPressed / Key::Backspace
                                                    |
                                                    v
                                         KitTextField（原生 TextInput）
```

具体做法：

- Rust 侧 `kb_flush` 不再写 `kb-commit-seq`/`kb-commit-text`/`kb-delete-field`。
- 提交文字（中文候选、字母、符号、空格）通过 `WindowEvent::KeyPressed { text }` + `KeyReleased` 派发；Kit 自己的 `KitFieldService.edit-selection` 已证明这条路径可用。
- 退格通过 `Key::Backspace` 派发，原生编辑器负责删除选区或前一个字符，保留 undo/IME。
- `KeyboardCtx` 只保留 `collapsed`、`lift-offset`、`keyboard-top`、`lift-max`；删除 `commit-seq`/`commit-text`/`delete-field`/`trim-last`。
- `main.slint` 删除 `kb-commit-*` 属性和 `changed` 处理器；约 30 个字段删除三行 `commit-*` 绑定。
- `crates/call-ui/src/lib.rs` 删除 `on_trim_last`，把 `kb_flush` 改为派发窗口事件。

**理由：** `KitTextField` 已经负责光标滚动、选区、undo、IME、无障碍和密码 reveal；唯一阻止我们使用它的是 `commit-seq`。把 OSK 变成“按键源”后，这个理由消失，同时所有原生文本控件都自动兼容 OSK。

**考虑过的替代方案：**

- 保留 `commit-seq`，包一层 `KitTextField` 并调用 `insert-at-cursor`：可作为 D1 失败时的退路；仍需 Rust 派发 Backspace，且每个字段保留少量 wiring。
- 做平台级 IME：长期正确，但 RK3566 无系统 OSK，范围太大，本次不做。
- 继续修裸 `TextInput`：与“不要自己造控件”冲突，否决。

### D2：直接使用 `KitTextField`，删除 `KbTextField` 适配层

`KbTextField` 适配层最后只剩三个补丁：`supporting-text` 别名、`focus-changed`、`max-height` 绕过。它们都不是 Kit 的原生契约，反而掩盖了 Kit 的布局行为，因此全部删除：

```text
所有调用点直接写 KitTextField
  - supporting-text  -> description
  - focus-changed(f) -> changed has-focus => { ... self.has-focus ... }
  - KeyboardCtx      -> keyboard_ctx.slint，只保留 collapsed/lift
```

- 密码字段使用 `purpose: TextPurpose.password`，由 Kit 提供 reveal。
- `accessible-name` 默认就是 `label`，不再手写 `accessible-label`。
- 光标滚动、选区、undo、右键菜单、密码 reveal 全部由 KitTextField 负责。
- 宽度由父布局约束；需要时在实例上写 `width: 100%; min-width: 0`，不放在适配层。
- 不再用 `max-height` 之类的字段级绕过；布局问题用父布局/拆分卡片解决。

**理由：** 保留适配层会让“字段行为”继续分叉；直接使用 KitTextField 后，所有字段的编辑、焦点、无障碍和布局契约完全一致。

**考虑过的替代方案：**

- 保留薄适配层：已实现并验证会引入额外布局递归/别名问题，删除。
- 保留裸 `TextInput` 并继续补 Kit 行为：重复造轮子，否决。

### D3：`KbKey` 继承 `KitPressable`

`KbKey` 不再用 `Rectangle + TouchArea`，改为 `KbKey inherits KitPressable`：

- `focus-on-pointer: false`：点键盘按键不把焦点从输入框抢走。
- 退格：`repeat-on-hold: true`，复用 Kit 的 `motion.repeat-delay`/`repeat-interval`。
- 小标长按：用 `pressed` 启动 `Timer`；触发后发小标并置 `suppress`；`activation-allowed` 在 suppress 时返回 false，阻止主键再上屏。
- 视觉用 `ButtonIntent`：字母键 `secondary`，功能键 `outline`/`quiet`，完成键 `primary`；不再手写白/灰/蓝三套背景。
- 高度用 `control-size` + `KitMetrics.control-height` 或内容 `preferred-height`，不写死 46px。

**理由：** KitPressable 已经处理 pointer-armed、clicked、focus、无障碍、长按连发；`KbKey` 只需要补小标提示和键值映射。

**考虑过的替代方案：**

- `KitButton`：没有小标，且两侧对称图标预留不适合键盘键；否决。
- 保留裸 `TouchArea`：无法复用焦点/无障碍/连发，否决。

### D4：图标统一为 Lucide

- 所有 `property <image>` 图标改为 `property <IconGlyph>`，用 `KitIcon { glyph; ink; }` 渲染。
- 首页应用网格、天气、键盘删除、SIP eye、返回/电话/编辑/删除等全部用 `LucideIcons`。
- `trash-2` 映射为 `LucideIcons.trash()`。
- 删除 `crates/call-ui/ui/icons/`、`ui/icons.txt`、`build.rs::fetch_icons()`。
- 唯一例外：`status_bar.slint` 的 wifi 圆点用内联 `IconGlyph`，绕开 FemtoVG/software 渲染器把 Lucide 退化路径折叠的问题；这不是文件图标源。

**理由：** Kit 已内置 1,999 个 Lucide 图标，图标尺寸/描边/主题 ink 都由 Kit 统一；删除 SVG 目录还去掉构建期 CDN 依赖，设备离线构建更稳。

**考虑过的替代方案：**

- 保留现有 SVG，只替换部分：会继续维护两套图标体系，否决。
- 用 `@image-url` 加载 Lucide SVG：仍然绕开 `IconGlyph` 的主题 ink/尺寸，否决。

### D5：剩余自研组合的替换

| 当前 | 目标 | 说明 |
|---|---|---|
| `AppIcon`（`TouchArea + accessible-role`） | `KitCard`/`KitSurface` + `KitPressable` + `KitIcon` + `KitBadge` | 点击、焦点、无障碍交给 KitPressable；图标盒和角标保持业务视觉 |
| 联系人行（`KitPressable` 内嵌 `KitIconButton`） | 行背景 `Rectangle` + 左侧 `KitPressable` + 右侧三个 `KitIconButton` 平级 | `KitPressable` 内容必须非交互；hover 背景绑定左侧 pressable 的 `hovered` |
| 监控侧栏（手绘 `Rectangle` + 260px） | 贴左 `Rectangle`（右侧圆角）+ `KitNavigationAction` 行 | 摄像头选择是导航动作；左侧贴边所以左侧直角，表面保留主题令牌 |
| 摄像头/设备行 | `KitOption` 或 `KitNavigationAction` | 稳定 token、焦点、选中态由 Kit 管 |
| `CameraDialogFooter`（112px 固定按钮） | `KitDialogFooter` + `KitButtonGroup`，或 `HorizontalLayout` + `horizontal-stretch` | 不写死按钮宽度 |
| `AppToast`（定位壳 + `KitToast`） | 保留定位壳，后续可换 `KitToastHost` | 现在已是 KitToast，不是自研视觉；队列迁移到 Rust 再上 Host |
| `IconTextButton` | 保留为 `KitPressable` 组合 | `KitButton` 会给 leading/trailing 两侧都预留图标宽度，紧凑按钮仍需要这个组合；它没有重写点击/焦点 |
| `Dot`、视频 `Image`、熄屏遮罩 | 保留 | Kit 没有对应物，属于视觉/领域原语 |

`AppIcon` 实现时发现：`KitPressable` 默认 `control-width: intrinsic`，`preferred-width`/`max-width` 都是 120px，作为卡片使用必须显式 `control-width: ControlWidth.fill`；它还把 `max-height` 钉在按钮高度，必须覆盖 `max-height` 才能让 `vertical-stretch` 填满网格。`AppGrid` 同时改为两行 `HorizontalLayout`，让两行都能按剩余高度拉伸。HomePage 用 `width: (parent.width - 20px) * 0.33` 和 `* 0.66` 固定左右比例，不依赖子控件的 `preferred-width`。图标盒尺寸用 `min(88px, width * 0.5, height * 0.45)`，不要再减 padding，否则盒子会明显小于预期。

### D6：响应式与文本缩放

- 删除/替换固定尺寸：`dialpad.slint` 56px、`keyboard.slint` 46px、`kb_text_field.slint` 字段高度、`status_bar.slint` 7%、`home_page.slint` 220px、`monitor_page.slint` 260px、`camera_dialog_footer.slint` 112px。
- 用 `control-size`、`KitMetrics.control-height`、`LayoutSpace`、内容 `preferred-height` 或父布局比例替代。
- 输入框宽度：`width: 100%; min-width: 0; preferred-width: 0`；KitTextField 内部用 `Flickable` 保证光标可见，不再手写 `input.x`。
- 页面内容超出时由 `KitScrollArea` 滚动，不靠压缩字体或裁切。
- 200% 文本是设计目标；1024×600 上允许页面滚动，但不允许控件文字被固定高度裁掉。

### D7：验证方式

- 用 windows-mcp `Snapshot`/UIAutomation 读取控件树，不靠截图猜坐标。
- Windows 每个阶段验证：控件树可读、字段可聚焦、长文本宽度不变、光标可见、行按钮可点、图标正常。
- RK3566 每个阶段验证：触摸、OSK 焦点保持、中文候选上屏、退格、键盘抬升、1024×600 无裁切、软件渲染无明显卡顿。
- 每阶段运行 `cargo fmt --check -p call-ui`、`cargo clippy -p call-ui --all-targets -- -D warnings`、`cargo test -p call-ui --lib`。

### Implementation notes (P2/P3)

- `kb_flush` 不再持有 `RefCell` 借用派发按键：新增 `kb_apply` 先取走 `EngineOutput`、释放借用，再派发原生事件。否则原生编辑器的 focus 回调会重入 `on_kb_any_field_focused`，触发 `RefCell already borrowed`。
- `KbTextField` 适配层已删除：所有调用点直接 `KitTextField`，`supporting-text` 改为 `description`，`focus-changed` 改为 `changed has-focus`；`KeyboardCtx` 移到 `keyboard_ctx.slint`，只保留 collapsed/lift。
- `KitCard` 的内容布局 `height = preferred-height` 和 `KitTextField` 组合会递归；设置页三个卡片改为 `KitSurface` + 普通 `VerticalLayout`。
- 设置页字段很多时 Slint 布局递归会打爆 Windows 默认 1MB 主线程栈；`crates/media_talk_rust/build.rs` 对 Windows 加 `/STACK:8388608`。SIP 媒体/高级字段拆成 `SipMediaCard`，减少单卡字段。
- `KbKey` 使用 `control-width: ControlWidth.fill`、`control-size: ControlSize.comfortable`、`padding-block: 0`；退格 `repeat-on-hold`，小标 `pressed` + Timer + `activation-allowed`。控件树里按键暴露为 button，字母键约 93×40、功能键约 104×40。
- 联系人行：行背景 `Rectangle` + 左侧 `KitPressable` + 右侧三个 `KitIconButton` 平级；左侧 pressable 需要 `max-height: 100000px` 才能撑满行高。
- 监控/设备/profile 行用 `KitNavigationAction`；摄像头卡行没有行点击，保留布局 + 删除按钮。
- `KitSurface`/`KitCard` 的内容高度默认跟随 preferred，不能直接当全高侧栏/卡片；ContactsCard 与监控侧栏暂时保留 `Rectangle` + 主题令牌，后续单独解决。
- `status_bar`、`dialpad`、`home_page`、`monitor_page`、`camera_dialog_footer` 的固定尺寸已替换为 metrics/百分比。

## Risks / Trade-offs

- **原生按键事件在 RK3566 上不可靠** → P0 spike 先验证；失败时回退到 `KitTextField.insert-at-cursor` + Rust 派发 Backspace。
- **设置页字段多导致栈溢出** → Windows `/STACK:8388608`；SIP 媒体字段拆分；Linux/RK3566 默认 8MB 栈，设备端再确认。
- **OSK 按键抢焦点导致键盘收起** → 所有键盘键 `focus-on-pointer: false`；P0 用控件树验证焦点仍在该字段。
- **`KitTextField` 的原生右键/长按菜单干扰触屏** → 必要时设置 `context-menu: TextContextMenu.disabled`；先验证默认行为。
- **`KitTextField` 视觉/高度与现有字段不同** → 通过主题和 `control-size` 调整，不逐页写覆盖；接受一次性的视觉变化。
- **文本放大后 1024×600 放不下** → 页面用 `KitScrollArea`；键盘区域可单独用较小 control-size，但不得裁字。
- **图标名称缺失或字形差异** → 已核对 37 个 SVG，除 `trash-2` 外都有 Lucide 同名；`trash-2` 用 `trash`；逐个阶段编译检查。
- **`KitPressable` 内容必须非交互** → 联系人行改为左侧 pressable + 右侧按钮平级；不要在 pressable 内放 `KitIconButton`。
- **与进行中的 SIP 变更冲突** → 先收尾 `reload-sip-identity`/`runtime-sip-call-config`，或在独立 worktree 中做 UI 大改，最后合并。
- **`KitButton` 两侧图标预留** → 紧凑图标+文字按钮继续用 `IconTextButton`（继承 KitPressable），不强行改成 KitButton。

## Migration Plan

```text
P0  Spike
    - 一个 KitTextField + 一个 OSK 按键，验证原生按键派发
    - Windows + RK3566：焦点保持、中文上屏、退格、键盘不收起
    - 失败则回到 insert-at-cursor 方案，不继续 P2

P1  图标 + 自研按钮
    - Lucide 全量替换；AppIcon -> KitPressable 组合
    - 删除 ui/icons、ui/icons.txt、fetch_icons
    - 验证：应用网格、天气、键盘、SIP eye、联系人行图标

P2  文本输入 + OSK
    - 删除 KbTextField 适配层，所有字段直接 KitTextField
    - focus-changed 改 changed has-focus；supporting-text 改 description
    - kb_flush 改为原生按键事件；删除 commit-* / trim-last
    - 验证：全部设置字段、联系人字段、摄像头对话框、密码 reveal

P3  列表/表面
    - 联系人行重排 + 头像居中
    - 监控侧栏、摄像头行、dialog footer、toast
    - 验证：行按钮、滚动条、焦点、1024×600

P4  响应式与清理
    - 固定高度/宽度替换为 metrics
    - 删除死代码、未用图标、旧注释
    - 全量 fmt/clippy/test + Windows/RK3566 回归
```

每个阶段单独提交，应用必须可启动；失败时只回滚该阶段提交。P0 是硬门禁：不通过不进入 P2。

## Open Questions

- RK3566 的 linuxkms-software 后端是否稳定支持从 Slint 回调派发 `WindowEvent::KeyPressed`？P0 必须实测。
- `KitTextField` 已直接使用；后续不再保留字段适配层。
- `AppToast` 是否在 P3 迁移到 `KitToastHost` 并把队列移到 Rust？当前优先保证行为，不强制。
- 监控侧栏最终用 `KitNavigationAction` 还是 `KitSidebar`？当前倾向前者，除非后续需要应用级导航。
- 200% 文本是否为设备验收硬指标？当前按“可滚动但不裁切”设计，设备实测后再定。
- 与 `reload-sip-identity`/`runtime-sip-call-config` 的合并顺序：先收尾还是先开 UI worktree？
