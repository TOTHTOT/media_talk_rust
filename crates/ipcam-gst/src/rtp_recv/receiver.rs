//! RTP 接收器: 从 UDP 端口收 RTP 流, 出口可单开或同时开 (tee 分叉):
//!   存盘 (cfg.path): 音视频合进同一个 TS 流文件
//!   播放 (cfg.playback): 解码后送本机扬声器/屏幕, 全双工对讲的收端
//!   视频 tap (cfg.video_tap): 视频解码后经 appsink 回调吐 RGBA 裸帧
//!     (GUI 纹理通路); tap 存在时取代 autovideosink 播放分支, 不影响
//!     音频 playback 和存盘
//!
//! 管线拓扑 (单出口时没有 tee, 直链):
//!   视频: udpsrc(port) → rtph264depay → h264parse ─┬→ queue → mpegtsmux.sink_%d
//!         (存盘)                                    └→ queue → avdec_h264
//!                                                    → videoconvert → autovideosink (播放,
//!                                                      tap=Some 时换 capsfilter(RGBA) → appsink)
//!   音频: udpsrc(port) → rtppcmxdepay → mulawdec/alawdec ─┬→ audioconvert
//!           → audioresample → opusenc → queue → mpegtsmux.sink_%d        (存盘)
//!                                                        └→ queue → audioconvert
//!                                                          → audioresample → autoaudiosink (播放)
//!   mpegtsmux → filesink (.ts)
//!
//! 设计约束:
//!   - udpsrc 绑定 0.0.0.0 接受任意来源的 RTP 包 (对端可能有多个 IP)
//!   - 用 TS 不用 mp4: mp4mux 是 aggregator, 要等齐所有 pad 才输出, 一路
//!     媒体静默就整体卡死 (实测录像 0 字节 + 播放黑屏), 且 moov 索引只在
//!     EOS 写, 进程被杀整个文件作废. TS 流式写出, 崩了也能播. 要 mp4 的
//!     话事后 `ffmpeg -i in.ts -c copy out.mp4` 无损转封装
//!   - TS 不认 G.711/裸 PCM (mpegtsmux 音频只收 mpeg/AAC/AC3/opus 等),
//!     所以 G.711 存盘前解码转 opus
//!   - stop() 从每个 udpsrc 的 src pad 注入 EOS, 等 muxer 收尾 (bus 出现
//!     EOS/Error) 才落 Null. TS 没有索引, EOS 只是冲刷, 丢了也只是
//!     缺结尾而不是整个文件播不了

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use tracing::{debug, info, warn};

use crate::GstStreamError;
use crate::gstutil::{add_and_sync, disable_sink_async, leaky_queue, link_chain, make, static_pad};
use ipcam_core::{AudioCodec, VideoCodec};

use super::config::{RtpRecvConfig, SipRecvConfig};

/// RTP 接收器句柄.
#[derive(Debug, Clone)]
pub struct RtpReceiver {
    pipeline: gst::Pipeline,
    stop_flag: Arc<AtomicBool>,
    /// 各轨 udpsrc 的 src pad, stop() 时从这里注入 EOS
    src_pads: Arc<Vec<gst::Pad>>,
    stats: Arc<crate::PktStats>,
    /// 是否带录像出口 (path=Some): 只有录像才需要等 EOS 冲刷 muxer
    record: bool,
}

impl RtpReceiver {
    /// (视频包数, 音频包数) -- udpsrc src pad 上的 probe 实时累加
    pub fn packet_counts(&self) -> (u64, u64) {
        (
            self.stats.video_pkts.load(Ordering::Relaxed),
            self.stats.audio_pkts.load(Ordering::Relaxed),
        )
    }

    /// 停止接收: 先给下游发 EOS (muxer 冲刷收尾), 再拆管线.
    /// 可重复调用 (Drop 也会调).
    pub fn stop(&self) {
        if self.stop_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        for pad in self.src_pads.iter() {
            let _ = pad.push_event(gst::event::Eos::new());
        }
        // 只有录像出口需要等 EOS 把 muxer/filesink 冲刷完; 纯播放
        // (通话) 直接切 Null, 避免 5s 等待拖住 socket 释放.
        if self.record
            && let Some(bus) = self.pipeline.bus()
        {
            let _ = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
        }
        let _ = self.pipeline.set_state(gst::State::Null);
        // 等 Null 切换完成: udpsrc 释放共享 socket 后, 下一通才能重新
        // 绑定同一端口. 超时也继续, 不让挂断卡死.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(1));
    }
}

impl Drop for RtpReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 启动 RTP 接收器.
///
/// # Arguments
///
/// * `cfg`: 接收器配置 (监听端口/编码/录像路径/播放开关)
///
/// returns: Result<RtpReceiver, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
pub fn start_rtp_receiver(cfg: RtpRecvConfig) -> Result<RtpReceiver, GstStreamError> {
    info!(?cfg, "recveiver start");
    cfg.validate()?;
    crate::ensure_init_internal()?;

    let pipeline = gst::Pipeline::new();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(crate::PktStats::default());

    let rtpbin = match cfg.sip.as_ref() {
        Some(sip) => {
            let rtpbin = build_rtpbin(&cfg, sip)?;
            pipeline
                .add(&rtpbin)
                .map_err(|e| GstStreamError::Init(format!("add rtpbin: {e}")))?;
            Some(rtpbin)
        }
        None => None,
    };
    let mux = build_record_mux(&pipeline, cfg.path.as_deref())?;
    let (src_pads, routes) = build_media_tracks(
        &pipeline,
        mux.as_ref(),
        &cfg,
        stats.clone(),
        rtpbin.as_ref(),
    )?;
    if let Some(rtpbin) = rtpbin.as_ref() {
        link_rtpbin_output(rtpbin, &routes);
    }
    spawn_bus_watchdog(&pipeline, stop_flag.clone())?;
    spawn_stats_reporter(stats.clone(), stop_flag.clone());

    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| GstStreamError::Init(format!("pipeline set Playing: {e}")))?;

    Ok(RtpReceiver {
        pipeline,
        stop_flag,
        src_pads: Arc::new(src_pads),
        stats,
        record: cfg.path.is_some(),
    })
}

/// 存盘出口: mpegtsmux → filesink; 纯播放 (path=None) 不建.
/// 用 TS 不用 mp4: mp4mux 是 aggregator, 要等齐所有 pad 才输出,
/// 一路媒体静默就整体卡死 (实测录像 0 字节 + 播放黑屏), 而且 moov
/// 依赖 EOS, 进程被杀整个文件作废. TS 流式写出, 来什么录什么.
fn build_record_mux(
    pipeline: &gst::Pipeline,
    path: Option<&std::path::Path>,
) -> Result<Option<gst::Element>, GstStreamError> {
    let Some(path) = path else { return Ok(None) };
    let mux = make("mpegtsmux")?;
    let filesink = make("filesink")?;
    filesink.set_property("location", path.to_string_lossy().as_ref());
    // 不等 preroll: 播放分支的 sink 可能永远拿不到数据 (对端
    // 静默), async sink 会把整条管线拖在 PAUSED
    filesink.set_property("async", false);
    add_and_sync(pipeline, &[&mux, &filesink])?;
    link_chain(&[&mux, &filesink], "mux to filesink")?;
    Ok(Some(mux))
}

/// 建 rtpbin 并接好 request-pt-map.
///
/// 收端只需要 PT→caps 映射: rtpbin 用 clock-rate 把 RTP 时间戳换算成
/// PTS, 缺了视频 90000 会算错. `ntp-sync`/`latency` 也在这里设置,
/// 保证音视频共享同一套 SR 同步参数.
///
/// # Arguments
///
/// * `cfg`: 接收器配置 (codec/PT/端口)
/// * `sip`: SIP rtpbin 选项 (mux/ntp/latency/bundle)
///
/// returns: Result<gst::Element, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_rtpbin(cfg: &RtpRecvConfig, sip: &SipRecvConfig) -> Result<gst::Element, GstStreamError> {
    let rtpbin = make("rtpbin")?;
    rtpbin.set_property("ntp-sync", sip.ntp_sync);
    // 1.24/1.28 默认 false, 必须显式开; RTCP SR 才能参与音画对齐.
    if sip.latency_ms > 0 {
        rtpbin.set_property("latency", sip.latency_ms);
    }
    rtpbin.set_property("do-sync-event", true);

    let mut maps: std::collections::HashMap<(u32, u32), gst::Caps> =
        std::collections::HashMap::new();
    let video_session = if sip.bundle { 0 } else { 1 };
    if let Some((_, codec)) = cfg.audio {
        maps.insert(
            (0, codec.pt as u32),
            rtp_caps(
                "audio",
                codec.pt,
                codec.clock_rate,
                codec.codec.rtpmap_name(),
                Some(1),
            ),
        );
    }
    if let Some((_, codec)) = cfg.video {
        let names = video_codec_names(codec.codec)?;
        maps.insert(
            (video_session, codec.pt as u32),
            rtp_caps("video", codec.pt, codec.clock_rate, names.encoding, None),
        );
    }
    let maps = Arc::new(maps);
    rtpbin.connect("request-pt-map", false, move |values| {
        let session = values[1].get::<u32>().ok()?;
        let pt = values[2].get::<u32>().ok()?;
        maps.get(&(session, pt)).map(|caps| caps.to_value())
    });
    Ok(rtpbin)
}

