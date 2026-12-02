//! 接收视频帧 → slint 纹理: GStreamer 流线程回调里拷帧进
//! SharedPixelBuffer, invoke_from_event_loop 把 Image 刷到 UI.
//! 25fps 级别的 invoke 开销可接受, 不做帧丢弃节流 (YAGNI).

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::sync::atomic::{AtomicBool, Ordering};

/// 只打一次首帧尺寸: 用于确认对端实际分辨率和 tap 缓冲大小
static FIRST_FRAME_LOGGED: AtomicBool = AtomicBool::new(false);

/// 清空视频帧: 流停止后最后一帧会残留在 video-frame 属性上, 停流路径
/// (通话结束/监控停止) 必须调本函数复位. 两个消费页 (in_call/monitor) 的
/// Image 都包在黑底 Rectangle 里, 设空 Image 即恢复黑屏
pub fn clear_frame(ui: &crate::MainWindow) {
    tracing::debug!("clear video-frame");
    ui.set_video_frame(Image::default());
}

/// 构造视频帧 tap: 每帧拷进 slint::Image 推到 MainWindow.video_frame.
/// 回调跑在 GStreamer 流线程 — 只拷数据 + invoke, 别碰 UI 状态
pub fn make_frame_sink(ui: slint::Weak<crate::MainWindow>) -> ipcam_gst::VideoFrameSink {
    std::sync::Arc::new(parking_lot::Mutex::new(
        move |f: ipcam_gst::RawVideoFrame| {
            let row = f.width as usize * 4;
            // 防护: 上游若违反 stride 契约 (data 短于 stride*height 或
            // stride 比一行像素还窄), 直接切片索引会 panic 在 GStreamer
            // 流线程的 appsink 回调里, unwind 跨 FFI 边界 = 进程 abort.
            // 数据不足就丢这一帧, 不推
            if f.stride < row || f.data.len() < f.stride * f.height as usize {
                tracing::warn!(
                    width = f.width,
                    height = f.height,
                    stride = f.stride,
                    data_len = f.data.len(),
                    "video tap: frame data shorter than stride*height, dropping frame"
                );
                return;
            }
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(f.width, f.height);
            if !FIRST_FRAME_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::info!(
                    width = f.width,
                    height = f.height,
                    stride = f.stride,
                    bytes = f.data.len(),
                    "video tap first frame"
                );
            }
            let dst = buf.make_mut_bytes();
            for y in 0..f.height as usize {
                let src = &f.data[y * f.stride..y * f.stride + row];
                dst[y * row..(y + 1) * row].copy_from_slice(src);
            }
            // slint::Image 不是 Send (VRc 内部是 *mut), 不能跨线程移动;
            // SharedPixelBuffer 是纯像素存储可以 Send, 在事件循环里再包成 Image
            let ui = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_video_frame(Image::from_rgba8(buf));
                }
            });
        },
    ))
}
