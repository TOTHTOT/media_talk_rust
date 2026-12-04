fn main() {
    // i18n: 打包 lang/<语言>/LC_MESSAGES/call-ui.po, 运行时按系统 locale 自动选择,
    // UI 侧可用 slint::select_bundled_translation 切换; 文案以中文为源串, zh.po 留空做回退
    for po in [
        "lang/zh/LC_MESSAGES/call-ui.po",
        "lang/en/LC_MESSAGES/call-ui.po",
    ] {
        println!("cargo:rerun-if-changed={po}");
    }
    // Kit 构建助手会注册 @kit 模块和共享的 Rust/Slint 类型契约;
    // 主题、弹层和 choices 服务由运行时 slint_kit::install 安装.
    let config = slint_kit_build::config()
        .with_bundled_translations("lang")
        // 不用默认 msgctxt (组件名), po 里不写 context, 同串合并翻译
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        // 无头 UI 测试的 ElementHandle 需要 Slint 生成调试元数据;
        // release 包不启用, 避免体积和源码信息泄漏.
        .with_debug_info(cfg!(debug_assertions));
    slint_kit_build::compile_with_config("ui/main.slint", config).expect("slint compile failed");
}