fn rtp_caps(
    media: &str,
    pt: u8,
    clock_rate: u32,
    encoding: &str,
    channels: Option<i32>,
) -> gst::Caps {
    let encoding = encoding.to_ascii_uppercase();
    let mut s = gst::Structure::builder("application/x-rtp")
        .field("media", media)
        .field("payload", pt as i32)
        .field("clock-rate", clock_rate as i32)
        .field("encoding-name", encoding);
    if let Some(channels) = channels {
        s = s.field("channels", channels);
    }
    gst::Caps::builder_full().structure(s.build()).build()
}

/// 按配置建立视频/音频接收轨, 返回各 udpsrc 的 src pad (stop 时注入 EOS)
/// 和 rtpbin 动态 pad 的 (session, pt) → depay 路由.
type RtpBinRoutes = Arc<std::sync::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>>;

/// 按配置建立视频/音频接收轨, 返回各 udpsrc 的 src pad 和 rtpbin 路由.
///
/// 普通录像/监控路径 (sip=None) 直连 depay; SIP 路径先建 rtpbin head,
/// 把动态 recv pad 的 (session, PT) 映射到 depay, 让 jitterbuffer/SR 参与
/// 时间戳计算. 返回的 src_pad 用于 stop() 时注入 EOS.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `mux`: 可选录像 mux
/// * `cfg`: 接收器配置
/// * `stats`: 收包统计
/// * `rtpbin`: SIP 路径的共享 rtpbin
///
/// returns: Result<(Vec<gst::Pad>, RtpBinRoutes), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_media_tracks(
    pipeline: &gst::Pipeline,
    mux: Option<&gst::Element>,
    cfg: &RtpRecvConfig,
    stats: Arc<crate::PktStats>,
    rtpbin: Option<&gst::Element>,
) -> Result<(Vec<gst::Pad>, RtpBinRoutes), GstStreamError> {
    let mut src_pads = Vec::new();
    let routes: RtpBinRoutes = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let sip = cfg.sip.as_ref();
    let video_session = match sip {
        Some(sip) if sip.bundle => 0,
        _ => 1,
    };
    if let Some((port, rtp_codec)) = cfg.video {
        let codec = rtp_codec.codec;
        let head = match (sip, rtpbin) {
            (Some(sip), Some(rtpbin)) => {
                let names = video_codec_names(codec)?;
                let head = build_rtpbin_video_head(
                    pipeline,
                    rtpbin,
                    cfg,
                    sip,
                    video_session,
                    &names,
                    stats.clone(),
                )?;
                if let Ok(mut map) = routes.lock() {
                    map.insert((video_session, rtp_codec.pt as u32), head.depay.clone());
                }
                head
            }
            _ => build_video_head(
                cfg.video_socket.as_ref(),
                port,
                rtp_codec.pt,
                &video_codec_names(codec)?,
                stats.clone(),
            )?,
        };
        link_and_collect_video(pipeline, mux, cfg, codec, head, &mut src_pads)?;
    }
    if let Some((port, rtp_codec)) = cfg.audio {
        let codec = rtp_codec.codec;
        let head = match (sip, rtpbin) {
            (Some(sip), Some(rtpbin)) => {
                let names = audio_codec_names(codec)?;
                let head =
                    build_rtpbin_audio_head(pipeline, rtpbin, cfg, sip, 0, &names, stats.clone())?;
                if let Ok(mut map) = routes.lock() {
                    map.insert((0, rtp_codec.pt as u32), head.depay.clone());
                }
                head
            }
            _ => build_audio_head(
                cfg.audio_socket.as_ref(),
                port,
                codec,
                &audio_codec_names(codec)?,
                stats.clone(),
            )?,
        };
        link_and_collect_audio(pipeline, mux, cfg, codec, head, &mut src_pads)?;
    }
    Ok((src_pads, routes))
}

fn link_and_collect_video(
    pipeline: &gst::Pipeline,
    mux: Option<&gst::Element>,
    cfg: &RtpRecvConfig,
    codec: VideoCodec,
    head: VideoHead,
    src_pads: &mut Vec<gst::Pad>,
) -> Result<(), GstStreamError> {
    let names = video_codec_names(codec)?;
    link_video_outputs(pipeline, mux, cfg, &head, &names)?;
    src_pads.push(head.src_pad.clone());
    Ok(())
}

fn link_and_collect_audio(
    pipeline: &gst::Pipeline,
    mux: Option<&gst::Element>,
    cfg: &RtpRecvConfig,
    codec: AudioCodec,
    head: AudioHead,
    src_pads: &mut Vec<gst::Pad>,
) -> Result<(), GstStreamError> {
    let names = audio_codec_names(codec)?;
    link_audio_outputs(pipeline, mux, cfg, &head, &names)?;
    src_pads.push(head.src_pad.clone());
    Ok(())
}

/// 后台读 bus, 遇到 EOS/Error 或 stop 置位后退出.
fn spawn_bus_watchdog(
    pipeline: &gst::Pipeline,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), GstStreamError> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| GstStreamError::Init("pipeline has no bus".into()))?;
    std::thread::spawn(move || {
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) else {
                continue;
            };
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            match msg.view() {
                gst::MessageView::Eos(_) => {
                    info!("rtp receiver: EOS");
                    break;
                }
                gst::MessageView::Error(e) => {
                    warn!(error = %e.error(), debug = %e.debug().unwrap_or_default(), "rtp receiver error");
                    break;
                }
                _ => {}
            }
        }
        debug!("rtp receiver: bus thread exiting");
    });
    Ok(())
}

/// 每 2s 报一次收包数: 视频约 fps 个包, 音频 ptime=20ms 即 50 包/s,
/// 看到数字涨就证明数据确实进来了, 问题在对端或网络.
fn spawn_stats_reporter(stats: Arc<crate::PktStats>, stop_flag: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
            let vp = stats.video_pkts.load(Ordering::Relaxed);
            let ap = stats.audio_pkts.load(Ordering::Relaxed);
            info!("rtp receiver stats video_pkts={} audio_pkts={}", vp, ap);
        }
        debug!("rtp receiver stats task exiting");
    });
}

/// udpsrc 的 socket 来源: Some 复用外部共享 socket (对称 RTP, 忽略
/// port; close-socket=false — socket 由调用方持有, 管线 teardown 不能
/// 关掉它, 发送器和重启后的新管线还要用); None 自建并绑 port (旧行为)
fn apply_shared_socket(udpsrc: &gst::Element, socket: Option<&crate::SharedUdpSocket>, port: u16) {
    match socket {
        Some(sock) => {
            udpsrc.set_property("socket", sock.as_gio());
            udpsrc.set_property("close-socket", false);
        }
        None => udpsrc.set_property("port", port as i32),
    }
}

/// tee 的 request pad 接到分支链头
fn link_tee_branch(tee: &gst::Element, branch_head: &gst::Element) -> Result<(), GstStreamError> {
    let src = tee
        .request_pad_simple("src_%u")
        .ok_or_else(|| GstStreamError::Link("tee request src_%u pad failed".into()))?;
    let sink = static_pad(branch_head, "sink")?;
    src.link(&sink)
        .map_err(|e| GstStreamError::Link(format!("failed to link tee to branch: {e}")))?;
    Ok(())
}

/// queue src → mpegtsmux 的 request pad. 构建期急切挂接 (不用懒挂):
/// mpegtsmux 是 collectpads 不是 aggregator, 死 pad 不会拖住输出
/// (实测音频静默下视频照常写 600KB+), 而且急切挂接保证 latency query
/// 能一路摸到 udpsrc, 管线才会被判为 live (live 管线不等 sink preroll,
/// 否则文件/播放 sink 全部卡 PAUSED, 数据流不动)
fn link_mux(
    queue: &gst::Element,
    mux: &gst::Element,
    template: &str,
) -> Result<(), GstStreamError> {
    let mux_pad = mux
        .request_pad_simple(template)
        .ok_or_else(|| GstStreamError::Link(format!("mpegtsmux request {template} pad failed")))?;
    static_pad(queue, "src")?
        .link(&mux_pad)
        .map_err(|e| GstStreamError::Link(format!("failed to link queue to mpegtsmux: {e}")))?;
    Ok(())
}

