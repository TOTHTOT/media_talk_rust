//! Headless 回归: 错误级通知复用 toast, 不允许再出现全屏错误条.

use std::time::Duration;

use call_ui::MainWindow;
use i_slint_backend_testing::{AccessibleRole, ElementHandle, init_no_event_loop};
use slint::{ComponentHandle as _, LogicalSize};

#[test]
fn error_notice_uses_compact_toast() {
    init_no_event_loop();

    let ui = MainWindow::new().unwrap();
    slint_kit::install(&ui);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1024.0, 600.0));

    ui.invoke_notify(2, 0, "测试错误".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    slint::platform::update_timers_and_animations();

    let alerts: Vec<_> = ElementHandle::find_by_accessible_label(&ui, "测试错误")
        .filter(|element| element.accessible_role() == Some(AccessibleRole::Groupbox))
        .collect();
    assert_eq!(alerts.len(), 1, "error notice should render one toast");
    let toast = &alerts[0];
    let size = toast.size();
    let position = toast.absolute_position();
    assert!(
        size.width <= 400.0 && size.height <= 160.0,
        "error toast must stay compact, got {}x{}",
        size.width,
        size.height
    );
    assert!(
        position.y > 300.0,
        "error toast should sit at the bottom, got y={}",
        position.y
    );
}
