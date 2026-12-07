//! ICE 通话媒体管线: 复用 SIP 发送链的编码配置, 收发端点从 udpsink/udpsrc
//! 换成 nicesink/nicesrc. 每路媒体一个独立 IceAgent (单 stream, component 1).
//!
//! 链形 (分支按配置裁剪, 无消费者不建):
//!   视频发: 源 → [解码] → 源支路(queue → videoconvert → videoscale →
//!           capsfilter(I420 方像素) → H264/H265 编码器) → rtph26xpay
//!           (pt=协商值) → rtpbin.send_rtp_sink → funnel → nicesink(1)
//!   视频收: nicesrc(1) → rtpbin.recv_rtp_sink → recv_rtp_src →
//!           rtph264depay/rtph265depay → h264parse/h265parse →
//!           avdec_h264/avdec_h265 → videoconvert → appsink(RGBA tap)
//!   音频发: 音频源(Mic/File/Rtsp) → 源支路(queue → audioconvert →
//!           audioresample) → capsfilter(48kHz/stereo) → opusenc →
//!           rtpopuspay(pt=协商值) → rtpbin.send_rtp_sink → funnel →
//!           nicesink(1)
//!   音频收: nicesrc(1) → rtpbin.recv_rtp_sink → recv_rtp_src →
//!           rtpopusdepay → opusdec → audioconvert → audioresample →
//!           tee → [alsasink/autoaudiosink] 与/或 [S16LE appsink tap]
//!
//! 上下文模型 (Task 3 实测结论): 本版 libnice 的 attach_recv 会把
//! component 的全部 socket I/O (含 conncheck 回包) 路由到传入的
//! GMainContext, 传 NULL 则落进程默认 ctx (无人迭代 = 永久 stall).
//! nicesink/nicesrc 内部各自建私有 GMainContext + 迭代线程, 并以该 ctx
//! attach — 元件启动后 component I/O 由它们的线程驱动, 与 IceAgent 自己
//! 的 glib 线程互不依赖. 同号 component 的 nicesink + nicesrc 共存是
//! 生产形态 (视频收发都在 component 1), 数据面环回测试覆盖该形态.
//!
//! 生命周期: `agent` 是 GObject 属性, 元件 set 时 add ref, 对象本体不会
//! 悬垂; 但 agent 的运行时关停 (Task 6 teardown) 以 IceAgent 存活为前提,
//! 顺序纪律不变 — 调用方 MUST 先 stop/drop IceMediaHandle, 再关闭
//! IceAgent.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::{self as gst};
use gstreamer_app as gst_app;
use gstreamer_rtp as gst_rtp;
use gstreamer_rtp::prelude::{RTPBasePayloadExt as _, RTPHeaderExtensionExt as _};
use gstreamer_video as gst_video;
use tracing::info;

use crate::rtp_send::{
    TrackKind, TrackSource, audio_source_branch, camera_src_name, file_uri, mic_src_name,
    plug_device_source, plug_uri_source, video_send_payloader_name, video_source_branch,
};
use crate::{
    AudioChunkSink, GstStreamError, RawAudioChunk, RawTaps, RawVideoFrame, VideoFrameSink,
    gstutil::{add_and_sync, disable_sink_async, leaky_queue, link_chain, make, static_pad},
};
use ipcam_core::{AudioCodec, AudioRtpCodec, VideoCodec, VideoRtpCodec};
use ipcam_ice::IceAgent;

/// component 号: 每路媒体独立 agent, 单 stream 固定 component 1 (音视频共用).
const COMP: u32 = 1;

/// RFC 8843 的 MID 扩展 URI; 与 ipcam-sip 的 SDP 常量保持一致.
const SDES_MID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";

/// 音频接收方式: 板子扬声器 / 仅 tap (开发机无 ALSA).
#[derive(Debug, Clone)]
pub enum AudioRecv {
    Disabled,
    Alsa(String),
    /// 平台默认音频输出 (Windows wasapi / macOS coreaudio / Linux pulse/alsa).
    Auto,
    TapOnly,
}

/// ICE 媒体链使用的 RTP 编码/PT (SDP 协商产物).
///
/// 动态段 (96-127) 同一个 pt 在不同对端可以是不同编码, 所以不能把
/// `pt` 单独当编码用. `RtpCodec` 把编码身份和 pt 绑在一起; 普通 RTP
/// 发送/接收也使用同一个类型.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IceCodecs {
    pub audio: AudioRtpCodec,
    pub video: Option<VideoRtpCodec>,
}

/// BUNDLE 用的 RTP MID 扩展参数.
///
/// `id` 必须和 answer 的 `a=extmap:<id>` 一致, `mid` 是该 m-line 的
/// `a=mid` 值. 每个 RTP 包都要带这个扩展, 对端才能在共享 5-tuple 上
/// 把包分回正确的媒体路.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpMid {
    pub id: u32,
    pub mid: String,
}

/// ICE 媒体会话配置.
pub struct IceMediaConfig<'a> {
    /// video 专用 ICE agent (标准 SDP: 每路媒体一个 stream/component 1).
    pub video_agent: Option<&'a IceAgent>,
    /// audio 专用 ICE agent (同上).
    pub audio_agent: Option<&'a IceAgent>,
    /// 发送视频源; None = 只收不放视频 (调试时常见).
    pub video_src: Option<TrackSource>,
    /// 发送音频源; None = 只收不放音频.
    /// 支持 Mic / File / Rtsp; LocalCamera 不是合法音频源.
    pub audio_src: Option<TrackSource>,
    /// 音频接收方式.
    pub audio_recv: AudioRecv,
    /// 发送用的 RTP payload type (按 SDP 协商结果).
    pub codecs: IceCodecs,
    /// 发送限宽, 0 = 不限 (转 Option 传给源支路, 与 RtpDest 语义一致).
    pub max_width: u32,
    /// 音频是否 rtcp-mux: true 时 RTCP 在 component 1, 不建 nicesrc(2);
    /// false 时 component 2 需要独立的 nicesrc(2) 驱动连通/收 RTCP.
    pub audio_rtcp_mux: bool,
    /// 视频同上.
    pub video_rtcp_mux: bool,
    /// true = 音视频共用一个 ICE agent/5-tuple 和 rtpbin session 0
    /// (真 BUNDLE). false = 每路独立 session 0/1.
    pub bundle: bool,
    /// BUNDLE 时音频 m-line 的 MID 扩展; None = 非 BUNDLE, 不写扩展头.
    pub audio_mid: Option<RtpMid>,
    /// BUNDLE 时视频 m-line 的 MID 扩展; None = 非 BUNDLE/无视频.
    pub video_mid: Option<RtpMid>,
    /// 收端帧回调 (video=RGBA 帧, audio=S16LE 块), 与 ingest tap 同语义;
    /// 视频收分支路仅在 video tap 存在时建 (无消费者不建, 同 ingest 纪律).
    pub taps: RawTaps,
}

/// 存活中的 ICE 媒体会话.
pub struct IceMediaHandle {
    pipeline: gst::Pipeline,
    bytes: Arc<AtomicBytes>,
}

#[derive(Default)]
struct AtomicBytes {
    tx: AtomicU64,
    rx: AtomicU64,
}

impl IceMediaHandle {
    /// 停止会话 (pipeline 置 Null; agent 由调用方之后关闭, 顺序见模块注释).
    pub fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        // 等 Null 切换完成再让调用方关 agent: nicesink/nicesrc 还在流线程
        // 里引用 agent 时关闭会造成 use-after-free. 超时也继续收尾.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(1));
    }

    /// (发送字节, 接收字节) 快照, 供 UI 状态行.
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.bytes.tx.load(Ordering::Relaxed),
            self.bytes.rx.load(Ordering::Relaxed),
        )
    }
}

impl Drop for IceMediaHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 裸指针的 Send+Sync 搬运容器: 只负责把 NiceAgent 指针带过 pad-added
/// 回调的 'static 边界, 不附带解引用语义.
#[derive(Clone, Copy)]
struct AgentPtr(*mut c_void);

// SAFETY: 容器本身不碰指向的数据; 指针只在 gst 流线程经 nice_agent_send /
// attach_recv 触达, agent 本体由 IceAgent 持有并保证活到元件停用之后
// (模块注释的顺序纪律).
unsafe impl Send for AgentPtr {}
unsafe impl Sync for AgentPtr {}