/// 视频 tap 分支链头之后的一段: decode → convert → [videoscale] →
/// capsfilter(RGBA[, 限宽]) → appsink(回调吐帧). 返回要接进 tee/链尾的
/// 元素列表已 link 完成.
/// capsfilter 锁 RGBA: tap 回调契约就是 RGBA 裸帧 (ingest::tap 同契约).
/// `max_width`: Some(w) 时插 videoscale 且 caps 限宽到 w 以内, 显示通路
/// 没必要搬全尺寸帧. 限宽时必须同时锁 PAR=1/1: 只限宽不限高 videoscale
/// 会只压宽度 (320x240 → 160x240 画面变形), 锁住方像素它才会同比缩高
/// (同 rtp_send 发送链的踩坑记录)
fn build_video_tap_branch(
    decode_name: &str,
    tap: &crate::VideoFrameSink,
    max_width: Option<u32>,
) -> Result<Vec<gst::Element>, GstStreamError> {
    let decode = make(decode_name)?;
    let convert = make("videoconvert")?;
    let mut chain = vec![decode, convert];
    if max_width.is_some() {
        let scale = make("videoscale")?;
        chain.push(scale);
    }
    let rgba = make("capsfilter")?;
    let mut caps = gst::Caps::builder("video/x-raw").field("format", "RGBA");
    if let Some(w) = max_width {
        caps = caps
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .field("width", gst::IntRange::new(1i32, w as i32));
    }
    rgba.set_property("caps", caps.build());
    chain.push(rgba);
    let appsink = make("appsink")?;
    // appsink 走 set_callbacks 不需要 emit-signals; 它也不是 Bin,
    // disable_sink_async 对它 no-op — 两处死配置已删 (auto*sink 的那些是真的, 别误删)
    let sink = appsink
        .clone()
        .dynamic_cast::<gstreamer_app::AppSink>()
        .map_err(|_| GstStreamError::Init("appsink cast failed".into()))?;
    // 只留最新一帧, 旧帧直接丢: 回调消费 (memcpy + UI 纹理上传) 跟不上
    // 流线程时不能让它堆积 — 显示通路要的是低延迟, 不是不丢帧
    sink.set_max_buffers(1);
    sink.set_drop(true);
    let tap = tap.clone();
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |appsink| {
                let sample = appsink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let caps = sample.caps().ok_or(gst::FlowError::Error)?;
                let s = caps.structure(0).ok_or(gst::FlowError::Error)?;
                let width = s.get::<i32>("width").map_err(|_| gst::FlowError::Error)? as u32;
                let height = s.get::<i32>("height").map_err(|_| gst::FlowError::Error)? as u32;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                // videoconvert 输出的 RGBA 是紧凑排列, 但显式按 stride 处理更安全:
                // gst 2.20+ 有 stride 元数据, 这里按紧凑算 (width*4)
                let frame = crate::RawVideoFrame {
                    width,
                    height,
                    stride: width as usize * 4,
                    data: &map,
                };
                (tap.lock())(frame);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    chain.push(appsink);
    Ok(chain)
}

/// 视频接收轨: udpsrc → depay → parse, 之后按出口分: 存盘 (queue → mux)
/// / 播放 (decode → videoconvert → autovideosink; tap=Some 时换成
/// decode → videoconvert → capsfilter(RGBA) → appsink 回调) / tee 双全.
/// `socket`: Some 时 udpsrc 复用该 socket (对称 RTP 共享), 忽略 port.
/// `tap_max_width`: tap 分支显示限宽, 透传给 `build_video_tap_branch`.
/// 返回 udpsrc 的 src pad (stop 时注入 EOS 用)
fn link_video_outputs(
    pipeline: &gst::Pipeline,
    mux: Option<&gst::Element>,
    cfg: &RtpRecvConfig,
    head: &VideoHead,
    names: &VideoCodecNames,
) -> Result<(), GstStreamError> {
    let playback = cfg.playback;
    let tap = cfg.video_tap.as_ref();
    // tap 优先于 autovideosink: tap=Some 时即使 playback=true 视频也走
    // appsink 回调分支, 不弹独立窗口 (GUI 嵌不进 autovideosink)
    match (mux, playback || tap.is_some()) {
        (Some(mux), false) => link_video_record_only(pipeline, head, mux)?,
        (None, true) => link_video_play_only(pipeline, head, names.decode, tap, cfg.tap_max_width)?,
        (Some(mux), true) => {
            link_video_tee(pipeline, head, mux, names.decode, tap, cfg.tap_max_width)?
        }
        (None, false) => {
            return Err(GstStreamError::InvalidConfig(
                "video track with neither record, playback nor tap".into(),
            ));
        }
    }

    info!(
        record = mux.is_some(),
        playback,
        tap = tap.is_some(),
        direct = head.direct,
        "video receive track linked"
    );
    Ok(())
}

struct VideoCodecNames {
    depay: &'static str,
    parse: &'static str,
    decode: &'static str,
    encoding: &'static str,
    media_type: &'static str,
}

fn video_codec_names(codec: VideoCodec) -> Result<VideoCodecNames, GstStreamError> {
    match codec {
        VideoCodec::H264 => Ok(VideoCodecNames {
            depay: "rtph264depay",
            parse: "h264parse",
            decode: "avdec_h264",
            encoding: "H264",
            media_type: "video/x-h264",
        }),
        VideoCodec::H265 => Ok(VideoCodecNames {
            depay: "rtph265depay",
            parse: "h265parse",
            decode: "avdec_h265",
            encoding: "H265",
            media_type: "video/x-h265",
        }),
        other => Err(GstStreamError::InvalidConfig(format!(
            "unsupported video codec for receive: {other:?}"
        ))),
    }
}

struct VideoHead {
    /// RTP udpsrc (统计/EOS 都在它的 src pad 上).
    source: gst::Element,
    /// 额外输入源: 非 mux 的 RTCP udpsrc, 或 mux 时占位的空 appsrc.
    extra_sources: Vec<gst::Element>,
    depay: gst::Element,
    parse: gst::Element,
    bs: gst::Element,
    src_pad: gst::Pad,
    /// true = source 直接连 depay (旧路径); false = source 先进 rtpbin,
    /// depay 由 rtpbin 动态 src pad 驱动.
    direct: bool,
}

/// 旧直连路径的视频头: udpsrc → depay → parse → byte-stream capsfilter.
///
/// 用固定 PT/codec 的 caps 绑定 udpsrc, 不做 jitterbuffer; 录像/监控等
/// 不需要 RTCP 同步的路径走这里. 统计 probe 挂在 udpsrc src pad,
/// 避免 depay 合包导致计数偏小.
///
/// # Arguments
///
/// * `socket`: 可选共享 UDP socket
/// * `port`: 本端监听端口 (无共享 socket 时使用)
/// * `pt`: 协商出的视频 PT
/// * `names`: codec 对应的 depay/parse/decode 元素名
/// * `stats`: 收包统计
///
/// returns: Result<VideoHead, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_video_head(
    socket: Option<&crate::SharedUdpSocket>,
    port: u16,
    pt: u8,
    names: &VideoCodecNames,
    stats: Arc<crate::PktStats>,
) -> Result<VideoHead, GstStreamError> {
    let udpsrc = make("udpsrc")?;
    // udpsrc 绑定 caps, 让后续 depay 能正常工作
    let caps = gst::Caps::builder_full()
        .structure(
            gst::Structure::builder("application/x-rtp")
                .field("media", "video")
                .field("payload", pt as i32)
                .field("encoding-name", names.encoding)
                .build(),
        )
        .build();
    udpsrc.set_property("caps", &caps);
    apply_shared_socket(&udpsrc, socket, port);

    let depay = make(names.depay)?;
    let parse = make(names.parse)?;
    // 强制 byte-stream: tee 分叉后 parse 可能选 avc (avdec 优先),
    // 而 mpegtsmux 只收 byte-stream, 协商失败存盘链静默断流 (实测 0 字节)
    let bs = make("capsfilter")?;
    bs.set_property(
        "caps",
        gst::Caps::builder(names.media_type)
            .field("stream-format", "byte-stream")
            .build(),
    );

    // 在 udpsrc src pad 上装 probe 统计收包数. 不能装在 depay 后面:
    // depay 会把多个连续 RTP 包合并成一个大 buffer 输出, 计数会缩水
    let src_pad = static_pad(&udpsrc, "src")?;
    src_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        stats.video_pkts.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });

    Ok(VideoHead {
        source: udpsrc,
        extra_sources: Vec::new(),
        depay,
        parse,
        bs,
        src_pad,
        direct: true,
    })
}

