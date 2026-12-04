//! 跨领域工具与 UI 装配: 屏幕硬件、视频帧、天气拉取、回调 wiring.
//! 领域模块 (session/store/camera/ice/keyboard/media) 仍留在各自目录.

pub(crate) mod screen;
pub mod video;
pub(crate) mod weather;
pub(crate) mod wiring;