/// 构建并启动 ICE 媒体管线.
///
/// 收发分支按配置裁剪: 视频收建不建看 video tap, 音频收看 audio_recv +
/// audio tap, 至少一个分支都没有则报 InvalidConfig. 媒体元件启动即
/// attach_recv 接管 component I/O, 与 agent 的连通状态机在同一批 ctx 上
/// 推进; 对端 ICE 参数喂入 (add_remote) 后才会真正收发数据.
///
/// # Arguments
///
/// * `cfg`: 媒体配置; 用到的 `video_agent`/`audio_agent` 必须已
///   gathering 完成并喂入对端 ICE 参数.
///
/// returns: Result<IceMediaHandle, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
pub fn start_ice_media(cfg: &IceMediaConfig<'_>) -> Result<IceMediaHandle, GstStreamError> {
    crate::ensure_init_internal()?;
    let agents = IceAgents::from_config(cfg);
    validate_ice_config(cfg, agents)?;

    let pipeline = gst::Pipeline::new();
    let bytes = Arc::new(AtomicBytes::default());
    let rtpbin = build_rtpbin(cfg)?;
    pipeline
        .add(&rtpbin)
        .map_err(|e| GstStreamError::Init(format!("add ICE rtpbin: {e}")))?;
    let video_session = if cfg.bundle { 0 } else { 1 };
    let bundle_agent = agents.video.or(agents.audio);
    let recv_routes = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::<
        (u32, u32),
        gst::Element,
    >::new()));
    let send_channels = Arc::new(parking_lot::Mutex::new(std::collections::HashMap::<
        u32,
        SendChannel,
    >::new()));

    // 收发共用一个 rtpbin session: 收端 SR 驱动 NTP/PTS, 对端 PLI 经同一
    // session 的 send 侧向上游发 GstForceKeyUnit 到 x264enc.
    if cfg.bundle {
        // 真 BUNDLE: 一个 5-tuple/一个 session, 音频视频按 PT 路由.
        if (video_wanted(cfg) || audio_wanted(cfg))
            && let Some(agent) = bundle_agent
        {
            build_receive_input(
                &pipeline,
                &rtpbin,
                agent,
                0,
                cfg.audio_rtcp_mux && cfg.video_rtcp_mux,
                &bytes,
                "bundle",
            )?;
        }
    } else {
        if video_wanted(cfg) {
            build_receive_input(
                &pipeline,
                &rtpbin,
                agents.video.expect("video agent validated"),
                video_session,
                cfg.video_rtcp_mux,
                &bytes,
                "video",
            )?;
        }
        if audio_wanted(cfg) {
            build_receive_input(
                &pipeline,
                &rtpbin,
                agents.audio.expect("audio agent validated"),
                0,
                cfg.audio_rtcp_mux,
                &bytes,
                "audio",
            )?;
        }
    }
    if let Some(tap) = &cfg.taps.video {
        let video = cfg.codecs.video.expect("video codec validated");
        build_video_recv_chain(
            &pipeline,
            tap.clone(),
            &recv_routes,
            video_session,
            video.pt,
            video.codec,
        )?;
    }
    if audio_recv_wanted(cfg) {
        build_audio_recv_chain(
            &pipeline,
            cfg,
            &recv_routes,
            0,
            cfg.codecs.audio.pt,
            cfg.codecs.audio.codec,
        )?;
    }
    if cfg.bundle {
        if (cfg.video_src.is_some() || cfg.audio_src.is_some())
            && let Some(agent) = bundle_agent
        {
            let output = build_send_channel(
                &pipeline,
                &rtpbin,
                0,
                agent,
                cfg.audio_rtcp_mux && cfg.video_rtcp_mux,
                true,
                &bytes,
                "bundle",
            )?;
            send_channels.lock().insert(0, output);
        }
    } else {
        if cfg.video_src.is_some() {
            let output = build_send_channel(
                &pipeline,
                &rtpbin,
                video_session,
                agents.video.expect("video agent validated"),
                cfg.video_rtcp_mux,
                false,
                &bytes,
                "video",
            )?;
            send_channels.lock().insert(video_session, output);
        }
        if cfg.audio_src.is_some() {
            let output = build_send_channel(
                &pipeline,
                &rtpbin,
                0,
                agents.audio.expect("audio agent validated"),
                cfg.audio_rtcp_mux,
                false,
                &bytes,
                "audio",
            )?;
            send_channels.lock().insert(0, output);
        }
    }
    connect_rtpbin_pads(&rtpbin, recv_routes, send_channels.clone());

    build_video_send_branch(&pipeline, cfg, send_channels.clone())?;
    build_audio_send_branch(&pipeline, cfg, send_channels)?;
    set_ice_pipeline_playing(&pipeline)?;

    info!(
        video_tx = cfg.video_src.is_some(),
        audio_tx = cfg.audio_src.is_some(),
        audio_rx = audio_recv_wanted(cfg),
        video_tap = cfg.taps.video.is_some(),
        bundle = cfg.bundle,
        "ice media started"
    );
    Ok(IceMediaHandle { pipeline, bytes })
}

/// 建 ICE 媒体用的 rtpbin, 并安装 PT→caps 映射.
///
/// rtpbin 需要 clock-rate 才能把 RTP 时间戳换算成 PTS; 这里按协商结果
/// 为 Opus 48k/2, H264/H265 90k 注册映射, 避免媒体层写死 96/111.
///
/// # Arguments
///
/// * `cfg`: ICE 媒体配置, 提供 codec/PT/bundle 语义
///
/// returns: Result<gst::Element, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_rtpbin(cfg: &IceMediaConfig<'_>) -> Result<gst::Element, GstStreamError> {
    let rtpbin = make("rtpbin")?;
    rtpbin.set_property("ntp-sync", true);
    rtpbin.set_property("latency", 200u32);
    let mut maps: std::collections::HashMap<(u32, u32), gst::Caps> =
        std::collections::HashMap::new();
    let video_session = if cfg.bundle { 0 } else { 1 };
    if audio_wanted(cfg) {
        let audio = cfg.codecs.audio;
        maps.insert(
            (0, audio.pt as u32),
            rtp_caps(
                "audio",
                audio.pt,
                audio.clock_rate,
                audio.codec.rtpmap_name(),
                Some(2),
            ),
        );
    }
    if let Some(video) = cfg.codecs.video.filter(|_| video_wanted(cfg)) {
        maps.insert(
            (video_session, video.pt as u32),
            rtp_caps(
                "video",
                video.pt,
                video.clock_rate,
                video_encoding_name(video.codec)?,
                None,
            ),
        );
    }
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

/// 一路媒体的接收输入: nicesrc(1) → recv_rtp_sink; RTCP 按 mux 走同
/// component 的混流, 或 component 2 → recv_rtcp_sink.
///
/// 非 mux 的 RTCP 接收同时驱动 component 2 的 conncheck, 发送侧才能选中
/// 路径; mux 时额外挂一个空 RTCP 源, 让 rtpbin 建立 sync_src/NTP 路径.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `rtpbin`: 共享 rtpbin 元素
/// * `agent`: 该路媒体的 ICE agent
/// * `session`: rtpbin session 编号
/// * `rtcp_mux`: 对端是否 RTCP mux
/// * `bytes`: 收包字节计数器
/// * `what`: 日志标签 (audio/video/bundle)
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_receive_input(
    pipeline: &gst::Pipeline,
    rtpbin: &gst::Element,
    agent: AgentPtr,
    session: u32,
    rtcp_mux: bool,
    bytes: &Arc<AtomicBytes>,
    what: &str,
) -> Result<(), GstStreamError> {
    let rtp = make_nice_element("nicesrc", agent, COMP)?;
    install_byte_probe(&static_pad(&rtp, "src")?, bytes, false);
    pipeline
        .add(&rtp)
        .map_err(|e| GstStreamError::Init(format!("add {what} RTP recv: {e}")))?;
    let sink = request_rtpbin_pad(rtpbin, &format!("recv_rtp_sink_{session}"))?;
    static_pad(&rtp, "src")?
        .link(&sink)
        .map_err(|e| GstStreamError::Link(format!("{what} nicesrc -> rtpbin: {e}")))?;

    let rtcp_sink = request_rtpbin_pad(rtpbin, &format!("recv_rtcp_sink_{session}"))?;
    if rtcp_mux {
        // mux: RTCP 从 nicesrc(1) 混流里被 rtpsession 分出来; 这里只
        // 请求空源建立 sync_src 路径, 不发数据.
        let empty = make("appsrc")?;
        empty.set_property("format", gst::Format::Time);
        empty.set_property("is-live", true);
        empty.set_property("caps", gst::Caps::builder("application/x-rtcp").build());
        pipeline
            .add(&empty)
            .map_err(|e| GstStreamError::Init(format!("add {what} empty RTCP: {e}")))?;
        static_pad(&empty, "src")?
            .link(&rtcp_sink)
            .map_err(|e| GstStreamError::Link(format!("{what} empty RTCP -> rtpbin: {e}")))?;
    } else {
        let rtcp = make_nice_element("nicesrc", agent, 2)?;
        install_byte_probe(&static_pad(&rtcp, "src")?, bytes, false);
        pipeline
            .add(&rtcp)
            .map_err(|e| GstStreamError::Init(format!("add {what} RTCP recv: {e}")))?;
        static_pad(&rtcp, "src")?
            .link(&rtcp_sink)
            .map_err(|e| GstStreamError::Link(format!("{what} nicesrc(2) -> rtpbin: {e}")))?;
    }
    Ok(())
}

#[derive(Clone)]
enum SendRtpInput {
    /// 非 BUNDLE: payloader 直接接 rtpbin.send_rtp_sink_N.
    Pad(gst::Pad),
    /// 真 BUNDLE: 多路 RTP 先进 rtpfunnel, 再共用 send_rtp_sink_0.
    Funnel(gst::Element),
}

#[derive(Clone)]
struct SendChannel {
    /// payloader 接进来的 send_rtp_sink 请求 pad (非 BUNDLE) 或
    /// rtpfunnel (BUNDLE).
    rtp_input: SendRtpInput,
    /// send_rtp_src + (mux 时) send_rtcp_src 汇合后进 nicesink(1).
    funnel: gst::Element,
}

