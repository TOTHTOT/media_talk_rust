## MODIFIED Requirements

### Requirement: 屏幕键盘兼容

每一个接受用户输入的文本字段 MUST 直接使用 `KitTextField`，MUST NOT 再包一层自研字段适配层。聚焦这样的字段 MUST 显示屏幕键盘；屏幕键盘 MUST 通过原生按键事件把提交文字和退格送入当前聚焦的原生编辑器，MUST NOT 依赖逐字段的 `commit-seq`/`commit-text`/`delete-field` 管线。非文本控件 MUST NOT 弹出屏幕键盘。

#### Scenario: 通过屏幕键盘输入文字
- **WHEN** 用户聚焦文本字段并用屏幕键盘输入
- **THEN** 键盘可见
- **AND** 上屏字符、退格和中文候选会更新当前字段
- **AND** 收起键盘后输入的文字仍保留在字段中

#### Scenario: 非文本 Kit 控件不弹键盘
- **WHEN** 用户打开下拉、菜单、滑块、开关、标签页、对话框操作或其他非文本控件
- **THEN** 屏幕键盘不出现
- **AND** 控件自身的触摸/键盘导航仍然工作

#### Scenario: 键盘按键不抢输入焦点
- **WHEN** 用户按下屏幕键盘上的字母、符号、退格或模式键
- **THEN** 当前文本字段保持焦点
- **AND** 提交文字或退格进入该字段
- **AND** 键盘不因按键点击而收起

#### Scenario: 不存在静默的文本输入死路
- **WHEN** 检查 UI 中的文本输入组件
- **THEN** 没有使用裸 `TextInput` 或未验证的 Kit 原生文本控件
- **AND** 运行中的应用里每个可编辑字段都能收到上屏文字

### Requirement: 分阶段、可运行的迁移

迁移 SHALL 按阶段进行，并且每个阶段完成后应用 MUST 仍可构建、启动和正常使用。material 和 Kit 组件 MAY 临时共存，但最终状态 MUST 删除 material 以及自研控件层。

#### Scenario: 阶段之间应用保持可用
- **WHEN** 设置页、应用壳或后续页面完成迁移
- **THEN** 其他页面仍能打开，原有操作仍然工作
- **AND** 应用可以在 Windows 和目标设备上启动

#### Scenario: 最终清理
- **WHEN** 迁移完成
- **THEN** 没有任何 call-ui 文件 import `material-1.1.0`
- **AND** material 下载/补丁步骤及其构建依赖被删除
- **AND** 自定义 `OptionDropDown` 组件被 Kit 下拉或菜单替代并删除
- **AND** `KbTextField` 适配层、`KbKey` 的裸 `TouchArea` 实现和 `KeyboardCtx.commit-*` 管线被删除；`KeyboardCtx` 只保留在 `keyboard_ctx.slint` 的 collapsed/lift 属性
- **AND** `ui/icons/`、`ui/icons.txt` 和 `build.rs` 的 `fetch_icons()` 被删除

### Requirement: 迁移页面覆盖范围

设置页、应用壳和状态栏/toast 层、首页、拨号/通讯录界面、监控/通话覆盖层 SHALL 使用 Kit 组件实现视觉部分。视频渲染本身仍使用现有媒体表面。通话全屏模式 MUST 保持没有状态栏和页面壳。

#### Scenario: 设置页使用 Kit 控件
- **WHEN** 设置页显示
- **THEN** 卡片、按钮、休眠时间选择器、亮度滑块和反馈使用 Kit 组件
- **AND** 文本字段使用 `KitTextField`，图标来自 Lucide

#### Scenario: 应用壳和反馈使用 Kit 组件
- **WHEN** 应用壳显示
- **THEN** 状态栏、页面表面、错误条和 toast 使用 Kit 组件
- **AND** 原有页面切换和键盘抬升行为保持不变

#### Scenario: 通话全屏保持原布局
- **WHEN** 通话进入全屏视频模式
- **THEN** 状态栏和页面壳和以前一样隐藏
- **AND** 通话控制使用 Kit 组件覆盖在视频表面之上

## ADDED Requirements

### Requirement: 原生控件优先

可交互 UI MUST 使用 Kit 提供的控件或继承 Kit 原语；MUST NOT 用裸 `TouchArea` + `accessible-role` 重新实现按钮、卡片或列表行的点击/焦点/无障碍行为。自定义组件 MAY 组合 Kit 原语，但 MUST NOT 重新实现指针、键盘、焦点或无障碍语义。

#### Scenario: 应用图标使用 KitPressable
- **WHEN** 审查应用网格图标
- **THEN** 它继承或使用 `KitPressable`，并暴露 `accessible-name`
- **AND** 它没有自己的 `TouchArea` 点击处理或手写 `accessible-role`

#### Scenario: 键盘按键使用 KitPressable
- **WHEN** 审查屏幕键盘按键
- **THEN** 它继承 `KitPressable`，并通过 `focus-on-pointer: false` 保持输入焦点
- **AND** 长按连发由 `repeat-on-hold` 或等价的 Kit 原语提供

#### Scenario: 联系人行动作可点击
- **WHEN** 用户点击联系人行的电话、编辑或删除按钮
- **THEN** 对应动作被触发
- **AND** 按钮与行点击区是平级关系，不嵌套在 `KitPressable` 内

### Requirement: 图标唯一来源

call-ui 的界面图标 MUST 来自 `@kit-icons` 的 Lucide 图标集，并通过 `KitIcon`/`IconGlyph` 渲染。MUST NOT 保留 `ui/icons/*.svg` 作为界面图标源，MUST NOT 在构建期下载图标。仅允许为渲染器兼容性保留内联 `IconGlyph` 例外（例如状态栏 wifi 圆点）。

#### Scenario: 应用网格和天气图标使用 Lucide
- **WHEN** 审查首页应用网格或天气图标
- **THEN** 图标来自 `LucideIcons`
- **AND** 不存在对应的 `ui/icons/*.svg` 引用

#### Scenario: 离线构建
- **WHEN** 在没有网络的环境构建 call-ui
- **THEN** 图标不触发任何下载步骤
- **AND** 构建仍能完成

#### Scenario: 图标尺寸跟随主题
- **WHEN** 主题的 `text-scale` 或 `control-size` 改变
- **THEN** `KitIcon` 的尺寸随 Kit 的图标度量变化
- **AND** 不依赖固定像素的 `Image` 图标

### Requirement: 文本缩放与响应式

迁移页面 MUST 在 1024×600 目标屏和放大文本下保持可用。控件高度 MUST 由内容、`control-size`、`KitMetrics` 或 `LayoutSpace` 决定，MUST NOT 用固定像素高度裁切文字、图标或输入光标。宽度 MUST 由父布局约束，MUST NOT 被输入内容反向撑宽。

#### Scenario: 输入框不随内容变宽
- **WHEN** 用户在文本字段输入超过可视宽度的内容
- **THEN** 输入框外框宽度保持不变
- **AND** 文本随光标水平滚动，光标始终可见

#### Scenario: 放大文本不裁切
- **WHEN** 主题 `text-scale` 增大
- **THEN** 文本、按钮、键盘按键和字段高度随内容增长
- **AND** 没有文字或图标被固定高度裁切

#### Scenario: 1024×600 布局完整
- **WHEN** 应用在 1024×600 上显示
- **THEN** 页面、卡片、弹层和对话框不被裁出屏幕
- **AND** 键盘弹出时聚焦字段可见