/// rtpbin 接收路径的视频头: udpsrc → recv_rtp_sink_<session>, depay 等
/// 由 rtpbin 动态 src pad 驱动 (link_video_* 只连 depay 之后).
/// rtpbin 接收路径的视频头: udpsrc → recv_rtp_sink_<session>.
///
/// depay/parse 等后续元素由 rtpbin 动态 src pad 驱动, 这里只负责建立
/// RTP 源和 RTCP 输入. 与旧路径不同, PT 不写死在 udpsrc caps 里,
/// 由 rtpbin 的 request-pt-map 按协商结果解析.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `rtpbin`: 共享 rtpbin 元素
/// * `cfg`: 接收器配置
/// * `sip`: SIP rtpbin 选项
/// * `session`: 视频 rtpbin session 编号
/// * `names`: codec 对应的 depay/parse/decode 元素名
/// * `stats`: 收包统计
///
/// returns: Result<VideoHead, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_rtpbin_video_head(
    pipeline: &gst::Pipeline,
    rtpbin: &gst::Element,
    cfg: &RtpRecvConfig,
    sip: &SipRecvConfig,
    session: u32,
    names: &VideoCodecNames,
    stats: Arc<crate::PktStats>,
) -> Result<VideoHead, GstStreamError> {
    let (port, _) = cfg.video.expect("video validated");
    let udpsrc = make("udpsrc")?;
    udpsrc.set_property(
        "caps",
        gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .build(),
    );
    apply_shared_socket(&udpsrc, cfg.video_socket.as_ref(), port);
    let src_pad = static_pad(&udpsrc, "src")?;
    src_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        stats.video_pkts.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    let sink = request_rtpbin_pad(rtpbin, &format!("recv_rtp_sink_{session}"))?;
    pipeline
        .add(&udpsrc)
        .map_err(|e| GstStreamError::Init(format!("add video rtp source: {e}")))?;
    src_pad
        .link(&sink)
        .map_err(|e| GstStreamError::Link(format!("video udpsrc -> rtpbin: {e}")))?;
    let rtcp = attach_rtcp_input(
        pipeline,
        rtpbin,
        session,
        sip.video_rtcp_socket.as_ref(),
        sip.video_rtcp_mux,
    )?;

    let depay = make(names.depay)?;
    let parse = make(names.parse)?;
    let bs = make("capsfilter")?;
    bs.set_property(
        "caps",
        gst::Caps::builder(names.media_type)
            .field("stream-format", "byte-stream")
            .build(),
    );
    Ok(VideoHead {
        source: udpsrc,
        extra_sources: rtcp.into_iter().collect(),
        depay,
        parse,
        bs,
        src_pad,
        direct: false,
    })
}

/// 把 rtpbin 动态 src pad 接到 depay. rtpbin 的 recv_rtp_src 是 sometimes
/// pad, 首包到达才出现, 所以在 pad-added 里同步 state 后 link.
fn link_rtpbin_output(
    rtpbin: &gst::Element,
    routes: &Arc<std::sync::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>>,
) {
    let routes = routes.clone();
    rtpbin.connect_pad_added(move |_bin, pad| {
        let Some((session, pt)) = rtpbin_pad_route(pad.name().as_str()) else {
            warn!(pad = %pad.name(), "rtpbin: unrecognized recv_rtp_src pad");
            return;
        };
        let depay = routes
            .lock()
            .ok()
            .and_then(|m| m.get(&(session, pt)).cloned());
        let Some(depay) = depay else {
            warn!(session, pt, pad = %pad.name(), "rtpbin: no depay for pad");
            return;
        };
        let Some(sink) = depay.static_pad("sink") else {
            warn!(depay = %depay.name(), "rtpbin: depay has no sink pad");
            return;
        };
        if sink.is_linked() {
            warn!(
                session,
                pt, "rtpbin: extra SSRC ignored (sink already linked)"
            );
            return;
        }
        if let Err(e) = pad.link(&sink) {
            warn!(session, pt, error = %e, "rtpbin: link recv_rtp_src -> depay failed");
            return;
        }
        if let Err(e) = depay.sync_state_with_parent() {
            warn!(error = %e, "rtpbin: sync depay state failed");
        }
        info!(session, pt, pad = %pad.name(), "rtpbin: recv pad linked");
    });
}

/// 解析 `recv_rtp_src_<session>_<ssrc>_<pt>`; BUNDLE 时同一 session 按 PT
/// 路由到音频/视频 depay.
fn rtpbin_pad_route(name: &str) -> Option<(u32, u32)> {
    let mut parts = name.split('_');
    if parts.next()? != "recv" || parts.next()? != "rtp" || parts.next()? != "src" {
        return None;
    }
    let session = parts.next()?.parse().ok()?;
    let _ssrc = parts.next()?.parse::<u32>().ok()?;
    let pt = parts.next()?.parse().ok()?;
    Some((session, pt))
}

fn request_rtpbin_pad(rtpbin: &gst::Element, name: &str) -> Result<gst::Pad, GstStreamError> {
    rtpbin
        .request_pad_simple(name)
        .ok_or_else(|| GstStreamError::Link(format!("rtpbin request {name} pad failed")))
}

/// 非 mux: 独立 RTCP udpsrc → recv_rtcp_sink; mux: 请求一个空 appsrc
/// (不发数据) 接 recv_rtcp_sink, 否则 rtpbin 不建立 sync_src 路径, SR 只
/// 更新统计不做 NTP 对齐 (见 docs/av-sync.md 5.7).
fn attach_rtcp_input(
    pipeline: &gst::Pipeline,
    rtpbin: &gst::Element,
    session: u32,
    socket: Option<&crate::SharedUdpSocket>,
    mux: bool,
) -> Result<Option<gst::Element>, GstStreamError> {
    let sink = request_rtpbin_pad(rtpbin, &format!("recv_rtcp_sink_{session}"))?;
    if mux {
        let src = make("appsrc")?;
        src.set_property("format", gst::Format::Time);
        src.set_property("is-live", true);
        src.set_property("caps", gst::Caps::builder("application/x-rtcp").build());
        let pad = static_pad(&src, "src")?;
        pipeline
            .add(&src)
            .map_err(|e| GstStreamError::Init(format!("add empty RTCP source: {e}")))?;
        pad.link(&sink)
            .map_err(|e| GstStreamError::Link(format!("empty RTCP source -> rtpbin: {e}")))?;
        return Ok(Some(src));
    }
    let sock = socket.ok_or_else(|| {
        GstStreamError::InvalidConfig("non-mux SIP receive needs an RTCP socket".into())
    })?;
    let src = make("udpsrc")?;
    src.set_property("caps", gst::Caps::builder("application/x-rtcp").build());
    src.set_property("socket", sock.as_gio());
    src.set_property("close-socket", false);
    let pad = static_pad(&src, "src")?;
    pipeline
        .add(&src)
        .map_err(|e| GstStreamError::Init(format!("add RTCP source: {e}")))?;
    pad.link(&sink)
        .map_err(|e| GstStreamError::Link(format!("RTCP udpsrc -> rtpbin: {e}")))?;
    Ok(Some(src))
}

fn add_video_branch(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    tail: &[&gst::Element],
) -> Result<(), GstStreamError> {
    let mut elems: Vec<&gst::Element> = Vec::new();
    if head.direct {
        elems.push(&head.source);
        elems.extend(head.extra_sources.iter());
    }
    elems.extend([&head.depay, &head.parse, &head.bs]);
    elems.extend_from_slice(tail);
    add_and_sync(pipeline, &elems)
}

fn link_video_chain(
    head: &VideoHead,
    tail: &[&gst::Element],
    what: &str,
) -> Result<(), GstStreamError> {
    let mut elems: Vec<&gst::Element> = if head.direct {
        vec![&head.source, &head.depay, &head.parse, &head.bs]
    } else {
        vec![&head.depay, &head.parse, &head.bs]
    };
    elems.extend_from_slice(tail);
    link_chain(&elems, what)
}

/// 只存盘: 视频头 → queue → mpegtsmux.
fn link_video_record_only(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    mux: &gst::Element,
) -> Result<(), GstStreamError> {
    // mux 前挂 queue 解耦: mux 的消费节奏不能卡住网络收包线程
    let queue = make("queue")?;
    add_video_branch(pipeline, head, &[&queue])?;
    link_video_chain(head, &[&queue], "video recv chain")?;
    link_mux(&queue, mux, "sink_%d")
}

/// 只播放/只看 tap: 视频头直接接播放链.
fn link_video_play_only(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    decode_name: &str,
    tap: Option<&crate::VideoFrameSink>,
    tap_max_width: Option<u32>,
) -> Result<(), GstStreamError> {
    match tap {
        Some(tap) => link_video_tap_chain(pipeline, head, decode_name, tap, tap_max_width),
        None => link_video_sink_chain(pipeline, head, decode_name),
    }
}

fn link_video_tap_chain(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    decode_name: &str,
    tap: &crate::VideoFrameSink,
    tap_max_width: Option<u32>,
) -> Result<(), GstStreamError> {
    let branch = build_video_tap_branch(decode_name, tap, tap_max_width)?;
    let tail: Vec<&gst::Element> = branch.iter().collect();
    add_video_branch(pipeline, head, &tail)?;
    link_video_chain(head, &tail, "video tap chain")
}

fn link_video_sink_chain(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    decode_name: &str,
) -> Result<(), GstStreamError> {
    let decode = make(decode_name)?;
    let convert = make("videoconvert")?;
    let sink = make("autovideosink")?;
    disable_sink_async(&sink);
    let tail: Vec<&gst::Element> = vec![&decode, &convert, &sink];
    add_video_branch(pipeline, head, &tail)?;
    link_video_chain(head, &tail, "video play chain")
}