/// 一路媒体的发送输出: rtpbin send session + 通用 funnel.
///
/// mux 时 RTP/RTCP 都进 component 1; 非 mux 时 RTCP 单独走 nicesink(2).
/// BUNDLE 时先建 rtpfunnel 合多路 RTP, 再进同一个 send_rtp_sink_0.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `rtpbin`: 共享 rtpbin 元素
/// * `session`: rtpbin send session 编号
/// * `agent`: 该路媒体的 ICE agent
/// * `rtcp_mux`: 对端是否 RTCP mux
/// * `bundle`: true = 多路 RTP 先经 rtpfunnel 合流
/// * `bytes`: 发送字节计数器
/// * `what`: 日志标签 (audio/video/bundle)
///
/// returns: Result<SendChannel, GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
// reason: rtpbin/funnel/nicesink/计数器本来就是同一条链的装配参数.
#[allow(clippy::too_many_arguments)]
fn build_send_channel(
    pipeline: &gst::Pipeline,
    rtpbin: &gst::Element,
    session: u32,
    agent: AgentPtr,
    rtcp_mux: bool,
    bundle: bool,
    bytes: &Arc<AtomicBytes>,
    what: &str,
) -> Result<SendChannel, GstStreamError> {
    let rtp_sink = request_rtpbin_pad(rtpbin, &format!("send_rtp_sink_{session}"))?;
    let funnel = make("funnel")?;
    let sink = make_nice_sink(agent, COMP)?;
    install_byte_probe(&static_pad(&sink, "sink")?, bytes, true);
    add_and_sync(pipeline, &[&funnel, &sink])?;
    link_chain(&[&funnel, &sink], &format!("{what} RTP funnel"))?;

    let rtp_input = if bundle {
        let rtp_funnel = make("rtpfunnel")?;
        pipeline
            .add(&rtp_funnel)
            .map_err(|e| GstStreamError::Init(format!("add {what} rtpfunnel: {e}")))?;
        static_pad(&rtp_funnel, "src")?
            .link(&rtp_sink)
            .map_err(|e| GstStreamError::Link(format!("{what} rtpfunnel -> rtpbin: {e}")))?;
        rtp_funnel
            .sync_state_with_parent()
            .map_err(|e| GstStreamError::Link(format!("sync {what} rtpfunnel: {e}")))?;
        SendRtpInput::Funnel(rtp_funnel)
    } else {
        SendRtpInput::Pad(rtp_sink)
    };

    let rtcp_src = request_rtpbin_pad(rtpbin, &format!("send_rtcp_src_{session}"))?;
    if rtcp_mux {
        let pad = funnel
            .request_pad_simple("sink_%u")
            .ok_or_else(|| GstStreamError::Link("funnel request sink pad failed".into()))?;
        rtcp_src
            .link(&pad)
            .map_err(|e| GstStreamError::Link(format!("{what} RTCP -> funnel: {e}")))?;
    } else {
        let rtcp_sink = make_nice_sink(agent, 2)?;
        install_byte_probe(&static_pad(&rtcp_sink, "sink")?, bytes, true);
        pipeline
            .add(&rtcp_sink)
            .map_err(|e| GstStreamError::Init(format!("add {what} RTCP send: {e}")))?;
        rtcp_src
            .link(&static_pad(&rtcp_sink, "sink")?)
            .map_err(|e| GstStreamError::Link(format!("{what} RTCP -> nicesink(2): {e}")))?;
        rtcp_sink
            .sync_state_with_parent()
            .map_err(|e| GstStreamError::Link(format!("sync {what} RTCP sink: {e}")))?;
    }
    Ok(SendChannel { rtp_input, funnel })
}

fn connect_rtpbin_pads(
    rtpbin: &gst::Element,
    recv_routes: Arc<parking_lot::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>>,
    send_channels: Arc<parking_lot::Mutex<std::collections::HashMap<u32, SendChannel>>>,
) {
    {
        let recv_routes = recv_routes.clone();
        let send_channels = send_channels.clone();
        rtpbin.connect_pad_added(move |_bin, pad| {
            route_rtpbin_pad(pad, &recv_routes, &send_channels);
        });
    }
    // rtpbin 可能在 connect 之前就建好 send pad (请求 send_rtcp_src 时),
    // pad-added 已经错过; 补扫一遍现有 pad.
    for pad in rtpbin.pads() {
        route_rtpbin_pad(&pad, &recv_routes, &send_channels);
    }
}

/// 把 rtpbin 的动态 pad 接到对应的接收 depay 或发送 funnel.
///
/// 接收 pad 名是 `recv_rtp_src_<session>_<ssrc>_<pt>`, 按 session+PT 选
/// depay; 发送 pad 是 `send_rtp_src_<session>`, 接到该 session 的 funnel.
/// 动态 pad 可能在 connect 之前出现, 所以调用方还要补扫现有 pad.
///
/// # Arguments
///
/// * `pad`: rtpbin 新增或已存在的动态 pad
/// * `recv_routes`: (session, PT) → 接收 depay 路由
/// * `send_channels`: session → 发送 funnel 路由
///
/// returns: ()
///
/// # Examples
///
/// ```
///
/// ```
fn route_rtpbin_pad(
    pad: &gst::Pad,
    recv_routes: &parking_lot::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>,
    send_channels: &parking_lot::Mutex<std::collections::HashMap<u32, SendChannel>>,
) {
    let name = pad.name();
    if let Some((session, pt)) = parse_recv_pad(name.as_str()) {
        let depay = recv_routes.lock().get(&(session, pt)).cloned();
        let Some(depay) = depay else {
            tracing::warn!(session, pt, pad = %name, "ice rtpbin: no depay for recv pad");
            return;
        };
        let Some(sink) = depay.static_pad("sink") else {
            tracing::warn!(depay = %depay.name(), "ice rtpbin: depay has no sink pad");
            return;
        };
        if sink.is_linked() {
            tracing::warn!(session, pt, "ice rtpbin: extra SSRC ignored");
            return;
        }
        if let Err(e) = pad.link(&sink) {
            tracing::warn!(error = %e, "ice rtpbin: link recv pad failed");
            return;
        }
        let _ = depay.sync_state_with_parent();
        return;
    }
    if let Some(session) = parse_send_rtp_pad(name.as_str()) {
        let channel = send_channels.lock().get(&session).cloned();
        let Some(channel) = channel else {
            tracing::warn!(session, pad = %name, "ice rtpbin: no send channel");
            return;
        };
        let Some(pad_sink) = channel.funnel.request_pad_simple("sink_%u") else {
            tracing::warn!("ice rtpbin: funnel request pad failed");
            return;
        };
        if let Err(e) = pad.link(&pad_sink) {
            tracing::warn!(error = %e, "ice rtpbin: link send RTP pad failed");
        }
    }
}

fn parse_recv_pad(name: &str) -> Option<(u32, u32)> {
    let mut parts = name.split('_');
    if parts.next()? != "recv" || parts.next()? != "rtp" || parts.next()? != "src" {
        return None;
    }
    let session = parts.next()?.parse().ok()?;
    let _ssrc = parts.next()?.parse::<u32>().ok()?;
    let pt = parts.next()?.parse().ok()?;
    Some((session, pt))
}

fn parse_send_rtp_pad(name: &str) -> Option<u32> {
    let mut parts = name.split('_');
    if parts.next()? != "send" || parts.next()? != "rtp" || parts.next()? != "src" {
        return None;
    }
    parts.next()?.parse().ok()
}

fn request_rtpbin_pad(rtpbin: &gst::Element, name: &str) -> Result<gst::Pad, GstStreamError> {
    rtpbin
        .request_pad_simple(name)
        .ok_or_else(|| GstStreamError::Link(format!("rtpbin request {name} pad failed")))
}

/// 本端两路媒体各自的 ICE agent 裸指针; 校验后传给各建链 helper.
#[derive(Clone, Copy)]
struct IceAgents {
    video: Option<AgentPtr>,
    audio: Option<AgentPtr>,
}

impl IceAgents {
    fn from_config(cfg: &IceMediaConfig<'_>) -> Self {
        Self {
            video: cfg.video_agent.map(|agent| AgentPtr(agent.raw_agent())),
            audio: cfg.audio_agent.map(|agent| AgentPtr(agent.raw_agent())),
        }
    }
}

