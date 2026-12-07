//! 实机呼叫冒烟工具：注册 → INVITE（带音视频 SDP offer）→ 解析 200 OK
//! 里的 answer → 起 RTP 发送器把源 (默认 assets/oceans.mp4, 可
//! --audio-src mic) 灌给对端, 同时起接收器本地播放对端音视频.
//! Ctrl+C 停流发 BYE 挂断, 然后走和 register example 相同的
//! best-effort 注销退出.
//!
//! ```bash
//! cargo run -p ipcam-sip --example call -- 1002
//! ```

use anyhow::{Result, anyhow};
use clap::Parser;
use ipcam_core::{AudioRtpCodec, VideoCodec, VideoRtpCodec};
use ipcam_gst::TrackSource;
use ipcam_sip::sdp::{PT_PCMA, PT_PCMU, build_av_offer, parse_answer_all};
use ipcam_sip::{SipClient, SipClientConfig, run_dialog_state_loop};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::sip as rsip;
use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Parser)]
#[command(about = "SIP 实机呼叫冒烟：INVITE → 打印 SDP 协商结果 → Ctrl+C BYE 挂断")]
struct Args {
    /// 被叫：裸号码（自动补 @服务器）或完整 sip: URI
    callee: String,
    /// SIP 服务器地址
    #[arg(long, default_value = "192.168.11.17:5062")]
    server: SocketAddr,
    /// 主叫账号（同时作为用户名）
    #[arg(short, long, default_value = "9999")]
    username: String,
    /// 密码
    #[arg(short, long, default_value = "changeme")]
    password: String,
    /// 注册有效期（秒）
    #[arg(short, long, default_value_t = 60)]
    expires: u32,
    /// 视频源: file:<路径> | rtsp://<uri> | camera[:<设备>]
    #[arg(long, default_value = "file:assets/oceans.mp4")]
    video_src: String,
    /// 音频源: file:<路径> | mic
    #[arg(long, default_value = "file:assets/oceans.mp4")]
    audio_src: String,
    /// 视频限宽 (对端解码能力, 超宽源会降采样, 保持宽高比); 0 = 不限
    #[arg(long, default_value_t = 640)]
    max_width: u32,
    /// 强制 client socket 绑到指定 IPv4 网卡. 默认走
    /// `ipcam_sip::local_ipv4()` (取本机第一个非 loopback IPv4),
    /// 多网卡 / VPN / Tailscale 场景下可能选错 (例如选到 100.x Tailscale
    /// 而对端物理网段不可达), 此时用这个选项显式指定 192.168.x.x 网卡
    #[arg(long)]
    local_ip: Option<IpAddr>,
    /// 只收不发: offer 改成 recvonly, 不启动 RTP sender.
    /// 用于门口机不能调音量、不想让它播本端声音的场景.
    #[arg(long)]
    recv_only: bool,
    /// 建立后自动挂断的秒数; 0 = 等 Ctrl+C.
    #[arg(long, default_value_t = 0)]
    duration: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let video_src = ipcam_gst::parse_track_source(&args.video_src).map_err(anyhow::Error::msg)?;
    let audio_src = ipcam_gst::parse_track_source(&args.audio_src).map_err(anyhow::Error::msg)?;

    // 多网卡机器使用 local_ip 参数绑定 IP
    let local = match args.local_ip {
        Some(IpAddr::V4(v4)) => v4,
        Some(_) => anyhow::bail!("only support IPv4 for now!"),
        None => ipcam_sip::local_ipv4()?,
    };
    let client_addr = SocketAddr::V4(SocketAddrV4::new(local, 0));

    let config = SipClientConfig::new(
        args.username.clone(),
        args.username.clone(),
        args.password.clone(),
        args.server,
        client_addr,
        Some(args.expires),
    );
    let credential = config.to_credential();
    let client = SipClient::new(config, CancellationToken::new()).await?;
    let _endpoint = client.spawn_endpoint();

    // 裸号码补全成完整 URI
    let callee = client.callee_uri(&args.callee)?;

