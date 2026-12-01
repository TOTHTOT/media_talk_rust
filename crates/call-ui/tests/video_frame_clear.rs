//! Headless UI 回归: 通话终态事件必须清空 `video-frame`, 避免上一通残帧.

use call_ui::MainWindow;
use call_ui::app::UiEvent;
use call_ui::bridge::UiHandle;
use slint::{ComponentHandle as _, Image, Rgba8Pixel, SharedPixelBuffer};

fn set_frame(ui: &MainWindow) {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
    buf.make_mut_bytes().fill(0xFF);
    ui.set_video_frame(Image::from_rgba8(buf));
    assert_eq!(ui.get_video_frame().size().width, 2);
}

/// `UiHandle::post` 用 invoke_from_event_loop 排队; quit 再 run 一次把
/// 队列里的终态事件和 Quit 都处理掉.
fn run_queued_ui_events() {
    slint::quit_event_loop().unwrap();
    slint::run_event_loop().unwrap();
}

#[test]
fn terminated_and_failed_clear_video_frame() {
    i_slint_backend_testing::init_integration_test_with_system_time();

    let ui = MainWindow::new().unwrap();
    let app: call_ui::bridge::SharedApp = Default::default();
    let handle = UiHandle::new(ui.as_weak(), app);

    set_frame(&ui);
    handle.post(UiEvent::Terminated {
        reason: "test terminated".into(),
    });
    run_queued_ui_events();
    assert_eq!(
        ui.get_video_frame().size().width,
        0,
        "Terminated must clear video-frame"
    );

    // 第二通重新上帧后失败, 同样不能残留.
    set_frame(&ui);
    handle.post(UiEvent::Failed {
        reason: "test failed".into(),
    });
    run_queued_ui_events();
    assert_eq!(
        ui.get_video_frame().size().width,
        0,
        "Failed must clear video-frame"
    );
}