/// 校验 ICE 媒体配置和 agent 是否足够启动管线.
///
/// 只在实际需要的媒体路上要求 agent/codec; BUNDLE 时音视频共用一个
/// agent, 所以只要求至少一个 agent, 避免调用方为了形式再建一个无用 agent.
///
/// # Arguments
///
/// * `cfg`: ICE 媒体配置
/// * `agents`: 从配置提取的 agent 裸指针
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn validate_ice_config(cfg: &IceMediaConfig<'_>, agents: IceAgents) -> Result<(), GstStreamError> {
    if !video_wanted(cfg) && !audio_wanted(cfg) {
        return Err(GstStreamError::InvalidConfig(
            "ice media: nothing to send or receive".into(),
        ));
    }
    if video_wanted(cfg) {
        let video = cfg.codecs.video.ok_or_else(|| {
            GstStreamError::InvalidConfig("ice media: video codec missing".into())
        })?;
        if !matches!(video.codec, VideoCodec::H264 | VideoCodec::H265) {
            return Err(GstStreamError::InvalidConfig(format!(
                "ice media: unsupported video codec {:?}",
                video.codec
            )));
        }
    }
    if audio_wanted(cfg) && cfg.codecs.audio.codec != AudioCodec::Opus {
        return Err(GstStreamError::InvalidConfig(format!(
            "ice media: unsupported audio codec {:?}",
            cfg.codecs.audio.codec
        )));
    }
    if cfg.bundle {
        ensure_agent(
            video_wanted(cfg) || audio_wanted(cfg),
            agents.video.or(agents.audio),
            "bundle",
        )?;
        return Ok(());
    }
    ensure_agent(video_wanted(cfg), agents.video, "video")?;
    ensure_agent(audio_wanted(cfg), agents.audio, "audio")?;
    Ok(())
}

fn video_wanted(cfg: &IceMediaConfig<'_>) -> bool {
    cfg.taps.video.is_some() || cfg.video_src.is_some()
}

fn audio_wanted(cfg: &IceMediaConfig<'_>) -> bool {
    audio_recv_wanted(cfg) || cfg.audio_src.is_some()
}

fn ensure_agent(wanted: bool, agent: Option<AgentPtr>, what: &str) -> Result<(), GstStreamError> {
    if wanted && agent.is_none() {
        return Err(GstStreamError::InvalidConfig(format!(
            "ice media: {what} agent missing"
        )));
    }
    Ok(())
}

/// 视频接收解码链: rtpbin 动态 src → rtph264depay/rtph265depay →
/// h264parse/h265parse → avdec_h264/avdec_h265 → videoconvert →
/// appsink(RGBA tap). depay 注册到 (session, pt) 路由, 由 rtpbin
/// pad-added 链接.
fn build_video_recv_chain(
    pipeline: &gst::Pipeline,
    tap: VideoFrameSink,
    routes: &Arc<parking_lot::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>>,
    session: u32,
    pt: u8,
    codec: VideoCodec,
) -> Result<(), GstStreamError> {
    let names = video_codec_names(codec)?;
    let depay = make(names.depay)?;
    let parse = make(names.parse)?;
    let dec = make(names.decode)?;
    let conv = make("videoconvert")?;
    let sink = video_tap_appsink(tap);
    let refs = [&depay, &parse, &dec, &conv, &sink];
    add_and_sync(pipeline, &refs)?;
    link_chain(&refs, "ice video receive")?;
    routes.lock().insert((session, pt as u32), depay);
    Ok(())
}

fn video_codec_names(codec: VideoCodec) -> Result<VideoCodecNames, GstStreamError> {
    match codec {
        VideoCodec::H264 => Ok(VideoCodecNames {
            depay: "rtph264depay",
            parse: "h264parse",
            decode: "avdec_h264",
            encoding: "H264",
        }),
        VideoCodec::H265 => Ok(VideoCodecNames {
            depay: "rtph265depay",
            parse: "h265parse",
            decode: "avdec_h265",
            encoding: "H265",
        }),
        other => Err(GstStreamError::InvalidConfig(format!(
            "unsupported ICE video codec: {other:?}"
        ))),
    }
}

fn video_encoding_name(codec: VideoCodec) -> Result<&'static str, GstStreamError> {
    Ok(video_codec_names(codec)?.encoding)
}

struct VideoCodecNames {
    depay: &'static str,
    parse: &'static str,
    decode: &'static str,
    encoding: &'static str,
}

/// 音频接收链: rtpbin 动态 src → rtpopusdepay → opusdec → audioconvert →
/// audioresample → tee → [alsasink(device)] 与/或 [S16LE appsink tap].
fn build_audio_recv_chain(
    pipeline: &gst::Pipeline,
    cfg: &IceMediaConfig<'_>,
    routes: &Arc<parking_lot::Mutex<std::collections::HashMap<(u32, u32), gst::Element>>>,
    session: u32,
    pt: u8,
    codec: AudioCodec,
) -> Result<(), GstStreamError> {
    if codec != AudioCodec::Opus {
        return Err(GstStreamError::InvalidConfig(format!(
            "unsupported ICE audio codec: {codec:?}"
        )));
    }
    let depay = make("rtpopusdepay")?;
    let dec = make("opusdec")?;
    let conv = make("audioconvert")?;
    let resample = make("audioresample")?;
    let tee = make("tee")?;
    let playback = build_audio_playback_branch(cfg)?;
    let tap = build_audio_tap_branch(cfg)?;

    let mut refs = vec![&depay, &dec, &conv, &resample, &tee];
    if let Some(playback) = &playback {
        refs.extend(playback.iter());
    }
    if let Some(tap) = &tap {
        refs.extend(tap.iter());
    }
    add_and_sync(pipeline, &refs)?;
    link_chain(&[&depay, &dec, &conv, &resample, &tee], "ice audio receive")?;
    link_tee_optional(&tee, playback.as_deref(), "ice audio playback branch")?;
    link_tee_optional(&tee, tap.as_deref(), "ice audio tap branch")?;
    routes.lock().insert((session, pt as u32), depay);
    Ok(())
}

/// 把 pipeline 变成弱引用传给 pad-added 回调.
///
/// 回调挂在 pipeline 内的元素上, 若捕获强引用会形成
/// element → 回调 → Pipeline → element 的环, 管线永不析构.
fn weak_pipeline(pipeline: &gst::Pipeline) -> gst::glib::WeakRef<gst::Pipeline> {
    let weak = gst::glib::WeakRef::new();
    weak.set(Some(pipeline));
    weak
}

/// 按配置把视频源接入编码/payloader, 再送 rtpbin send session.
///
/// 源可能是文件/RTSP/相机, 裸流 pad 在运行时才出现; 这里只注册 pad-added
/// 回调, 真正的链在 link_video_send 里按协商 codec 选择 H264/H265 编码器.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `cfg`: ICE 媒体配置
/// * `send_channels`: session → 发送 funnel 路由
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_video_send_branch(
    pipeline: &gst::Pipeline,
    cfg: &IceMediaConfig<'_>,
    send_channels: Arc<parking_lot::Mutex<std::collections::HashMap<u32, SendChannel>>>,
) -> Result<(), GstStreamError> {
    let Some(source) = &cfg.video_src else {
        return Ok(());
    };
    info!(video_src = %source.label(), "ice media: video send branch");
    let max_width = cfg.max_width;
    let video = cfg
        .codecs
        .video
        .ok_or_else(|| GstStreamError::InvalidConfig("ice media: video codec missing".into()))?;
    let pt = video.pt;
    let codec = video.codec;
    let mid = cfg.video_mid.clone();
    let session = if cfg.bundle { 0 } else { 1 };
    let pipeline_cb = weak_pipeline(pipeline);
    let channels = send_channels.clone();
    let on_pad = move |pad: gst::Pad| {
        let pipeline = pipeline_cb
            .upgrade()
            .ok_or_else(|| GstStreamError::Init("pipeline already dropped".into()))?;
        let channel = channels
            .lock()
            .get(&session)
            .cloned()
            .ok_or_else(|| GstStreamError::Init("video send channel missing".into()))?;
        link_video_send(&pipeline, &pad, channel, max_width, pt, codec, mid.as_ref())
    };
    match source {
        TrackSource::File(path) => {
            let uri = file_uri(path)?;
            plug_uri_source(pipeline, &uri, TrackKind::Video, on_pad)?;
        }
        TrackSource::Rtsp { uri } => {
            let uri = uri.clone();
            plug_uri_source(pipeline, &uri, TrackKind::Video, on_pad)?;
        }
        TrackSource::LocalCamera { device } => {
            plug_device_source(pipeline, camera_src_name(), device.as_deref(), on_pad)?;
        }
        TrackSource::Mic => {
            return Err(GstStreamError::InvalidConfig(
                "video_src=mic not supported (audio_src uses the mic)".into(),
            ));
        }
    }
    Ok(())
}

/// 按配置把音频源接入 Opus 编码/payloader, 再送 rtpbin send session.
///
/// 音频源支持 Mic/File/RTSP; 裸流 pad 动态出现, 这里注册 pad-added 回调,
/// 由 link_audio_send 锁 48 kHz/stereo 后编码.
///
/// # Arguments
///
/// * `pipeline`: 目标 GStreamer 管线
/// * `cfg`: ICE 媒体配置
/// * `send_channels`: session → 发送 funnel 路由
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn build_audio_send_branch(
    pipeline: &gst::Pipeline,
    cfg: &IceMediaConfig<'_>,
    send_channels: Arc<parking_lot::Mutex<std::collections::HashMap<u32, SendChannel>>>,
) -> Result<(), GstStreamError> {
    let Some(source) = &cfg.audio_src else {
        return Ok(());
    };
    info!(audio_src = %source.label(), "ice media: audio send branch");
    let audio = cfg.codecs.audio;
    if audio.codec != AudioCodec::Opus {
        return Err(GstStreamError::InvalidConfig(format!(
            "unsupported ICE audio codec: {:?}",
            audio.codec
        )));
    }
    let pt = audio.pt;
    let mid = cfg.audio_mid.clone();
    let pipeline_cb = weak_pipeline(pipeline);
    let channels = send_channels.clone();
    let on_pad = move |pad: gst::Pad| {
        let pipeline = pipeline_cb
            .upgrade()
            .ok_or_else(|| GstStreamError::Init("pipeline already dropped".into()))?;
        let channel = channels
            .lock()
            .get(&0)
            .cloned()
            .ok_or_else(|| GstStreamError::Init("audio send channel missing".into()))?;
        link_audio_send(&pipeline, &pad, channel, pt, mid.as_ref())
    };
    match source {
        TrackSource::Mic => {
            plug_device_source(pipeline, mic_src_name(), None, on_pad)?;
        }
        TrackSource::File(path) => {
            let uri = file_uri(path)?;
            plug_uri_source(pipeline, &uri, TrackKind::Audio, on_pad)?;
        }
        TrackSource::Rtsp { uri } => {
            let uri = uri.clone();
            plug_uri_source(pipeline, &uri, TrackKind::Audio, on_pad)?;
        }
        TrackSource::LocalCamera { .. } => {
            return Err(GstStreamError::InvalidConfig(
                "audio_src=local camera not supported".into(),
            ));
        }
    }
    Ok(())
}