    // offer 里写真实绑定的 UDP 端口, 而不是随口编一个——对端会按它回送
    // RTP. socket 从 INVITE 前绑好活到通话结束: 收发管线共享 (对称 RTP,
    // 源端口 == offer 声明的接收端口, 过媒体锚定服务器的互通前提),
    // 端口绑定失败或 INVITE 期间的早期媒体也不会吃到 ICMP unreachable
    let audio_rtp_sock = ipcam_gst::bind_udp_socket(IpAddr::V4(local), 0)?;
    let video_rtp_sock = ipcam_gst::bind_udp_socket(IpAddr::V4(local), 0)?;
    let audio_rtcp_sock = ipcam_gst::bind_udp_socket(IpAddr::V4(local), 0)?;
    let video_rtcp_sock = ipcam_gst::bind_udp_socket(IpAddr::V4(local), 0)?;
    let audio_port = ipcam_gst::udp_socket_port(&audio_rtp_sock)?;
    let video_port = ipcam_gst::udp_socket_port(&video_rtp_sock)?;
    let audio_rtcp_port = ipcam_gst::udp_socket_port(&audio_rtcp_sock)?;
    let video_rtcp_port = ipcam_gst::udp_socket_port(&video_rtcp_sock)?;
    let offer = build_av_offer(
        IpAddr::V4(local),
        audio_port,
        video_port,
        &[PT_PCMU, PT_PCMA],
    );
    let mut offer_text = add_rtcp_ports(&offer.to_string(), audio_rtcp_port, video_rtcp_port);
    if args.recv_only {
        offer_text = offer_text.replace("a=sendrecv", "a=recvonly");
    }
    info!(%callee, audio_port, video_port, recv_only = args.recv_only, "calling, SDP offer:\n{offer_text}");

    let dialog_layer = client.dialog_layer.clone();
    let (state_sender, state_receiver) = dialog_layer.new_dialog_state_channel();
    // 状态日志 + Terminated 清理 (防泄漏) 甩后台; 主叫没有来电, 回调用不上.
    // 对端 re-INVITE (会话刷新) 回不带 SDP 的 200: 本端媒体不变
    tokio::spawn(run_dialog_state_loop(
        dialog_layer.clone(),
        state_receiver,
        |_| {},
        |_id, req| async move {
            info!(method = %req.method, "re-INVITE received, media unchanged");
            None
        },
    ));

    let invite_option = InviteOption {
        callee,
        caller: client.contact.clone(),
        contact: client.contact.clone(),
        credential: Some(credential),
        offer: Some(offer_text.into_bytes()),
        ..Default::default()
    };
    // 注册循环和呼叫并行：INVITE 的 407/401 challenge 由 rsipstack
    // 用 credential 自动处理, 不必等注册完成
    let mut reg = Box::pin(client.process_register());
    select! {
        r = &mut reg => {
            warn!(result = ?r, "register loop exited unexpectedly");
        }
        r = call_until_hangup(
            dialog_layer, invite_option, state_sender, video_src, audio_src,
            args.max_width,
            (audio_port, video_port),
            (audio_rtp_sock, video_rtp_sock),
            (audio_rtcp_sock, video_rtcp_sock),
            args.recv_only,
            args.duration,
        ) => {
            if let Err(e) = r {
                warn!(error = ?e, "call failed");
            }
        }
    }

    // 通话结束（或出错）后走标准退出：注销 + 收尾
    info!("stopping (unregister)");
    client.shutdown(reg).await
}

/// 在 m=audio/video 行后插入本端 RTCP 端口 (非 mux 对端按它回 SR).
fn add_rtcp_ports(sdp: &str, audio: u16, video: u16) -> String {
    let mut out = String::with_capacity(sdp.len() + 64);
    for line in sdp.lines() {
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("m=audio") {
            out.push_str(&format!("a=rtcp:{audio}\r\n"));
        } else if line.starts_with("m=video") {
            out.push_str(&format!("a=rtcp:{video}\r\n"));
        }
    }
    out
}