/// 存盘 + 播放/tap: tee 分叉, 两路都用 leaky queue 防互相反压.
fn link_video_tee(
    pipeline: &gst::Pipeline,
    head: &VideoHead,
    mux: &gst::Element,
    decode_name: &str,
    tap: Option<&crate::VideoFrameSink>,
    tap_max_width: Option<u32>,
) -> Result<(), GstStreamError> {
    let tee = make("tee")?;
    // tee 分支必须用 leaky queue: 任一分支停滞 (比如 mux 或
    // 播放 sink 卡住) 时普通 queue 会填满反压 tee, 把另一条分支
    // 和整条管线一起拖死 (实测: 音频缺失时视频冻结在 ~27 帧)
    let rec_queue = leaky_queue()?;
    let play_queue = leaky_queue()?;
    match tap {
        Some(tap) => {
            let branch = build_video_tap_branch(decode_name, tap, tap_max_width)?;
            let mut tail: Vec<&gst::Element> = vec![&tee, &rec_queue, &play_queue];
            tail.extend(branch.iter());
            add_video_branch(pipeline, head, &tail)?;
            link_video_chain(head, &[&tee], "video recv head")?;
            let mut play_elems: Vec<&gst::Element> = vec![&play_queue];
            play_elems.extend(branch.iter());
            link_chain(&play_elems, "video tap branch")?;
        }
        None => {
            let decode = make(decode_name)?;
            let convert = make("videoconvert")?;
            let sink = make("autovideosink")?;
            disable_sink_async(&sink);
            let tail: Vec<&gst::Element> =
                vec![&tee, &rec_queue, &play_queue, &decode, &convert, &sink];
            add_video_branch(pipeline, head, &tail)?;
            link_video_chain(head, &[&tee], "video recv head")?;
            link_chain(
                &[&play_queue, &decode, &convert, &sink],
                "video play branch",
            )?;
        }
    }
    link_tee_branch(&tee, &rec_queue)?;
    link_tee_branch(&tee, &play_queue)?;
    link_mux(&rec_queue, mux, "sink_%d")
}

/// 音频接收轨: udpsrc → depay → G.711 解码, 之后按出口分: 存盘 (convert
/// → resample → opusenc → queue → mux, TS 不认 G.711 转 opus) / 播放
/// (convert → resample → autoaudiosink) / tee 双全.
/// `socket`: Some 时 udpsrc 复用该 socket (对称 RTP 共享), 忽略 port.
/// 返回 udpsrc 的 src pad (stop 时注入 EOS 用)
fn link_audio_outputs(
    pipeline: &gst::Pipeline,
    mux: Option<&gst::Element>,
    cfg: &RtpRecvConfig,
    head: &AudioHead,
    _names: &AudioCodecNames,
) -> Result<(), GstStreamError> {
    match (mux, cfg.playback) {
        (Some(mux), false) => link_audio_record_only(pipeline, head, mux)?,
        (None, true) => link_audio_play_only(pipeline, head)?,
        (Some(mux), true) => link_audio_tee(pipeline, head, mux)?,
        (None, false) => {
            return Err(GstStreamError::InvalidConfig(
                "audio track with neither record nor playback".into(),
            ));
        }
    }
    info!(
        record = mux.is_some(),
        playback = cfg.playback,
        direct = head.direct,
        "audio receive track linked"
    );
    Ok(())
}

struct AudioCodecNames {
    depay: &'static str,
    decode: &'static str,
}

fn audio_codec_names(codec: AudioCodec) -> Result<AudioCodecNames, GstStreamError> {
    match codec {
        AudioCodec::G711A => Ok(AudioCodecNames {
            depay: "rtppcmadepay",
            decode: "alawdec",
        }),
        AudioCodec::G711U => Ok(AudioCodecNames {
            depay: "rtppcmudepay",
            decode: "mulawdec",
        }),
        other => Err(GstStreamError::InvalidConfig(format!(
            "unsupported audio codec for receive: {other:?}"
        ))),
    }
}

struct AudioHead {
    source: gst::Element,
    extra_sources: Vec<gst::Element>,
    depay: gst::Element,
    decode: gst::Element,
    src_pad: gst::Pad,
    direct: bool,
}

/// 旧直连路径的音频头: udpsrc → depay → decode.
///
/// G.711 的 PT 是静态的 (PCMU=0/PCMA=8), 所以 caps 可以直接从 codec
/// 推导; 录像/监控等不需要 RTCP 同步的路径走这里.
///
/// # Arguments
///
/// * `socket`: 可选共享 UDP socket
/// * `port`: 本端监听端口 (无共享 socket 时使用)
/// * `codec`: 协商出的音频编码
/// * `names`: codec 对应的 depay/decode 元素名
/// * `stats`: 收包统计
///
/// returns: Result<AudioHead, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_audio_head(
    socket: Option<&crate::SharedUdpSocket>,
    port: u16,
    codec: AudioCodec,
    names: &AudioCodecNames,
    stats: Arc<crate::PktStats>,
) -> Result<AudioHead, GstStreamError> {
    let udpsrc = make("udpsrc")?;
    // 静态 pt (PCMU=0/PCMA=8) 和编码名取自 AudioCodec 的协议映射
    let caps = gst::Caps::builder_full()
        .structure(
            gst::Structure::builder("application/x-rtp")
                .field("media", "audio")
                .field("payload", codec.static_pt().unwrap_or(0) as i32)
                .field("clock-rate", 8000i32)
                .field("encoding-name", codec.rtpmap_name())
                .build(),
        )
        .build();
    udpsrc.set_property("caps", &caps);
    apply_shared_socket(&udpsrc, socket, port);

    let depay = make(names.depay)?;
    let decode = make(names.decode)?;
    // 同视频路: probe 装在 udpsrc src pad, 避开 depay 的合包
    let src_pad = static_pad(&udpsrc, "src")?;
    src_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        stats.audio_pkts.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    Ok(AudioHead {
        source: udpsrc,
        extra_sources: Vec::new(),
        depay,
        decode,
        src_pad,
        direct: true,
    })
}

/// rtpbin 接收路径的音频头, 结构同视频: udpsrc → recv_rtp_sink_<session>.
/// rtpbin 接收路径的音频头: udpsrc → recv_rtp_sink_<session>.
///
/// 与视频头相同, depay/decode 由动态 pad 驱动; 音频 session 固定为 0.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `rtpbin`: 共享 rtpbin 元素
/// * `cfg`: 接收器配置
/// * `sip`: SIP rtpbin 选项
/// * `session`: 音频 rtpbin session 编号
/// * `names`: codec 对应的 depay/decode 元素名
/// * `stats`: 收包统计
///
/// returns: Result<AudioHead, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_rtpbin_audio_head(
    pipeline: &gst::Pipeline,
    rtpbin: &gst::Element,
    cfg: &RtpRecvConfig,
    sip: &SipRecvConfig,
    session: u32,
    names: &AudioCodecNames,
    stats: Arc<crate::PktStats>,
) -> Result<AudioHead, GstStreamError> {
    let (port, _) = cfg.audio.expect("audio validated");
    let udpsrc = make("udpsrc")?;
    udpsrc.set_property(
        "caps",
        gst::Caps::builder("application/x-rtp")
            .field("media", "audio")
            .build(),
    );
    apply_shared_socket(&udpsrc, cfg.audio_socket.as_ref(), port);
    let src_pad = static_pad(&udpsrc, "src")?;
    src_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        stats.audio_pkts.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    let sink = request_rtpbin_pad(rtpbin, &format!("recv_rtp_sink_{session}"))?;
    pipeline
        .add(&udpsrc)
        .map_err(|e| GstStreamError::Init(format!("add audio rtp source: {e}")))?;
    src_pad
        .link(&sink)
        .map_err(|e| GstStreamError::Link(format!("audio udpsrc -> rtpbin: {e}")))?;
    let rtcp = attach_rtcp_input(
        pipeline,
        rtpbin,
        session,
        sip.audio_rtcp_socket.as_ref(),
        sip.audio_rtcp_mux,
    )?;

    let depay = make(names.depay)?;
    let decode = make(names.decode)?;
    Ok(AudioHead {
        source: udpsrc,
        extra_sources: rtcp.into_iter().collect(),
        depay,
        decode,
        src_pad,
        direct: false,
    })
}

fn add_audio_branch(
    pipeline: &gst::Pipeline,
    head: &AudioHead,
    tail: &[&gst::Element],
) -> Result<(), GstStreamError> {
    let mut elems: Vec<&gst::Element> = Vec::new();
    if head.direct {
        elems.push(&head.source);
        elems.extend(head.extra_sources.iter());
    }
    elems.extend([&head.depay, &head.decode]);
    elems.extend_from_slice(tail);
    add_and_sync(pipeline, &elems)
}

