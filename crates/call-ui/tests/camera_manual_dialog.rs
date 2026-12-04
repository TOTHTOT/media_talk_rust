//! Headless 回归: 手动添加 IPC 弹窗的字段必须可编辑, 关闭后释放焦点.

use call_ui::MainWindow;
use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use slint::{ComponentHandle as _, LogicalSize};

fn find_role(ui: &MainWindow, label: &str, role: AccessibleRole) -> ElementHandle {
    let matches: Vec<_> = ElementHandle::find_by_accessible_label(ui, label)
        .filter(|element| element.accessible_role() == Some(role))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {role:?} labeled {label:?}, found {}",
        matches.len()
    );
    matches.into_iter().next().unwrap()
}

fn press(ui: &MainWindow, label: &str) {
    find_role(ui, label, AccessibleRole::Button).invoke_accessible_default_action();
}

#[test]
fn manual_camera_fields_are_editable_headless() {
    init_no_event_loop();

    let ui = MainWindow::new().unwrap();
    slint_kit::install(&ui);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1024.0, 600.0));

    press(&ui, "设置");
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_page(), 2);

    let sv = ElementHandle::find_by_element_id(&ui, "SettingsPage::sv")
        .next()
        .expect("settings scroll area");
    sv.scroll(0.0, -400.0);
    slint::platform::update_timers_and_animations();

    press(&ui, "手动添加");
    slint::platform::update_timers_and_animations();

    let name = find_role(&ui, "名称", AccessibleRole::TextInput);
    assert_eq!(
        name.accessible_enabled(),
        Some(true),
        "manual camera name field must not be inert inside the modal"
    );
    assert_eq!(name.accessible_read_only(), Some(false));
    name.set_accessible_value("门口机");
    assert_eq!(
        find_role(&ui, "名称", AccessibleRole::TextInput)
            .accessible_value()
            .unwrap()
            .as_str(),
        "门口机"
    );

    for label in ["RTSP URL", "用户名", "密码"] {
        let field = find_role(&ui, label, AccessibleRole::TextInput);
        assert_eq!(
            field.accessible_enabled(),
            Some(true),
            "{label} field must be enabled inside the modal"
        );
    }
    assert!(ui.get_text_input_focused());

    press(&ui, "取消");
    slint::platform::update_timers_and_animations();
    assert!(
        !ui.get_text_input_focused(),
        "closing the manual camera dialog must release text-input focus"
    );
}