/// INVITE → 等最终响应 → 解析协商结果 → 起接收器播放对端音视频 + 起
/// RTP 发送器往对端灌源 → 挂着等 Ctrl+C → 停收发 → BYE
#[allow(clippy::too_many_arguments)]
async fn call_until_hangup(
    dialog_layer: Arc<DialogLayer>,
    invite_option: InviteOption,
    state_sender: rsipstack::dialog::dialog::DialogStateSender,
    video_src: TrackSource,
    audio_src: TrackSource,
    max_width: u32,
    rtp_ports: (u16, u16),
    // 共享 RTP socket: 收发管线经它对称收发, 全程持有
    rtp_sockets: (ipcam_gst::SharedUdpSocket, ipcam_gst::SharedUdpSocket),
    // 非 mux RTCP socket: rtpbin 从 component 2 收对端 SR/RR
    rtcp_sockets: (ipcam_gst::SharedUdpSocket, ipcam_gst::SharedUdpSocket),
    recv_only: bool,
    duration: u64,
) -> Result<()> {
    let (dialog, resp) = dialog_layer.do_invite(invite_option, state_sender).await?;
    let resp = resp.ok_or_else(|| anyhow!("INVITE got no final response"))?;
    info!(code = %resp.status_code, "INVITE final response");
    if resp.status_code != rsip::StatusCode::OK {
        anyhow::bail!("call rejected: {}", resp.status_code);
    }

    let peers = parse_answer_all(resp.body())?;
    if let Some(audio) = &peers.audio {
        info!(?audio, "SDP consult result");
    }
    if let Some(video) = &peers.video {
        info!(?video, "SDP consult result");
    }

    // 收端: 播放对端音视频 (双向对讲的听路), udpsrc 直接用共享 socket
    let (audio_sock, video_sock) = rtp_sockets;
    let (audio_rtcp_sock, video_rtcp_sock) = rtcp_sockets;
    let (audio_port, video_port) = rtp_ports;
    let receiver = match ipcam_gst::start_rtp_receiver(ipcam_gst::RtpRecvConfig {
        path: None,
        playback: true,
        sip: Some(ipcam_gst::SipRecvConfig {
            audio_rtcp_socket: peers.audio.as_ref().map(|_| audio_rtcp_sock),
            video_rtcp_socket: peers.video.as_ref().map(|_| video_rtcp_sock),
            audio_rtcp_mux: peers.audio.as_ref().is_some_and(|p| p.transport.rtcp_mux),
            video_rtcp_mux: peers.video.as_ref().is_some_and(|p| p.transport.rtcp_mux),
            ntp_sync: true,
            latency_ms: 200,
            bundle: false,
        }),
        video_tap: None,
        tap_max_width: None,
        audio: peers.audio.as_ref().and_then(|p| {
            ipcam_gst::sendable_audio_codec(&p.codec).map(|codec| {
                (
                    audio_port,
                    AudioRtpCodec::new(p.payload_type, codec, p.clock_rate_or(codec.clock_rate())),
                )
            })
        }),
        video: peers
            .video
            .as_ref()
            .and_then(|p| match VideoCodec::from_name(&p.codec) {
                codec @ (VideoCodec::H264 | VideoCodec::H265) => Some((
                    video_port,
                    VideoRtpCodec::new(p.payload_type, codec, p.clock_rate_or(90_000)),
                )),
                _ => None,
            }),
        audio_socket: peers.audio.as_ref().map(|_| audio_sock.clone()),
        video_socket: peers.video.as_ref().map(|_| video_sock.clone()),
    }) {
        Ok(r) => Some(r),
        Err(e) => {
            warn!(error = %e, "failed to start RTP receiver (playback)");
            None
        }
    };

    // recvonly: 不启动 sender, 门口机不会收到任何 RTP.
    let sender = if recv_only {
        None
    } else {
        // 发送 pt/编码必须用对端 answer 里的值 (动态 pt 分方向, 编码同理 --
        // answer 收窄成什么就发什么, 见 sdp 模块注释)
        let audio = peers.audio.and_then(|p| {
            ipcam_gst::sendable_audio_codec(&p.codec)
                .map(|codec| ipcam_gst::AudioDest {
                    addr: p.addr,
                    codec: AudioRtpCodec::new(
                        p.payload_type,
                        codec,
                        p.clock_rate_or(codec.clock_rate()),
                    ),
                })
                .or_else(|| {
                    warn!(codec = %p.codec, "answer picked an audio codec we cannot send, skip audio");
                    None
                })
        });
        let (has_audio, has_video) = (audio.is_some(), peers.video.is_some());
        Some(ipcam_gst::start_rtp_sender(ipcam_gst::RtpSendConfig {
            audio: audio.map(|d| (audio_src.clone(), d)),
            video: peers.video.map(|p| {
                let codec = VideoCodec::from_name(&p.codec);
                (
                    video_src.clone(),
                    ipcam_gst::RtpDest {
                        addr: p.addr,
                        codec: VideoRtpCodec::new(p.payload_type, codec, 90_000),
                        // 0 = 配置不限宽; 再按对端 answer fmtp 声明的解码
                        // 上限收紧 (只收不放), 门口机按 640 保守发
                        max_width: ipcam_sip::sdp::clamp_max_width(
                            (max_width > 0).then_some(max_width),
                            p.fmtp.as_deref(),
                        ),
                    },
                )
            }),
            audio_socket: has_audio.then(|| audio_sock.clone()),
            video_socket: has_video.then(|| video_sock.clone()),
        })?)
    };
    info!(
        recv_only,
        duration, "call established, playing peer media, waiting to hang up"
    );

    if duration > 0 {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = tokio::time::sleep(Duration::from_secs(duration)) => {}
        }
    } else {
        tokio::signal::ctrl_c().await.ok();
    }
    if let Some(sender) = sender {
        sender.stop();
    }
    if let Some(r) = receiver {
        r.stop();
    }
    dialog.bye_with_headers(None).await?;
    info!("BYE sent");
    Ok(())
}