fn set_ice_pipeline_playing(pipeline: &gst::Pipeline) -> Result<(), GstStreamError> {
    crate::gstutil::set_playing_with_detail(pipeline, "ice media play")
        .map_err(GstStreamError::Stream)
}

/// 音频收分支路是否有消费者: Alsa/Auto 喇叭恒有, TapOnly 依赖 audio tap 存在.
fn audio_recv_wanted(cfg: &IceMediaConfig<'_>) -> bool {
    match cfg.audio_recv {
        AudioRecv::Disabled => false,
        AudioRecv::Alsa(_) | AudioRecv::Auto => true,
        AudioRecv::TapOnly => cfg.taps.audio.is_some(),
    }
}

/// 播放支路: queue → alsasink(device) 或平台默认 autoaudiosink.
/// autoaudiosink 内部真实 sink 在 READY→PAUSED 才创建, async 必须用
/// element-added 逮住再关.
fn build_audio_playback_branch(
    cfg: &IceMediaConfig<'_>,
) -> Result<Option<Vec<gst::Element>>, GstStreamError> {
    match &cfg.audio_recv {
        AudioRecv::Alsa(device) => {
            let queue = make("queue")?;
            let sink = make("alsasink")?;
            sink.set_property("device", device);
            Ok(Some(vec![queue, sink]))
        }
        AudioRecv::Auto => {
            let queue = make("queue")?;
            let sink = make("autoaudiosink")?;
            disable_sink_async(&sink);
            Ok(Some(vec![queue, sink]))
        }
        _ => Ok(None),
    }
}

/// tap 支路: leaky_queue → S16LE appsink (与 ingest 音频 tap 同形).
fn build_audio_tap_branch(
    cfg: &IceMediaConfig<'_>,
) -> Result<Option<Vec<gst::Element>>, GstStreamError> {
    match &cfg.taps.audio {
        Some(cb) => Ok(Some(vec![leaky_queue()?, audio_tap_appsink(cb.clone())])),
        None => Ok(None),
    }
}

/// 把 tee 的一条可选支路链起来; 支路为空时 no-op.
fn link_tee_optional(
    tee: &gst::Element,
    branch: Option<&[gst::Element]>,
    what: &str,
) -> Result<(), GstStreamError> {
    let Some(branch) = branch else {
        return Ok(());
    };
    let refs: Vec<&gst::Element> = branch.iter().collect();
    link_chain(&refs, what)?;
    link_tee_branch(tee, &branch[0])
}

/// 给 RTP payloader 挂 sdes:mid 扩展.
///
/// BUNDLE 把音视频合到同一 5-tuple 后, 对端必须靠 RTP 头里的 MID 才能
/// 把包分回 m-line; 只有 SDP 里的 `a=extmap` 而没有实际扩展头, Linphone
/// 会认为媒体协商不完整. extmap ID 用 answer 里的值, 不能自己重新编号.
fn add_mid_extension(pay: &gst::Element, mid: Option<&RtpMid>) -> Result<(), GstStreamError> {
    let Some(mid) = mid else {
        return Ok(());
    };
    let ext = gst_rtp::RTPHeaderExtension::create_from_uri(SDES_MID_URI).ok_or_else(|| {
        GstStreamError::Init(format!("RTP header extension unavailable: {SDES_MID_URI}"))
    })?;
    ext.set_id(mid.id);
    ext.set_property("mid", mid.mid.as_str());
    let payload = pay
        .clone()
        .downcast::<gst_rtp::RTPBasePayload>()
        .map_err(|_| GstStreamError::Init(format!("{} is not an RTP payloader", pay.name())))?;
    payload.emit_add_extension(&ext);
    info!(mid_id = mid.id, mid = %mid.mid, "RTP MID header extension enabled");
    Ok(())
}

/// 视频发: 源支路 (rtp_send 复用, x264enc 基础五属性) →
/// rtph264pay(pt=协商值, config-interval=1) → nicesink(1).
/// 尾属性与 rtp_send/chain.rs 逐一对齐: config-interval=1 参数集周期重发;
/// nicesink sync/async 对齐 udpsink 语义 (sync=true 按码流时间戳限速,
/// async=false 不卡 preroll). doorphone 专用 slice-max-size 不加 (ICE
/// 两端都是本程序, FU-A 正常).
///
/// # Arguments
///
/// * `pipeline`: 目标管线
/// * `raw_pad`: 源解码出的裸流 pad
/// * `agent`: 共享 NiceAgent 指针
/// * `max_width`: 发送限宽, 0 = 不限
/// * `pt`: 协商出的视频 payload type
/// * `codec`: H264/H265; 决定 encoder/parser/payloader
/// * `mid`: BUNDLE 时的 MID 扩展; 非 BUNDLE 传 None
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn link_video_send(
    pipeline: &gst::Pipeline,
    raw_pad: &gst::Pad,
    channel: SendChannel,
    max_width: u32,
    pt: u8,
    codec: VideoCodec,
    mid: Option<&RtpMid>,
) -> Result<(), GstStreamError> {
    let capacity = (max_width > 0).then_some(max_width);
    let mut chain = video_source_branch(codec, capacity)?;
    let pay_name = video_send_payloader_name(codec).ok_or_else(|| {
        GstStreamError::InvalidConfig(format!("unsupported ICE video codec: {codec:?}"))
    })?;
    let pay = make(pay_name)?;
    pay.set_property("pt", pt as u32);
    if pay.find_property("config-interval").is_some() {
        pay.set_property("config-interval", 1i32);
    }
    add_mid_extension(&pay, mid)?;
    chain.push(pay);
    plug_chain(pipeline, raw_pad, &chain, "ice video send")?;
    link_send_input(&chain, &channel, "ice video")?;
    Ok(())
}

fn link_send_input(
    chain: &[gst::Element],
    channel: &SendChannel,
    what: &str,
) -> Result<(), GstStreamError> {
    let src = static_pad(chain.last().expect("payloader"), "src")?;
    match &channel.rtp_input {
        SendRtpInput::Pad(pad) => src
            .link(pad)
            .map(|_| ())
            .map_err(|e| GstStreamError::Link(format!("{what} pay -> rtpbin: {e}"))),
        SendRtpInput::Funnel(funnel) => {
            let sink = funnel.request_pad_simple("sink_%u").ok_or_else(|| {
                GstStreamError::Link(format!("{what} rtpfunnel request pad failed"))
            })?;
            src.link(&sink)
                .map(|_| ())
                .map_err(|e| GstStreamError::Link(format!("{what} pay -> rtpfunnel: {e}")))
        }
    }
}

/// 音频发: 源支路 (queue → audioconvert → audioresample) →
/// capsfilter(48kHz/stereo) → opusenc → rtpopuspay(pt=协商值) → nicesink(1).
///
/// # Arguments
///
/// * `pipeline`: 目标管线
/// * `raw_pad`: 音频源解码出的裸流 pad
/// * `agent`: 共享 NiceAgent 指针
/// * `pt`: 协商出的 Opus payload type
/// * `mid`: BUNDLE 时的 MID 扩展; 非 BUNDLE 传 None
///
/// returns: Result<(), GstStreamError>
///
/// # Examples
///
/// ```
///
/// ```
fn link_audio_send(
    pipeline: &gst::Pipeline,
    raw_pad: &gst::Pad,
    channel: SendChannel,
    pt: u8,
    mid: Option<&RtpMid>,
) -> Result<(), GstStreamError> {
    let mut chain = audio_source_branch()?;
    // Opus 定死 48kHz/stereo; capsfilter 强制输出格式, 不依赖源采样率
    // (与 rtp_send 的 8kHz/mono 同模式).
    let caps = make("capsfilter")?;
    caps.set_property(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("rate", 48000i32)
            .field("channels", 2i32)
            .build(),
    );
    let enc = make("opusenc")?;
    let pay = make("rtpopuspay")?;
    pay.set_property("pt", pt as u32);
    add_mid_extension(&pay, mid)?;
    chain.extend([caps, enc, pay]);
    plug_chain(pipeline, raw_pad, &chain, "ice audio send")?;
    link_send_input(&chain, &channel, "ice audio")?;
    Ok(())
}

