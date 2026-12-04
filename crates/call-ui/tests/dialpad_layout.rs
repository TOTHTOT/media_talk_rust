//! Headless 拨号盘回归: 点号输入, 号码栏退格, 键盘行拉伸填满高度.

use call_ui::{ContactEntry, MainWindow};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use slint::{ComponentHandle as _, LogicalSize, ModelRc, VecModel};

/// 按无障碍名称找唯一按钮; 过滤掉同名 Text, 避免控件树里重名.
fn find_button(ui: &MainWindow, label: &str) -> ElementHandle {
    let matches: Vec<_> = ElementHandle::find_by_accessible_label(ui, label)
        .filter(|element| element.accessible_role() == Some(AccessibleRole::Button))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one button labeled {label:?}, found {}",
        matches.len()
    );
    matches.into_iter().next().unwrap()
}

/// 通过无障碍默认动作触发按钮, 等价于触摸点击.
fn press(ui: &MainWindow, label: &str) {
    find_button(ui, label).invoke_accessible_default_action();
}

#[test]
fn dialpad_dot_and_backspace_stretch_to_fill() {
    init_no_event_loop();

    let ui = MainWindow::new().unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1024.0, 600.0));

    // 主页应用卡片 "通话" 打开拨号页 (page = 1).
    press(&ui, "通话");
    assert_eq!(ui.get_page(), 1, "call app should open the dial page");

    // 空号码时退格和拨打都应禁用.
    assert!(
        !find_button(&ui, "删除").accessible_enabled().unwrap(),
        "backspace must be disabled while the number is empty"
    );
    assert!(
        !find_button(&ui, "拨打").accessible_enabled().unwrap(),
        "call must be disabled while the number is empty"
    );

    // 点号和数字都能写进号码栏, 可直接输入 IP.
    for key in ["1", ".", "2", "3"] {
        press(&ui, key);
    }
    assert_eq!(ui.get_dial_number().as_str(), "1.23");
    assert!(find_button(&ui, "删除").accessible_enabled().unwrap());
    assert!(find_button(&ui, "拨打").accessible_enabled().unwrap());

    // 退格删掉最后一个字符, 与 wiring.rs 的处理器同一逻辑.
    ui.on_dial_backspace({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let mut number = ui.get_dial_number().to_string();
                if number.pop().is_some() {
                    ui.set_dial_number(number.as_str().into());
                }
            }
        }
    });
    press(&ui, "删除");
    assert_eq!(ui.get_dial_number().as_str(), "1.2");

    // 通讯录点行填号仍然生效: DialPage 的 number-text 与 MainWindow 双向绑定.
    ui.set_contacts(ModelRc::new(VecModel::from(vec![ContactEntry {
        id: 1,
        name: "门口机".into(),
        number: "1002".into(),
    }])));
    press(&ui, "门口机 1002");
    assert_eq!(ui.get_dial_number().as_str(), "1002");

    // 键盘四行拉伸: 按键明显高于旧的 36px, 底行贴近卡片底部.
    let key_1 = find_button(&ui, "1");
    let key_0 = find_button(&ui, "0");
    assert!(
        key_1.size().height >= 70.0,
        "keys should stretch to fill the card, got {}px",
        key_1.size().height
    );

    let bottom = key_0.absolute_position().y + key_0.size().height;
    assert!(
        (540.0..=600.0).contains(&bottom),
        "bottom key row should sit near the card bottom, got {bottom}px"
    );

    // 旧的 * 和 # 已从拨号盘移除.
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "*")
            .next()
            .is_none(),
        "* key should be removed"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "#")
            .next()
            .is_none(),
        "# key should be removed"
    );
}