fn link_audio_chain(
    head: &AudioHead,
    tail: &[&gst::Element],
    what: &str,
) -> Result<(), GstStreamError> {
    let mut elems: Vec<&gst::Element> = if head.direct {
        vec![&head.source, &head.depay, &head.decode]
    } else {
        vec![&head.depay, &head.decode]
    };
    elems.extend_from_slice(tail);
    link_chain(&elems, what)
}

/// 只存盘: audio 头 → convert/resample/opusenc → queue → mpegtsmux.
fn link_audio_record_only(
    pipeline: &gst::Pipeline,
    head: &AudioHead,
    mux: &gst::Element,
) -> Result<(), GstStreamError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let enc = make("opusenc")?;
    // 同视频路: mux 前必须有 queue 解耦
    let queue = make("queue")?;
    let tail: Vec<&gst::Element> = vec![&convert, &resample, &enc, &queue];
    add_audio_branch(pipeline, head, &tail)?;
    link_audio_chain(head, &tail, "audio recv chain")?;
    link_mux(&queue, mux, "sink_%d")
}

fn link_audio_play_only(pipeline: &gst::Pipeline, head: &AudioHead) -> Result<(), GstStreamError> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let sink = make("autoaudiosink")?;
    disable_sink_async(&sink);
    let tail: Vec<&gst::Element> = vec![&convert, &resample, &sink];
    add_audio_branch(pipeline, head, &tail)?;
    link_audio_chain(head, &tail, "audio play chain")
}

