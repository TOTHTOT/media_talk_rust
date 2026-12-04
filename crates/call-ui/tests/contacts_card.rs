//! Headless 通讯录回归: 搜索输入, 图标添加弹窗, 编辑弹窗回填与保存.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use call_ui::{ContactEntry, MainWindow};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use slint::{ComponentHandle as _, LogicalSize, ModelRc, VecModel};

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

fn find_button(ui: &MainWindow, label: &str) -> ElementHandle {
    find_role(ui, label, AccessibleRole::Button)
}

fn find_field(ui: &MainWindow, label: &str) -> ElementHandle {
    find_role(ui, label, AccessibleRole::TextInput)
}

fn press(ui: &MainWindow, label: &str) {
    find_button(ui, label).invoke_accessible_default_action();
}

fn contact(id: i32, name: &str, number: &str) -> ContactEntry {
    ContactEntry {
        id,
        name: name.into(),
        number: number.into(),
    }
}

#[test]
fn contacts_search_add_and_edit_are_headless() {
    init_no_event_loop();

    let ui = MainWindow::new().unwrap();
    slint_kit::install(&ui);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1024.0, 600.0));

    ui.set_contacts(ModelRc::new(VecModel::from(vec![
        contact(1, "门口机", "1002"),
        contact(2, "车库", "18800001111"),
        contact(3, "Alice", "alice@example.com"),
    ])));

    // 主页应用卡片 "通话" 打开拨号页.
    press(&ui, "通话");
    assert_eq!(ui.get_page(), 1);

    // 搜索框输入会写回主窗口查询词并触发过滤回调.
    let searches = Rc::new(Cell::new(0));
    ui.on_search_contacts({
        let searches = searches.clone();
        move |_query| {
            searches.set(searches.get() + 1);
        }
    });
    let search = find_field(&ui, "搜索联系人");
    search.set_accessible_value("1002");
    assert_eq!(ui.get_contact_query().as_str(), "1002");
    assert!(searches.get() > 0, "search callback should run");

    // 图标添加按钮打开弹窗, 填名称 + SIP ID 后保存.
    let added = Rc::new(RefCell::new(None::<(String, String)>));
    ui.on_add_contact({
        let added = added.clone();
        move |name, number| {
            *added.borrow_mut() = Some((name.to_string(), number.to_string()));
        }
    });

    press(&ui, "添加联系人");
    slint::platform::update_timers_and_animations();
    let name_field = find_field(&ui, "姓名");
    let name_y = name_field.absolute_position().y;
    name_field.set_accessible_value("测试联系人");
    let name_y_after = find_field(&ui, "姓名").absolute_position().y;
    assert!(
        (name_y_after - name_y).abs() < 0.5,
        "name field is above the keyboard; content must not lift ({name_y} -> {name_y_after})"
    );
    let sip_field = find_field(&ui, "SIP ID");
    sip_field.set_accessible_value("1003");
    assert_eq!(
        find_field(&ui, "姓名").accessible_value().unwrap().as_str(),
        "测试联系人"
    );
    assert!(
        ui.get_text_input_focused(),
        "typing in the dialog should hold text-input focus"
    );
    assert!(
        find_button(&ui, "保存").accessible_enabled().unwrap(),
        "save should enable after both fields are filled"
    );

    // 点弹窗里的空白应让输入框失焦; 之前焦点会一直留在姓名字段.
    let body = ElementHandle::find_by_element_id(&ui, "ContactDialog::body-focus")
        .next()
        .expect("dialog body focus scope");
    let body_pos = body.absolute_position();
    let blank = slint::LogicalPosition::new(body_pos.x + 4.0, body_pos.y + 4.0);
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: blank });
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position: blank,
            button: slint::platform::PointerEventButton::Left,
        });
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: blank,
            button: slint::platform::PointerEventButton::Left,
        });
    assert!(
        !ui.get_text_input_focused(),
        "clicking dialog blank space must release text-input focus"
    );
    // 字段仍在背景点击层之上, 再点输入框应重新聚焦.
    find_field(&ui, "姓名").mock_single_click(slint::platform::PointerEventButton::Left);
    assert!(
        ui.get_text_input_focused(),
        "clicking the field must focus it again"
    );

    press(&ui, "保存");
    slint::platform::update_timers_and_animations();
    assert!(
        !ui.get_text_input_focused(),
        "closing the dialog must release text-input focus so the keyboard hides"
    );
    assert_eq!(
        added
            .borrow()
            .as_ref()
            .map(|(name, number)| (name.as_str(), number.as_str())),
        Some(("测试联系人", "1003"))
    );
    assert_eq!(
        ui.get_contact_query().as_str(),
        "",
        "adding a contact clears the search so it stays visible"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "保存")
            .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            .is_none(),
        "dialog should close after save"
    );

    // 铅笔按钮复用同一弹窗, 预填并走 update 回调.
    let updated = Rc::new(RefCell::new(None::<(i32, String, String)>));
    ui.on_update_contact({
        let updated = updated.clone();
        move |id, name, number| {
            *updated.borrow_mut() = Some((id, name.to_string(), number.to_string()));
        }
    });

    press(&ui, "编辑 门口机");
    slint::platform::update_timers_and_animations();
    assert_eq!(
        find_field(&ui, "姓名").accessible_value().unwrap().as_str(),
        "门口机"
    );
    assert_eq!(
        find_field(&ui, "SIP ID")
            .accessible_value()
            .unwrap()
            .as_str(),
        "1002"
    );
    find_field(&ui, "SIP ID").set_accessible_value("1002@local");
    press(&ui, "保存");
    assert_eq!(
        updated
            .borrow()
            .as_ref()
            .map(|(id, name, number)| (*id, name.as_str(), number.as_str())),
        Some((1, "门口机", "1002@local"))
    );
}