/// 建 nicesink/nicesrc 并注入共享 NiceAgent.
fn make_nice_element(
    name: &str,
    agent: AgentPtr,
    component: u32,
) -> Result<gst::Element, GstStreamError> {
    let e = make(name)?;
    e.set_property("agent", agent_object(agent.0));
    e.set_property("stream", 1u32); // agent 只有一个 stream
    e.set_property("component", component);
    Ok(e)
}

/// nicesink 尾部公共属性: sync/async 对齐 rtp_send 的 udpsink 语义.
fn make_nice_sink(agent: AgentPtr, component: u32) -> Result<gst::Element, GstStreamError> {
    let sink = make_nice_element("nicesink", agent, component)?;
    sink.set_property("sync", true);
    sink.set_property("async", false);
    Ok(sink)
}

/// 把裸 NiceAgent 指针包成 glib::Object (nicesink/nicesrc 的 `agent`
/// 属性是 GParamSpecObject(NICE_TYPE_AGENT) — 实测报错
/// "expected: 'NiceAgent', got: 'gpointer'", 不是旧版 gst-plugins-bad 的
/// gpointer 属性).
fn agent_object(p: *mut c_void) -> glib::Object {
    // SAFETY: p 是 IceAgent 持有的 NiceAgent GObject (G_TYPE_OBJECT 子类);
    // from_glib_none 只借用引用, set_property 经 g_value_set_object 自行
    // add ref (元件 dispose 对应释放), 不偷所有权. 指针本体存活纪律见模块注释.
    unsafe { glib::translate::from_glib_none(p.cast::<glib::gobject_ffi::GObject>()) }
}

/// BUFFER probe 累加字节数: nicesink 的 sink pad (发送方向) / nicesrc 的
/// src pad (接收方向), 供 UI 状态行取快照.
fn install_byte_probe(pad: &gst::Pad, bytes: &Arc<AtomicBytes>, is_tx: bool) {
    let bytes = bytes.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_pad, info| {
            let n = match info.data.as_ref() {
                Some(gst::PadProbeData::Buffer(buffer)) => buffer.size() as u64,
                Some(gst::PadProbeData::BufferList(list)) => {
                    list.iter().map(|b| b.size() as u64).sum()
                }
                _ => 0,
            };
            let counter = if is_tx { &bytes.tx } else { &bytes.rx };
            counter.fetch_add(n, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        },
    );
}

/// 公共尾巴 (与 rtp_send/chain.rs 的 add_link_and_plug 同序): 元件入管线
/// → 依次互链 → 源 pad 插到链头 → 逐元件同步父状态 (链条在管线 Playing
/// 后才接上时必须手动 sync).
fn plug_chain(
    pipeline: &gst::Pipeline,
    raw_pad: &gst::Pad,
    chain: &[gst::Element],
    what: &str,
) -> Result<(), GstStreamError> {
    pipeline
        .add_many(chain.iter())
        .map_err(|e| GstStreamError::Init(format!("add {what} chain: {e}")))?;
    let refs: Vec<&gst::Element> = chain.iter().collect();
    link_chain(&refs, what)?;
    let head_sink = static_pad(&chain[0], "sink")?;
    raw_pad
        .link(&head_sink)
        .map_err(|e| GstStreamError::Link(format!("plug src pad to {what} chain: {e}")))?;
    for elem in chain {
        elem.sync_state_with_parent()
            .map_err(|e| GstStreamError::Link(format!("sync {what} chain state: {e}")))?;
    }
    Ok(())
}

/// Request one tee src pad and link it to `first`'s sink pad (branch head).
fn link_tee_branch(tee: &gst::Element, first: &gst::Element) -> Result<(), GstStreamError> {
    let sink = static_pad(first, "sink")?;
    let tee_src = tee
        .request_pad_simple("src_%u")
        .ok_or(GstStreamError::Link("tee request pad src_%u failed".into()))?;
    tee_src
        .link(&sink)
        .map_err(|e| GstStreamError::Link(format!("failed to link tee src pad: {e}")))?;
    Ok(())
}

/// appsink delivering decoded RGBA frames into the tap callback.
/// `drop + max-buffers=2`: a slow consumer drops frames instead of
/// accumulating latency/memory. 配置与 ingest/track.rs build_video_appsink
/// 完全一致.
fn video_tap_appsink(sink: VideoFrameSink) -> gst::Element {
    let appsink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .build(),
        )
        .max_buffers(2u32)
        .drop(true)
        // sync=true: 按 rtpbin 用 RTCP SR 算出的 PTS 渲染, 音频/视频共用
        // 同一 pipeline clock, 唇音同步才成立. drop+max-buffers 仍保证慢
        // 消费者只丢旧帧不积压.
        .sync(true)
        .build();
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink_el| {
                let sample = sink_el.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
                let info = gst_video::VideoInfo::from_caps(caps)
                    .map_err(|_| gst::FlowError::NotNegotiated)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?.to_owned();
                let frame = gst_video::VideoFrame::from_buffer_readable(buffer, &info)
                    .map_err(|_| gst::FlowError::Error)?;
                let data = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
                sink.lock()(RawVideoFrame {
                    width: info.width(),
                    height: info.height(),
                    stride: info.stride()[0] as usize,
                    data,
                });
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    appsink.upcast()
}