/// 存盘 + 播放: tee 分叉, 两路都用 leaky queue 防互相反压.
fn link_audio_tee(
    pipeline: &gst::Pipeline,
    head: &AudioHead,
    mux: &gst::Element,
) -> Result<(), GstStreamError> {
    let tee = make("tee")?;
    // 同视频路: tee 分支必须 leaky queue, 一路停滞不拖垮另一路
    let play_queue = leaky_queue()?;
    let play_convert = make("audioconvert")?;
    let play_resample = make("audioresample")?;
    let sink = make("autoaudiosink")?;
    disable_sink_async(&sink);
    let rec_convert = make("audioconvert")?;
    let rec_resample = make("audioresample")?;
    let enc = make("opusenc")?;
    let rec_queue = leaky_queue()?;
    let tail: Vec<&gst::Element> = vec![
        &tee,
        &play_queue,
        &play_convert,
        &play_resample,
        &sink,
        &rec_convert,
        &rec_resample,
        &enc,
        &rec_queue,
    ];
    add_audio_branch(pipeline, head, &tail)?;
    link_audio_chain(head, &[&tee], "audio recv head")?;
    link_chain(
        &[&play_queue, &play_convert, &play_resample, &sink],
        "audio play branch",
    )?;
    link_chain(
        &[&rec_convert, &rec_resample, &enc, &rec_queue],
        "audio record branch",
    )?;
    link_tee_branch(&tee, &play_queue)?;
    link_tee_branch(&tee, &rec_convert)?;
    link_mux(&rec_queue, mux, "sink_%d")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipcam_core::{AudioRtpCodec, VideoRtpCodec};
    use std::time::Duration;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rtp_recv_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rtp_packet(pt: u8, ssrc: u32, seq: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 12 + payload.len()];
        buf[0] = 0x80;
        buf[1] = pt;
        buf[2..4].copy_from_slice(&seq.to_be_bytes());
        buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
        buf[8..12].copy_from_slice(&ssrc.to_be_bytes());
        buf[12..].copy_from_slice(payload);
        buf
    }

    /// GUI 视频通路: 视频帧经 appsink tap 回调吐 RGBA 裸帧 (不进 autovideosink).
    /// 环回发 H264, tap 必须收到帧; tap_max_width=160 时 videoscale 降采样
    /// (保持宽高比), 宽高必须是 320x240 缩下来的 160x120
    #[test]
    fn video_tap_receives_decoded_frames() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();

        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let dims = std::sync::Arc::new(parking_lot::Mutex::new((0u32, 0u32)));
        let tap: crate::VideoFrameSink = {
            let frames = frames.clone();
            let dims = dims.clone();
            std::sync::Arc::new(parking_lot::Mutex::new(move |f: crate::RawVideoFrame| {
                frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *dims.lock() = (f.width, f.height);
                // data 长度必须够 stride*height (回调内有效)
                assert!(f.data.len() >= f.stride * f.height as usize);
            }))
        };

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: None,
            playback: true, // 音频仍走 autoaudiosink; 视频被 tap 接管
            sip: None,
            video_tap: Some(tap),
            tap_max_width: Some(160),
            video: Some((42130, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: None,
            video_socket: None,
            audio_socket: None,
        })
        .expect("receiver starts");

        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x264enc tune=zerolatency ! rtph264pay ! udpsink host=127.0.0.1 port=42130",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        assert!(
            frames.load(std::sync::atomic::Ordering::Relaxed) > 10,
            "tap got no frames"
        );
        assert_eq!(*dims.lock(), (160, 120));
    }

    /// 旧直连路径的 H265 接收: udpsrc → rtph265depay → h265parse →
    /// avdec_h265, PT 由配置传入而不是写死 96.
    #[test]
    fn video_tap_receives_h265_frames() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("rtph265pay").is_none() {
            return;
        }

        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tap: crate::VideoFrameSink = {
            let frames = frames.clone();
            std::sync::Arc::new(parking_lot::Mutex::new(move |_f: crate::RawVideoFrame| {
                frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }))
        };

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: None,
            playback: false,
            sip: None,
            video_tap: Some(tap),
            tap_max_width: None,
            video: Some((42132, VideoRtpCodec::new(96, VideoCodec::H265, 90_000))),
            audio: None,
            video_socket: None,
            audio_socket: None,
        })
        .expect("H265 receiver starts");

        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x265enc tune=zerolatency ! h265parse ! rtph265pay pt=96 \
             ! udpsink host=127.0.0.1 port=42132",
        )
        .expect("H265 sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(4));

        receiver.stop();
        sender.set_state(gst::State::Null).ok();
        assert!(
            frames.load(std::sync::atomic::Ordering::Relaxed) > 5,
            "H265 tap got no frames"
        );
    }

    /// 端到端: 真发 RTP (本机环回) → 接收器合并成 TS → stop() 注入 EOS
    /// 收尾 (TS 无索引, EOS 只是冲刷; 文件非空且能被 discoverer 认出即可).
    /// gst-launch 测不了这条路径: 它对 udpsrc 注入不了 EOS, 只有
    /// stop() 的 push_event 能走到
    #[test]
    fn receiver_merges_av_into_playable_ts() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();

        let dir = test_dir("record");
        let path = dir.join("out.ts");

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: Some(path.clone()),
            playback: false,
            sip: None,
            video_tap: None,
            tap_max_width: None,
            video: Some((42110, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: Some((42112, AudioRtpCodec::new(0, AudioCodec::G711U, 8_000))),
            video_socket: None,
            audio_socket: None,
        })
        .expect("receiver starts");

        // 本机环回发包: 模拟 SIP 对端
        let sender = gst::parse::launch(
            "audiotestsrc is-live=true ! mulawenc ! rtppcmupay ! udpsink host=127.0.0.1 port=42112 \
             videotestsrc is-live=true ! video/x-raw,framerate=15/1 ! x264enc tune=zerolatency \
             ! rtph264pay ! udpsink host=127.0.0.1 port=42110",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(bytes > 1000, "ts empty ({bytes} bytes)");
    }

    /// SIP 路径: rtpbin 收 RTP + 非 mux RTCP, 视频仍能经 tap 出帧.
    /// 同时覆盖 request-pt-map / 动态 recv_rtp_src 链接 / component 2 RTCP
    /// 空源建立. 音频进 TS 录像 (不碰本机声卡).
    #[test]
    fn sip_rtpbin_receives_video_and_rtcp_non_mux() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("rtpbin").is_none() {
            return;
        }

        let dir = test_dir("sip_rtpbin");
        let path = dir.join("out.ts");
        let video_sock = crate::bind_udp_socket("127.0.0.1".parse().unwrap(), 42210).unwrap();
        let audio_sock = crate::bind_udp_socket("127.0.0.1".parse().unwrap(), 42212).unwrap();
        let video_rtcp = crate::bind_udp_socket("127.0.0.1".parse().unwrap(), 42211).unwrap();
        let audio_rtcp = crate::bind_udp_socket("127.0.0.1".parse().unwrap(), 42213).unwrap();

        let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tap: crate::VideoFrameSink = {
            let frames = frames.clone();
            Arc::new(parking_lot::Mutex::new(move |_f: crate::RawVideoFrame| {
                frames.fetch_add(1, Ordering::Relaxed);
            }))
        };

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: Some(path.clone()),
            playback: false,
            video_tap: Some(tap),
            tap_max_width: None,
            video: Some((42210, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: Some((42212, AudioRtpCodec::new(0, AudioCodec::G711U, 8_000))),
            sip: Some(SipRecvConfig {
                audio_rtcp_socket: Some(audio_rtcp),
                video_rtcp_socket: Some(video_rtcp),
                audio_rtcp_mux: false,
                video_rtcp_mux: false,
                ntp_sync: true,
                latency_ms: 50,
                bundle: false,
            }),
            video_socket: Some(video_sock),
            audio_socket: Some(audio_sock),
        })
        .expect("receiver starts");

        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x264enc tune=zerolatency ! rtph264pay pt=96 ! udpsink host=127.0.0.1 port=42210 \
             audiotestsrc is-live=true ! mulawenc ! rtppcmupay pt=0 ! udpsink host=127.0.0.1 port=42212",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        let counts = receiver.packet_counts();
        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            frames.load(Ordering::Relaxed) > 10,
            "rtpbin tap got no frames"
        );
        assert!(counts.0 > 10 && counts.1 > 10, "packet counts {counts:?}");
        assert!(bytes > 1000, "ts empty ({bytes} bytes)");
    }

    /// SIP 路径: mux 收流 (RTP+RTCP 同一 udpsrc), 只请求空 RTCP 源.
    #[test]
    fn sip_rtpbin_receives_muxed_rtp() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("rtpbin").is_none() {
            return;
        }

        let video_sock = crate::bind_udp_socket("127.0.0.1".parse().unwrap(), 42220).unwrap();
        let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tap: crate::VideoFrameSink = {
            let frames = frames.clone();
            Arc::new(parking_lot::Mutex::new(move |_f: crate::RawVideoFrame| {
                frames.fetch_add(1, Ordering::Relaxed);
            }))
        };
        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: None,
            playback: false,
            video_tap: Some(tap),
            tap_max_width: None,
            video: Some((42220, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: None,
            sip: Some(SipRecvConfig {
                audio_rtcp_socket: None,
                video_rtcp_socket: None,
                audio_rtcp_mux: true,
                video_rtcp_mux: true,
                ntp_sync: true,
                latency_ms: 50,
                bundle: false,
            }),
            video_socket: Some(video_sock),
            audio_socket: None,
        })
        .expect("receiver starts");

        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x264enc tune=zerolatency ! rtph264pay pt=96 ! udpsink host=127.0.0.1 port=42220",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        receiver.stop();
        sender.set_state(gst::State::Null).ok();
        assert!(
            frames.load(Ordering::Relaxed) > 10,
            "rtpbin mux receive got no frames"
        );
    }

    // CI 虚拟机无 PipeWire/ALSA 设备, autoaudiosink 会 SIGSEGV, 跳过
    #[test]
    #[ignore = "requires audio playback device (PipeWire/ALSA)"]
    fn audio_tee_playback_and_record() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();

        let dir = test_dir("tee");
        let path = dir.join("out.ts");

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: Some(path.clone()),
            playback: true,
            sip: None,
            video_tap: None,
            tap_max_width: None,
            video: None,
            audio: Some((42114, AudioRtpCodec::new(0, AudioCodec::G711U, 8_000))),
            video_socket: None,
            audio_socket: None,
        })
        .expect("receiver starts");

        let sender = gst::parse::launch(
            "audiotestsrc is-live=true ! mulawenc ! rtppcmupay ! udpsink host=127.0.0.1 port=42114",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(bytes > 1000, "ts empty ({bytes} bytes)");
    }

    /// 回归: 一路媒体缺失时另一路不能冻结. 配了音视频双路但只发音频,
    /// mux/sink 任一分支停滞时 tee 必须不被拖死 (leaky queue), 音频包数要持续
    /// 增长 (修复前: 普通 queue 1s≈50 包填满 → tee 反压 → 全线冻结)
    // CI 虚拟机无 PipeWire/ALSA 设备, autoaudiosink 会 SIGSEGV, 跳过
    #[test]
    #[ignore = "requires audio playback device (PipeWire/ALSA)"]
    fn missing_track_does_not_freeze_other() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();

        let dir = test_dir("freeze");
        let path = dir.join("out.ts");

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: Some(path.clone()),
            playback: true,
            sip: None,
            video_tap: None,
            tap_max_width: None,
            video: Some((42120, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: Some((42122, AudioRtpCodec::new(0, AudioCodec::G711U, 8_000))),
            video_socket: None,
            audio_socket: None,
        })
        .expect("receiver starts");

        // 只发音频, 视频路永远静默 (复现门口机只出音频的通话场景).
        // samplesperbuffer=160 = 20ms @ 8kHz, 让 rtppcmupay 按 50 pkt/s 发包
        let sender = gst::parse::launch(
            "audiotestsrc is-live=true samplesperbuffer=160 ! mulawenc ! rtppcmupay ! udpsink host=127.0.0.1 port=42122",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        let (_video, audio) = receiver.packet_counts();
        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);

        // ptime=20ms → ~50 包/s, 3s 应 ~150; 冻结时卡死在 ~50
        assert!(audio > 100, "audio track froze at {audio} packets");
        // 视频静默不影响纯音频 TS 落盘 (mpegtsmux 不等死 pad)
        assert!(bytes > 1000, "audio-only ts not written ({bytes} bytes)");
    }

    /// 回归 (实机故障): 音频全是垃圾包/完全静默时, 视频必须照常录像.
    /// 故障链: mp4mux 等齐所有 pad 才输出, 音频 pad 无数据 → 录像 0 字节
    /// + 管线卡死黑屏. 换 mpegtsmux (流式, 不等死 pad) 后不再有这个约束
    // CI 虚拟机无 PipeWire/ALSA 设备, autoaudiosink 会 SIGSEGV, 跳过
    #[test]
    #[ignore = "requires audio playback device (PipeWire/ALSA)"]
    fn video_record_survives_dead_audio() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();

        let dir = test_dir("dead_audio");
        let path = dir.join("out.ts");

        let receiver = start_rtp_receiver(RtpRecvConfig {
            path: Some(path.clone()),
            playback: true,
            sip: None,
            video_tap: None,
            tap_max_width: None,
            video: Some((42124, VideoRtpCodec::new(96, VideoCodec::H264, 90_000))),
            audio: Some((42126, AudioRtpCodec::new(0, AudioCodec::G711U, 8_000))),
            video_socket: None,
            audio_socket: None,
        })
        .expect("receiver starts");

        // 只发视频, 音频路一个包都不发 (比垃圾包更极端)
        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,framerate=15/1 ! x264enc tune=zerolatency \
             ! rtph264pay ! udpsink host=127.0.0.1 port=42124",
        )
        .expect("sender pipeline parses")
        .downcast::<gst::Pipeline>()
        .expect("sender is a pipeline");
        sender.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(3));

        let (video, _audio) = receiver.packet_counts();
        receiver.stop();
        sender.set_state(gst::State::Null).ok();

        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(video > 30, "video track not receiving ({video} packets)");
        assert!(bytes > 1000, "video-only ts not written ({bytes} bytes)");
    }

    /// BUNDLE 形态的单 session 双 PT: 音频 48k/PT 111 与视频 90k/PT 96
    /// 走同一个 `rtpbin.recv_rtp_sink_0`; `request-pt-map` 必须按 PT 返回
    /// 正确的 clock-rate, 并创建两个 `recv_rtp_src` 输出.
    #[test]
    fn rtpbin_single_session_handles_audio_video_pt() {
        use gstreamer_app as gst_app;

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("rtpbin").is_none() {
            return;
        }

        let pipeline = gst::Pipeline::new();
        let src = gst_app::AppSrc::builder()
            .caps(&gst::Caps::builder("application/x-rtp").build())
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let rtpbin = gst::ElementFactory::make("rtpbin").build().unwrap();
        rtpbin.set_property("latency", 20u32);
        let video_sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(16)
            .build();
        let audio_sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(16)
            .build();

        let video_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let audio_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let video_count = video_count.clone();
            video_sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |_sink| {
                        video_count.fetch_add(1, Ordering::Relaxed);
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }
        {
            let audio_count = audio_count.clone();
            audio_sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |_sink| {
                        audio_count.fetch_add(1, Ordering::Relaxed);
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }

        let pt_seen = Arc::new(parking_lot::Mutex::new(Vec::<u32>::new()));
        let pt_seen_cb = pt_seen.clone();
        rtpbin.connect("request-pt-map", false, move |values| {
            let pt = values[2].get::<u32>().ok()?;
            pt_seen_cb.lock().push(pt);
            let caps = match pt {
                96 => gst::Caps::builder("application/x-rtp")
                    .field("media", "video")
                    .field("clock-rate", 90_000i32)
                    .field("encoding-name", "H264")
                    .field("payload", 96i32)
                    .build(),
                111 => gst::Caps::builder("application/x-rtp")
                    .field("media", "audio")
                    .field("clock-rate", 48_000i32)
                    .field("encoding-name", "OPUS")
                    .field("payload", 111i32)
                    .build(),
                _ => return None,
            };
            Some(caps.to_value())
        });

        let video_sink_cb = video_sink.clone();
        let audio_sink_cb = audio_sink.clone();
        rtpbin.connect_pad_added(move |_bin, pad| {
            let name = pad.name();
            let sink: &gst::Element = if name.ends_with("_96") {
                video_sink_cb.upcast_ref()
            } else if name.ends_with("_111") {
                audio_sink_cb.upcast_ref()
            } else {
                return;
            };
            let sink_pad = sink.static_pad("sink").unwrap();
            let _ = pad.link(&sink_pad);
        });

        let src_el = src.clone().upcast::<gst::Element>();
        let video_el = video_sink.clone().upcast::<gst::Element>();
        let audio_el = audio_sink.clone().upcast::<gst::Element>();
        pipeline
            .add_many([&src_el, &rtpbin, &video_el, &audio_el])
            .unwrap();
        let sink_pad = rtpbin.request_pad_simple("recv_rtp_sink_0").unwrap();
        src.static_pad("src").unwrap().link(&sink_pad).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        for i in 0..20u16 {
            let pts = gst::ClockTime::from_mseconds(u64::from(i) * 20);
            let mut video =
                gst::Buffer::from_slice(rtp_packet(96, 0x1111_1111, i, 9_000 * u32::from(i), b"v"));
            video.get_mut().unwrap().set_pts(pts);
            src.push_buffer(video).unwrap();
            let mut audio =
                gst::Buffer::from_slice(rtp_packet(111, 0x2222_2222, i, 960 * u32::from(i), b"a"));
            audio.get_mut().unwrap().set_pts(pts);
            src.push_buffer(audio).unwrap();
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let video = video_count.load(Ordering::Relaxed);
            let audio = audio_count.load(Ordering::Relaxed);
            if video > 0 && audio > 0 {
                break;
            }
            if std::time::Instant::now() >= deadline {
                pipeline.set_state(gst::State::Null).ok();
                panic!("rtpbin did not output both PTs: video={video}, audio={audio}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let video = video_count.load(Ordering::Relaxed);
        let audio = audio_count.load(Ordering::Relaxed);
        let seen = pt_seen.lock().clone();
        pipeline.set_state(gst::State::Null).ok();

        assert!(video > 0, "video PT not delivered");
        assert!(audio > 0, "audio PT not delivered");
        assert!(seen.contains(&96), "request-pt-map missing PT 96: {seen:?}");
        assert!(
            seen.contains(&111),
            "request-pt-map missing PT 111: {seen:?}"
        );
    }

    /// 主动发 PLI 的 spike 起点. 0.9 结论: `rtph264depay request-keyframe`
    /// 发的事件不带 ssrc/payload, `rtpsession` 不会自动发 PLI; 即使补字段
    /// 并推到 `recv_rtp_src` peer, 还需要源 RTCP 地址. 保留为 Phase D
    /// 显式桥接的回归起点, 目前 ignore.
    #[ignore = "0.9: request-keyframe alone does not emit PLI; explicit bridge pending"]
    #[test]
    fn rtpbin_sends_pli_on_loss() {
        use gstreamer_app as gst_app;

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        for element in ["rtpbin", "rtph264depay"] {
            if gst::ElementFactory::find(element).is_none() {
                return;
            }
        }

        let pipeline = gst::Pipeline::new();
        let src = gst_app::AppSrc::builder()
            .caps(&gst::Caps::builder("application/x-rtp").build())
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let rtpbin = gst::ElementFactory::make("rtpbin").build().unwrap();
        rtpbin.set_property("latency", 50u32);
        rtpbin.set_property("do-lost", true);
        let depay = gst::ElementFactory::make("rtph264depay").build().unwrap();
        depay.set_property("request-keyframe", true);
        depay.set_property("wait-for-keyframe", true);
        let depay_sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        let rtcp_sink = gst_app::AppSink::builder().sync(false).build();

        let pli_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let pli_seen = pli_seen.clone();
            rtcp_sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                        let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                        let data = map.as_slice();
                        // RTCP 可能是 compound: 跳过前面的 RR/SDES, 找 PT=206
                        // 且 FMT=1 的 PSFB PLI.
                        let mut offset = 0usize;
                        while offset + 4 <= data.len() {
                            let pt = data[offset + 1];
                            let words =
                                u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
                            if pt == 206 && (data[offset] & 0x1f) == 1 {
                                pli_seen.store(true, Ordering::Relaxed);
                            }
                            offset += (words + 1) * 4;
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }

        rtpbin.connect("request-pt-map", false, |values| {
            let pt = values[2].get::<u32>().ok()?;
            if pt != 96 {
                return None;
            }
            let caps = gst::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("clock-rate", 90_000i32)
                .field("encoding-name", "H264")
                .field("payload", 96i32)
                .field("rtcp-fb-nack-pli", true)
                .build();
            Some(caps.to_value())
        });

        let depay_cb = depay.clone();
        rtpbin.connect_pad_added(move |_bin, pad| {
            if !pad.name().contains("recv_rtp_src") {
                return;
            }
            let sink = depay_cb.static_pad("sink").unwrap();
            let _ = pad.link(&sink);
        });
        let src_el = src.clone().upcast::<gst::Element>();
        let depay_el = depay.clone().upcast::<gst::Element>();
        let depay_sink_el = depay_sink.clone().upcast::<gst::Element>();
        let rtcp_sink_el = rtcp_sink.clone().upcast::<gst::Element>();
        pipeline
            .add_many([&src_el, &rtpbin, &depay_el, &depay_sink_el, &rtcp_sink_el])
            .unwrap();
        let rtp_sink = rtpbin.request_pad_simple("recv_rtp_sink_0").unwrap();
        src.static_pad("src").unwrap().link(&rtp_sink).unwrap();

        // rtph264depay 的 request-keyframe 只发不带 ssrc/payload 的
        // GstForceKeyUnit; rtpsession 需要这两个字段才会转 PLI. 先从
        // rtpbin 拿到内部 rtpsession 的 recv_rtp_src, 桥接时直接推到
        // 它的 peer (rtpptdemux.sink), 避免事件在 rtpbin 下游路径丢失.
        let session = rtpbin
            .emit_by_name::<Option<gst::Element>>("get-session", &[&0u32])
            .expect("rtpbin session exists");
        let session_src = session.static_pad("recv_rtp_src").unwrap();
        let session_peer = session_src.peer().expect("rtpsession downstream peer");
        tracing::info!(
            "bridge: session_src={} peer={} linked={}",
            session_src.name(),
            session_peer.name(),
            session_peer.is_linked()
        );
        session_src.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_pad, info| {
            if let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() {
                tracing::info!(
                    "bridge: session_src sees {:?} {:?}",
                    event.type_(),
                    event.structure().map(|s| s.name().to_string())
                );
            }
            gst::PadProbeReturn::Ok
        });
        let depay_sink_pad = depay.static_pad("sink").unwrap();
        depay_sink_pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_pad, info| {
            let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() else {
                return gst::PadProbeReturn::Ok;
            };
            if event.type_() != gst::EventType::CustomUpstream {
                return gst::PadProbeReturn::Ok;
            }
            let Some(structure) = event.structure() else {
                return gst::PadProbeReturn::Ok;
            };
            if structure.name() != "GstForceKeyUnit" || structure.has_field("ssrc") {
                return gst::PadProbeReturn::Ok;
            }
            tracing::info!("bridge: got GstForceKeyUnit, adding ssrc/payload");
            let mut structure = structure.to_owned();
            structure.set("ssrc", 0x1234_5678u32);
            structure.set("payload", 96u32);
            let pushed = session_peer.push_event(gst::event::CustomUpstream::new(structure));
            tracing::info!("bridge: pushed augmented event to session peer: {pushed}");
            gst::PadProbeReturn::Handled
        });

        let rtcp_src = rtpbin.request_pad_simple("send_rtcp_src_0").unwrap();
        rtcp_src
            .link(&rtcp_sink.static_pad("sink").unwrap())
            .unwrap();
        gst::Element::link_many([&depay_el, &depay_sink_el]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        // Sequence gap at 3: jitterbuffer do-lost → depayloader request-keyframe.
        let payloads: &[&[u8]] = &[
            &[0x65, 0x88, 0x84, 0x00],
            &[0x41, 0x9a, 0x02],
            &[0x41, 0x9a, 0x03],
            &[0x41, 0x9a, 0x04],
            &[0x41, 0x9a, 0x05],
            &[0x41, 0x9a, 0x06],
        ];
        for (i, payload) in payloads.iter().enumerate() {
            let seq = if i >= 2 {
                (i + 2) as u16
            } else {
                (i + 1) as u16
            };
            let ts = 9_000 * i as u32;
            let mut buf = gst::Buffer::from_slice(rtp_packet(96, 0x1234_5678, seq, ts, payload));
            buf.get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(i as u64 * 33));
            src.push_buffer(buf).unwrap();
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while !pli_seen.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let sent = pli_seen.load(Ordering::Relaxed);
        pipeline.set_state(gst::State::Null).ok();
        assert!(sent, "rtpbin did not send PLI after packet loss");
    }
}