/// appsink delivering decoded S16LE audio chunks into the tap callback.
/// 配置与 ingest/track.rs build_audio_appsink 完全一致.
fn audio_tap_appsink(sink: AudioChunkSink) -> gst::Element {
    let appsink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .build(),
        )
        .max_buffers(8u32)
        .drop(true)
        .sync(false)
        .build();
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink_el| {
                let sample = sink_el.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let caps = sample.caps().ok_or(gst::FlowError::NotNegotiated)?;
                let s = caps.structure(0).ok_or(gst::FlowError::NotNegotiated)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                sink.lock()(RawAudioChunk {
                    rate: s.get::<i32>("rate").unwrap_or(0) as u32,
                    channels: s.get::<i32>("channels").unwrap_or(0) as u32,
                    data: map.as_slice(),
                });
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    appsink.upcast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipcam_ice::{IceConfig, IceState};
    use std::time::Duration;
    use tokio::sync::mpsc;

    async fn wait_connected(agent: &IceAgent) {
        let mut rx = agent.state_rx();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if *rx.borrow() == IceState::Connected {
                return;
            }
            tokio::select! {
                _ = rx.changed() => {}
                _ = tokio::time::sleep_until(deadline) => panic!("ICE not connected"),
            }
        }
    }

    /// 从 RTP 包解析 one-byte header extension 里的 MID.
    ///
    /// 只用于测试: 跳过 CSRC, 校验 0xBEDE profile, 再按 id/len 遍历;
    /// 找不到或格式不认识返回 None.
    fn rtp_mid(packet: &[u8]) -> Option<String> {
        if packet.len() < 12 || packet[0] & 0x10 == 0 {
            return None;
        }
        let mut off = 12 + 4 * usize::from(packet[0] & 0x0f);
        if packet.len() < off + 4 {
            return None;
        }
        let profile = u16::from_be_bytes([packet[off], packet[off + 1]]);
        if profile != 0xBEDE {
            return None;
        }
        let words = usize::from(u16::from_be_bytes([packet[off + 2], packet[off + 3]]));
        off += 4;
        let end = off + words * 4;
        if packet.len() < end {
            return None;
        }
        while off < end {
            let header = packet[off];
            if header == 0 {
                off += 1;
                continue;
            }
            let id = header >> 4;
            let len = usize::from(header & 0x0f) + 1;
            if off + 1 + len > end {
                return None;
            }
            if id == 1 {
                return Some(String::from_utf8_lossy(&packet[off + 1..off + 1 + len]).to_string());
            }
            off += 1 + len;
        }
        None
    }

    /// 真实数据面环回 (非图形状断言): 双 agent 本机打洞 (Task 3 模式),
    /// A 侧建 appsrc → nicesink(1) + nicesrc(1) → appsink — 与生产同型的
    /// 收发共存, B 侧裸字节对发. 必须实测的原因: 本版 libnice 的 socket
    /// I/O (含 conncheck 回包) 只路由到 attach_recv 传入且有人迭代的
    /// GMainContext — nicesink/nicesrc 若没像预期那样自建迭代线程, 或收发
    /// 共存时后 attach 者抢走 I/O, 这里会真实超时, 而不是图形状测试那样
    /// 绿着却收不到数据.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nice_elements_move_bytes_over_connected_ice() {
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
        {
            tracing::warn!(
                "nicesrc/nicesink not available (gst-plugins-bad missing), skipping test"
            );
            return;
        }
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return; // libnice 不可用
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        // A 侧管线先发后收: appsrc → nicesink(1) 与 nicesrc(1) → appsink.
        // Playing 先建 — nicesrc start 时 attach_recv 把 component 1 的
        // socket I/O 接管到它的私有 ctx (nicesink 若也 attach 同理), 与
        // 生产一致地先于/伴随连通建立.
        let pipeline = gst::Pipeline::new();
        let asrc = gst_app::AppSrc::builder()
            .caps(&gst::Caps::builder("application/x-ice").build())
            .build();
        let nicesink = make_nice_sink(AgentPtr(a.raw_agent()), COMP).unwrap();
        let nicesrc = make_nice_element("nicesrc", AgentPtr(a.raw_agent()), COMP).unwrap();
        let asink = gst_app::AppSink::builder().sync(false).build();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        asink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink_el| {
                    let sample = sink_el.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let _ = tx.try_send(map.as_slice().to_vec());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let asrc_el = asrc.clone().upcast::<gst::Element>();
        let asink_el = asink.upcast();
        pipeline
            .add_many([&asrc_el, &nicesink, &nicesrc, &asink_el])
            .unwrap();
        gst::Element::link_many([&asrc_el, &nicesink]).unwrap();
        gst::Element::link_many([&nicesrc, &asink_el]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        // 信令: 交换 blob 触发 conncheck; B 侧裸挂 attach (agent 自己的
        // ctx, 由 IceAgent 的 glib 线程迭代), 数据进 channel 供断言.
        let (btx, mut brx) = mpsc::channel::<Vec<u8>>(8);
        b.attach_recv(move |data| {
            let _ = btx.try_send(data.to_vec());
        })
        .await
        .unwrap();
        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;
        tracing::info!("ice_media loopback: both agents Connected");

        // B → A: B 裸发字节, A 的 nicesrc → appsink 必须 5s 内收到
        // (nicesrc 私有 ctx 真的被迭代 + conncheck 回包路由未被收发
        // 共存打乱).
        b.send(b"ping").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("nicesrc receive timeout")
            .expect("channel closed");
        assert_eq!(got, b"ping");
        tracing::info!("ice_media loopback: nicesrc -> appsink received {got:?}");

        // A → B: 走生产发送元件 appsrc → nicesink, B 裸收.
        for _ in 0..3 {
            let buf = gst::Buffer::from_slice(b"pong");
            asrc.push_buffer(buf).unwrap();
        }
        let got = tokio::time::timeout(Duration::from_secs(5), brx.recv())
            .await
            .expect("nicesink send timeout")
            .expect("channel closed");
        assert_eq!(got, b"pong");
        tracing::info!("ice_media loopback: appsrc -> nicesink delivered {got:?}");

        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// 接收-only 形态: A 侧只有 nicesrc(1) → appsink (对应 SIP ICE
    /// `audio_src=None` 的生产管线), B 侧 attach_recv + send.
    /// 验证只有 nicesrc 时 libnice 仍能推进 conncheck 并收到数据.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nice_src_only_receive_connects() {
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none() {
            tracing::warn!("nicesrc not available (gst-plugins-bad missing), skipping test");
            return;
        }
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return; // libnice 不可用
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        let pipeline = gst::Pipeline::new();
        let nicesrc = make_nice_element("nicesrc", AgentPtr(a.raw_agent()), COMP).unwrap();
        let asink = gst_app::AppSink::builder().sync(false).build();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        asink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink_el| {
                    let sample = sink_el.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let _ = tx.try_send(map.as_slice().to_vec());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let asink_el = asink.upcast();
        pipeline.add_many([&nicesrc, &asink_el]).unwrap();
        gst::Element::link_many([&nicesrc, &asink_el]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        b.attach_recv(|_| {}).await.unwrap();
        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;
        tracing::info!("ice_media receive-only: both agents Connected");

        b.send(b"ping").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("nicesrc receive timeout")
            .expect("channel closed");
        assert_eq!(got, b"ping");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// component 2 数据面: 每个 agent 两个 component, A 侧
    /// appsrc → nicesink(2) 与 nicesrc(2) → appsink, B 侧
    /// attach_recv_on(2) + send_on(2). 验证非 mux RTCP 的收发路径.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nice_component2_moves_rtcp_bytes() {
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
        {
            tracing::warn!(
                "nicesrc/nicesink not available (gst-plugins-bad missing), skipping test"
            );
            return;
        }
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 2,
        }) else {
            return; // libnice 不可用
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 2,
        }) else {
            return;
        };

        // A 侧: appsrc(application/x-rtcp) → nicesink(2) 与
        // nicesrc(2) → appsink. 同号 component 的 sink+src 共存是生产形态.
        let pipeline = gst::Pipeline::new();
        let asrc = gst_app::AppSrc::builder()
            .caps(&gst::Caps::builder("application/x-rtcp").build())
            .build();
        let nicesink = make_nice_sink(AgentPtr(a.raw_agent()), 2).unwrap();
        let nicesrc = make_nice_element("nicesrc", AgentPtr(a.raw_agent()), 2).unwrap();
        let asink = gst_app::AppSink::builder().sync(false).build();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        asink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink_el| {
                    let sample = sink_el.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let _ = tx.try_send(map.as_slice().to_vec());
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let asrc_el = asrc.clone().upcast::<gst::Element>();
        let asink_el = asink.upcast();
        pipeline
            .add_many([&asrc_el, &nicesink, &nicesrc, &asink_el])
            .unwrap();
        gst::Element::link_many([&asrc_el, &nicesink]).unwrap();
        gst::Element::link_many([&nicesrc, &asink_el]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        // B 侧: component 2 裸收, 用于验证 A 的 nicesink(2).
        let (btx, mut brx) = mpsc::channel::<Vec<u8>>(8);
        b.attach_recv_on(2, move |data| {
            let _ = btx.try_send(data.to_vec());
        })
        .await
        .unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        // IceState 是 agent 级, 不能保证 component 2 已选中; 等 selected_pair(2).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if a.selected_pair(2).await.is_some() && b.selected_pair(2).await.is_some() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("component 2 not selected");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tracing::info!("ice_media component2: both agents selected component 2");

        // B → A: 走 component 2, A 的 nicesrc(2) → appsink.
        b.send_on(2, b"rtcp-ping").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("nicesrc(2) receive timeout")
            .expect("channel closed");
        assert_eq!(got, b"rtcp-ping");

        // A → B: 走 nicesink(2), B 的 attach_recv_on(2).
        asrc.push_buffer(gst::Buffer::from_slice(b"rtcp-pong"))
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), brx.recv())
            .await
            .expect("nicesink(2) send timeout")
            .expect("channel closed");
        assert_eq!(got, b"rtcp-pong");
        tracing::info!("ice_media component2: nicesink(2)/nicesrc(2) both delivered");

        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// 生产 ICE 媒体管线 (rtpbin 收 + 动态 depay) 的双端环回: A 用
    /// start_ice_media 收看, B 用 nicesink(1) 发 H264. 覆盖 component 2
    /// RTCP 空源/接收与 rtpbin 动态 pad 路由.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_ice_media_receives_video_through_rtpbin() {
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
        {
            tracing::warn!("nicesrc/nicesink/rtpbin not available, skipping test");
            return;
        }
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 2,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 2,
        }) else {
            return;
        };

        let frames = Arc::new(AtomicU64::new(0));
        let tap: VideoFrameSink = {
            let frames = frames.clone();
            Arc::new(parking_lot::Mutex::new(move |_f: RawVideoFrame| {
                frames.fetch_add(1, Ordering::Relaxed);
            }))
        };
        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: None,
            video_src: None,
            audio_src: None,
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H264, 90_000)),
            },
            max_width: 0,
            audio_rtcp_mux: true,
            video_rtcp_mux: false,
            bundle: false,
            audio_mid: None,
            video_mid: None,
            taps: RawTaps {
                video: Some(tap),
                audio: None,
            },
        })
        .expect("ice media starts");

        // B: component 2 裸接 (回应 conncheck/RTCP), component 1 发 H264.
        b.attach_recv_on(2, |_| {}).await.unwrap();
        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x264enc tune=zerolatency ! rtph264pay name=pay pt=96",
        )
        .expect("sender parses")
        .downcast::<gst::Pipeline>()
        .expect("sender pipeline");
        let pay = sender.by_name("pay").expect("pay");
        let sink = make_nice_sink(AgentPtr(b.raw_agent()), COMP).unwrap();
        sender.add(&sink).unwrap();
        pay.link(&sink).unwrap();
        sender.set_state(gst::State::Playing).unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while frames.load(Ordering::Relaxed) <= 5 {
            if tokio::time::Instant::now() >= deadline {
                panic!("no decoded frames through ICE rtpbin");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        sender.set_state(gst::State::Null).ok();
        media.stop();
    }

    /// H265 接收: rtpbin + rtph265depay/h265parse/avdec_h265 的 ICE 路径.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_ice_media_receives_h265_through_rtpbin() {
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
            || gst::ElementFactory::find("rtph265pay").is_none()
        {
            tracing::warn!("H265 ICE elements missing, skipping test");
            return;
        }
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 2,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 2,
        }) else {
            return;
        };

        let frames = Arc::new(AtomicU64::new(0));
        let tap: VideoFrameSink = {
            let frames = frames.clone();
            Arc::new(parking_lot::Mutex::new(move |_f: RawVideoFrame| {
                frames.fetch_add(1, Ordering::Relaxed);
            }))
        };
        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: None,
            video_src: None,
            audio_src: None,
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H265, 90_000)),
            },
            max_width: 0,
            audio_rtcp_mux: true,
            video_rtcp_mux: false,
            bundle: false,
            audio_mid: None,
            video_mid: None,
            taps: RawTaps {
                video: Some(tap),
                audio: None,
            },
        })
        .expect("h265 ice media starts");

        b.attach_recv_on(2, |_| {}).await.unwrap();
        let sender = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 \
             ! x265enc tune=zerolatency ! h265parse ! rtph265pay name=pay pt=96",
        )
        .expect("sender parses")
        .downcast::<gst::Pipeline>()
        .expect("sender pipeline");
        let pay = sender.by_name("pay").expect("pay");
        let sink = make_nice_sink(AgentPtr(b.raw_agent()), COMP).unwrap();
        sender.add(&sink).unwrap();
        pay.link(&sink).unwrap();
        sender.set_state(gst::State::Playing).unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while frames.load(Ordering::Relaxed) <= 5 {
            if tokio::time::Instant::now() >= deadline {
                panic!("no H265 decoded frames through ICE rtpbin");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        sender.set_state(gst::State::Null).ok();
        media.stop();
    }

    /// 生产发送链的 SR: A 的 rtpbin send session 输出 RTP+RTCP, 经
    /// funnel 进 nicesink(1); B 裸收必须同时看到 PT=96 的 RTP 和 PT=200
    /// 的 RTCP SR.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_ice_media_sends_rtcp_sr_with_mux() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
        {
            tracing::warn!("nicesrc/nicesink/rtpbin not available, skipping test");
            return;
        }
        let file = std::path::PathBuf::from("../../assets/oceans.mp4");

        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: None,
            video_src: Some(TrackSource::File(file)),
            audio_src: None,
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H264, 90_000)),
            },
            max_width: 320,
            audio_rtcp_mux: true,
            video_rtcp_mux: true,
            bundle: false,
            audio_mid: None,
            video_mid: None,
            taps: RawTaps {
                video: None,
                audio: None,
            },
        })
        .expect("ice media starts");

        let got = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let got_cb = got.clone();
        b.attach_recv(move |data| {
            got_cb.lock().push(data.to_vec());
        })
        .await
        .unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let (rtp, sr) = {
                let packets = got.lock();
                (
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && (p[1] & 0x7f) == 96)
                        .count(),
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && p[1] == 200)
                        .count(),
                )
            };
            if rtp > 5 && sr > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("no RTP/SR received: rtp={rtp} sr={sr}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        media.stop();
    }

    /// H265 ICE 发送: 板端 mpph265enc / 开发机 x265enc + rtph265pay,
    /// 经 rtpbin send session + funnel 出 RTP/SR.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_ice_media_sends_h265_with_sr() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
            || gst::ElementFactory::find("rtph265pay").is_none()
            || (gst::ElementFactory::find("mpph265enc").is_none()
                && gst::ElementFactory::find("x265enc").is_none())
        {
            tracing::warn!("H265 ICE send elements missing, skipping test");
            return;
        }
        let file = std::path::PathBuf::from("../../assets/oceans.mp4");
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: None,
            video_src: Some(TrackSource::File(file)),
            audio_src: None,
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H265, 90_000)),
            },
            max_width: 320,
            audio_rtcp_mux: true,
            video_rtcp_mux: true,
            bundle: false,
            audio_mid: None,
            video_mid: None,
            taps: RawTaps {
                video: None,
                audio: None,
            },
        })
        .expect("H265 ice media starts");

        let got = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let got_cb = got.clone();
        b.attach_recv(move |data| {
            got_cb.lock().push(data.to_vec());
        })
        .await
        .unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let (rtp, sr) = {
                let packets = got.lock();
                (
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && (p[1] & 0x7f) == 96)
                        .count(),
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && p[1] == 200)
                        .count(),
                )
            };
            if rtp > 5 && sr > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("no H265 RTP/SR received: rtp={rtp} sr={sr}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        media.stop();
    }

    /// 对端 RTCP PLI → 同一 rtpbin session 的 send 侧 → x264enc 立即出
    /// 关键帧. B 先收 RTP 拿 A 的 SSRC, 再发 PLI, 断言随后的包里有 IDR.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ice_rtcp_pli_forces_keyframe() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
        {
            tracing::warn!("nicesrc/nicesink/rtpbin not available, skipping test");
            return;
        }
        let file = std::path::PathBuf::from("../../assets/oceans.mp4");
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: None,
            video_src: Some(TrackSource::File(file)),
            audio_src: None,
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H264, 90_000)),
            },
            max_width: 320,
            audio_rtcp_mux: true,
            video_rtcp_mux: true,
            bundle: false,
            audio_mid: None,
            video_mid: None,
            taps: RawTaps {
                video: None,
                audio: None,
            },
        })
        .expect("ice media starts");

        let packets = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let packets_cb = packets.clone();
        b.attach_recv(move |data| {
            packets_cb.lock().push(data.to_vec());
        })
        .await
        .unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        // 等首个 RTP, 取 A 的 SSRC; PLI 的 media SSRC 必须指向它.
        let ssrc = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let found = packets
                    .lock()
                    .iter()
                    .find(|p| p.len() >= 12 && (p[1] & 0x7f) == 96)
                    .map(|p| u32::from_be_bytes([p[8], p[9], p[10], p[11]]));
                if let Some(ssrc) = found {
                    break ssrc;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("no RTP from A");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let start = packets.lock().len();

        // RTCP PLI: V=2, PT=206, length=2, sender SSRC, media SSRC.
        let mut pli = vec![0x81, 0xCE, 0x00, 0x02];
        pli.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        pli.extend_from_slice(&ssrc.to_be_bytes());
        b.send(&pli).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let keyframe = {
                let packets = packets.lock();
                packets[start.min(packets.len())..].iter().any(|p| {
                    if p.len() < 14 || (p[1] & 0x7f) != 96 {
                        return false;
                    }
                    let nal = p[12] & 0x1f;
                    nal == 5
                        || (nal == 28 && p.len() > 13 && (p[13] & 0x1f) == 5 && (p[13] & 0x80) != 0)
                })
            };
            if keyframe {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("PLI did not force a keyframe");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        media.stop();
    }

    /// 真 BUNDLE 发送: 音视频同一 agent/component 1, 一个 rtpbin
    /// session 0, 两路 RTP 经 rtpfunnel 合流, RTCP SR 也走同一 5-tuple.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundle_sends_audio_video_and_sr_on_one_transport() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        crate::ensure_init_internal().unwrap();
        if gst::ElementFactory::find("nicesrc").is_none()
            || gst::ElementFactory::find("nicesink").is_none()
            || gst::ElementFactory::find("rtpbin").is_none()
            || gst::ElementFactory::find("rtpfunnel").is_none()
        {
            tracing::warn!("bundle elements missing, skipping test");
            return;
        }
        let file = std::path::PathBuf::from("../../assets/oceans.mp4");
        let Ok(a) = IceAgent::new(IceConfig {
            stun: None,
            controlling: true,
            components: 1,
        }) else {
            return;
        };
        let Ok(b) = IceAgent::new(IceConfig {
            stun: None,
            controlling: false,
            components: 1,
        }) else {
            return;
        };

        let media = start_ice_media(&IceMediaConfig {
            video_agent: Some(&a),
            audio_agent: Some(&a),
            video_src: Some(TrackSource::File(file.clone())),
            audio_src: Some(TrackSource::File(file)),
            audio_recv: AudioRecv::Disabled,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(111, AudioCodec::Opus, 48_000),
                video: Some(VideoRtpCodec::new(96, VideoCodec::H264, 90_000)),
            },
            max_width: 320,
            audio_rtcp_mux: true,
            video_rtcp_mux: true,
            bundle: true,
            audio_mid: Some(RtpMid {
                id: 1,
                mid: "0".into(),
            }),
            video_mid: Some(RtpMid {
                id: 1,
                mid: "1".into(),
            }),
            taps: RawTaps {
                video: None,
                audio: None,
            },
        })
        .expect("bundle media starts");

        let packets = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let packets_cb = packets.clone();
        b.attach_recv(move |data| {
            packets_cb.lock().push(data.to_vec());
        })
        .await
        .unwrap();

        let (a_blob, b_blob) = tokio::join!(a.local_blob(), b.local_blob());
        let (a_blob, b_blob) = (a_blob.unwrap(), b_blob.unwrap());
        let (ra, rb) = tokio::join!(a.add_remote(&b_blob), b.add_remote(&a_blob));
        ra.unwrap();
        rb.unwrap();
        wait_connected(&a).await;
        wait_connected(&b).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (video, audio, sr) = {
                let packets = packets.lock();
                (
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && (p[1] & 0x7f) == 96)
                        .count(),
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && (p[1] & 0x7f) == 111)
                        .count(),
                    packets
                        .iter()
                        .filter(|p| p.len() >= 2 && p[1] == 200)
                        .count(),
                )
            };
            if video > 5 && audio > 5 && sr > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("bundle transport incomplete: video={video} audio={audio} sr={sr}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let mids: Vec<String> = packets
            .lock()
            .iter()
            .filter_map(|packet| rtp_mid(packet))
            .collect();
        assert!(
            mids.iter().any(|mid| mid == "0"),
            "audio RTP missing MID extension, saw {mids:?}"
        );
        assert!(
            mids.iter().any(|mid| mid == "1"),
            "video RTP missing MID extension, saw {mids:?}"
        );

        media.stop();
    }
}
