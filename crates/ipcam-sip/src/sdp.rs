//! SDP offer/answer 类型化构造与解析 (基于 sdp-rs). 不手拼字符串,
//! `SessionDescription` 的 `Display`/`FromStr` 给 round-trip 保证.

use anyhow::{Result, anyhow};
use ipcam_core::{AudioCodec, VideoCodec};
use sdp_rs::lines::attribute::Rtpmap;
use sdp_rs::lines::common::{Addrtype, Nettype};
use sdp_rs::lines::connection::ConnectionAddress;
use sdp_rs::lines::media::{MediaType, ProtoType};
use sdp_rs::lines::{Attribute, Connection, Media, Origin, SessionName, Version};
use sdp_rs::{MediaDescription, SessionDescription, Time};
use std::net::{IpAddr, SocketAddr};
use tracing::info;
use vec1::vec1;

/// RFC 3551 静态 payload type; 与 `AudioCodec::static_pt` 的对应关系
/// 由 `pt_constants_match_static_pt` 守住
pub const PT_PCMU: u8 = 0;
pub const PT_PCMA: u8 = 8;
/// H264 视频走动态段 (96-127), 必须配 a=rtpmap + a=fmtp
pub const PT_H264: u8 = 96;
/// Opus 音频走动态段; ICE 媒体链 (nicesink/nicesrc) 固定用 111/48000/2
pub const PT_OPUS: u8 = 111;

/// 音视频通话 offer: 音频路 + H264 视频路.
pub fn build_av_offer(
    local_ip: IpAddr,
    audio_port: u16,
    video_port: u16,
    audio_pts: &[u8],
) -> SessionDescription {
    let mut sdp = build_audio_offer(local_ip, audio_port, audio_pts);
    sdp.media_descriptions.push(video_media_description(
        video_port,
        PT_H264,
        None,
        VideoCodec::H264,
        true,
    ));
    sdp
}

/// 视频媒体描述. offer/answer 结构相同, 只有 pt/codec/fmtp/方向不同.
/// `fmtp`: answer 传对端 offer 选中编码的 fmtp 参数原样回显 (packetization-mode
/// 等对端按 answer 理解收发模式, 不回显容易协商错位); 没传时用默认值.
///
/// 默认 H264 fmtp `profile-level-id=42e01f` 不写 packetization-mode = mode 0
/// (单 NAL 模式): 门口机 / 室内机的 RTP 接收器不认 FU-A 分片, 实测
/// Linphone mode 0 能出画面而 mode 1 黑屏. 代价是片源必须切成 < MTU 的
/// slice (rtp_send 的测试片源已按 slice-max-size=1300 重编码).
///
/// `sendrecv=false` 用于本端不能发送的视频编码: 仍然接收, 但 answer 必须
/// 写 `a=recvonly`, 不能假装 sendrecv. 当前 H264/H265 都有编码器, 正常
/// 走 sendrecv; AV1 等未支持编码会被协商层直接拒绝.
pub(crate) fn video_media_description(
    port: u16,
    pt: u8,
    fmtp: Option<&str>,
    codec: VideoCodec,
    sendrecv: bool,
) -> MediaDescription {
    let encoding_name = match codec {
        VideoCodec::H265 => "H265",
        _ => "H264",
    };
    let default_fmtp = match codec {
        VideoCodec::H265 => None,
        _ => Some("profile-level-id=42e01f"),
    };
    let fmtp_params = fmtp.or(default_fmtp);
    let mut attributes = vec![Attribute::Rtpmap(Rtpmap {
        payload_type: pt as u32,
        encoding_name: encoding_name.into(),
        clock_rate: 90000,
        encoding_params: None,
    })];
    if let Some(fmtp_params) = fmtp_params {
        attributes.push(Attribute::Other(
            "fmtp".into(),
            Some(format!("{pt} {fmtp_params}")),
        ));
    }
    attributes.push(if sendrecv {
        Attribute::Sendrecv
    } else {
        Attribute::Recvonly
    });
    MediaDescription {
        media: Media {
            media: MediaType::Video,
            port,
            num_of_ports: None,
            proto: ProtoType::RtpAvp,
            fmt: pt.to_string(),
        },
        info: None,
        connections: vec![],
        bandwidths: vec![],
        key: None,
        attributes,
    }
}

/// 音频通话 offer (单路 audio, sendrecv).
/// `local_ip`/`port` 是本端 RTP 收包地址, 必须是对端路由可达的 LAN
/// 地址 (同 SipClient 的 Contact), 不能是 127.0.0.1.
pub fn build_audio_offer(local_ip: IpAddr, port: u16, payload_types: &[u8]) -> SessionDescription {
    let mut sdp = session_skeleton(local_ip, "1");
    sdp.media_descriptions
        .push(audio_media_description(port, payload_types));
    sdp
}

/// 会话级骨架 (v/o/s/c/t 等), offer/answer 唯一差别是 origin 的
/// sess_version (answer 的要大于 offer 的).
pub(crate) fn session_skeleton(local_ip: IpAddr, sess_version: &str) -> SessionDescription {
    let addrtype = match local_ip {
        IpAddr::V4(_) => Addrtype::Ip4,
        IpAddr::V6(_) => Addrtype::Ip6,
    };
    SessionDescription {
        version: Version::V0,
        origin: Origin {
            username: "-".into(),
            sess_id: "1".into(),
            sess_version: sess_version.into(),
            nettype: Nettype::In,       // IN = Internet, 目前只有这一个合法值
            addrtype: addrtype.clone(), // IP4 / IP6
            unicast_address: local_ip,
        },
        session_name: SessionName::new("ipcam-sip".into()),
        session_info: None,
        uri: None,
        emails: vec![],
        phones: vec![],
        connection: Some(Connection {
            nettype: Nettype::In,
            addrtype,
            connection_address: ConnectionAddress {
                base: local_ip,
                ttl: None,
                numaddr: None,
            },
        }),
        bandwidths: vec![],
        times: vec1![Time {
            active: sdp_rs::lines::Active { start: 0, stop: 0 },
            repeat: vec![],
            zone: None,
        }],
        key: None,
        attributes: vec![],
        media_descriptions: vec![],
    }
}

/// 音频媒体描述: fmt 列出全部候选 pt + 每 pt 一条 rtpmap + ptime +
/// sendrecv. offer 传全部支持的 pt (对端从中挑一个 -- 只给一个就是
/// "没得挑, 不行就拒"), answer 只传选中的那个.
pub(crate) fn audio_media_description(port: u16, payload_types: &[u8]) -> MediaDescription {
    let fmt = payload_types
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let mut attributes: Vec<Attribute> = payload_types.iter().map(|&pt| audio_rtpmap(pt)).collect();
    attributes.push(Attribute::Ptime(20.0));
    attributes.push(Attribute::Sendrecv);
    MediaDescription {
        media: Media {
            media: MediaType::Audio,
            port,
            num_of_ports: None,
            proto: ProtoType::RtpAvp,
            fmt,
        },
        info: None,
        connections: vec![],
        bandwidths: vec![],
        key: None,
        attributes,
    }
}

/// 按协商出的编码构造音频媒体描述 (answer 只保留选中的一个 pt).
///
/// 不能按 pt 猜编码: 动态段 (96-127) 的同一个 pt 在不同对端可以是
/// 不同编码. Linphone 默认用 96 表示 Opus, 而静态表里 96 是未知,
/// 按 pt 生成会写出 `a=rtpmap:96 unknown/8000`, 对端直接解不了.
pub(crate) fn audio_media_description_for_codec(
    port: u16,
    pt: u8,
    codec: AudioCodec,
) -> MediaDescription {
    let attributes = vec![
        audio_rtpmap_for_codec(pt, codec),
        Attribute::Ptime(20.0),
        Attribute::Sendrecv,
    ];
    MediaDescription {
        media: Media {
            media: MediaType::Audio,
            port,
            num_of_ports: None,
            proto: ProtoType::RtpAvp,
            fmt: pt.to_string(),
        },
        info: None,
        connections: vec![],
        bandwidths: vec![],
        key: None,
        attributes,
    }
}

/// 按协商编码生成 rtpmap; Opus 固定 48kHz/2ch, G.711 固定 8kHz/mono,
/// 其余编码回落到静态表 (当前 SIP 音频白名单只有 G.711/Opus).
fn audio_rtpmap_for_codec(pt: u8, codec: AudioCodec) -> Attribute {
    match codec {
        AudioCodec::Opus => rtpmap_attribute(pt, "opus", 48_000, Some(2)),
        AudioCodec::G711A => rtpmap_attribute(pt, "PCMA", 8_000, None),
        AudioCodec::G711U => rtpmap_attribute(pt, "PCMU", 8_000, None),
        _ => audio_rtpmap(pt),
    }
}

/// 音频 pt → rtpmap 属性.
///
/// sdp-rs 0.2.1 的 `Rtpmap` Display 把 encoding_params 写成空格
/// (`opus/48000 2`), 非法; 带参数的 rtpmap 用 `Other` 原样输出.
fn audio_rtpmap(pt: u8) -> Attribute {
    if pt == PT_OPUS {
        rtpmap_attribute(pt, "opus", 48000, Some(2))
    } else {
        rtpmap_attribute(pt, codec_name(pt), 8000, None)
    }
}

/// 构造 a=rtpmap 属性; 带 encoding_params 时绕过 sdp-rs 的错误 Display.
pub(crate) fn rtpmap_attribute(
    pt: u8,
    name: &str,
    clock_rate: i32,
    encoding_params: Option<i32>,
) -> Attribute {
    match encoding_params {
        Some(params) => Attribute::Other(
            "rtpmap".into(),
            Some(format!("{pt} {name}/{clock_rate}/{params}")),
        ),
        None => Attribute::Rtpmap(Rtpmap {
            payload_type: pt as u32,
            encoding_name: name.into(),
            clock_rate,
            encoding_params: None,
        }),
    }
}

/// answer 里协商出的对端媒体信息 -- 拿到它就能往这个地址发/收 RTP.
/// 一条 m-line 的传输属性 (与编码协商分开).
///
/// `rtcp_mux=false` 且 `rtcp_port=Some(_)` 是手机/门口机默认的非 mux
/// 形态; `rtcp_mux=true` 时 RTCP 与 RTP 共用 component/端口.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransportSpec {
    pub mid: Option<String>,
    pub rtcp_mux: bool,
    pub rtcp_port: Option<u16>,
    pub rtcp_fb: Vec<RtcpFeedback>,
    /// `a=extmap:` 的原始值, 如 `1 urn:ietf:params:rtp-hdrext:sdes:mid`.
    /// 保留原文是为了 answer 能按 offer 的 ID/方向原样回写, 不重新编号.
    pub extmaps: Vec<String>,
    pub ssrc: Vec<u32>,
    /// 该 m-line 属于哪个 BUNDLE group (当前只认 "BUNDLE").
    pub bundle_group: Option<String>,
}

/// RFC 8843 BUNDLE 用来标识 RTP 包属于哪条 m-line 的 MID 扩展 URI.
pub const SDES_MID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";

/// 判断一条 extmap 原始值是否是 sdes:mid.
///
/// `a=extmap:` 的格式是 `<id>[/direction] <uri> [attributes]`, 所以 URI
/// 在空白分隔后的第二段. 只有 sdes:mid 需要镜像: 其他扩展 (transport-cc
/// 等) 本端没有实现, 回写会错误宣称支持.
pub fn extmap_is_sdes_mid(value: &str) -> bool {
    value
        .split_whitespace()
        .nth(1)
        .is_some_and(|uri| uri.eq_ignore_ascii_case(SDES_MID_URI))
}

/// 从 extmap 原始值取扩展 ID (`<id>` 或 `<id>/<direction>` 的前半段).
pub fn extmap_id(value: &str) -> Option<u32> {
    value
        .split_whitespace()
        .next()?
        .split('/')
        .next()?
        .parse()
        .ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpFeedback {
    pub payload_type: u8,
    /// 反馈类型原文, 如 "nack pli" / "ccm fir".
    pub feedback: String,
}

impl TransportSpec {
    /// 把传输属性追加到一条 MediaDescription; answer 生成时调用.
    pub fn apply_to(&self, media: &mut MediaDescription) {
        if let Some(mid) = &self.mid {
            media
                .attributes
                .push(Attribute::Other("mid".into(), Some(mid.clone())));
        }
        if self.rtcp_mux {
            media
                .attributes
                .push(Attribute::Other("rtcp-mux".into(), None));
        }
        if let Some(port) = self.rtcp_port {
            media
                .attributes
                .push(Attribute::Other("rtcp".into(), Some(port.to_string())));
        }
        for fb in &self.rtcp_fb {
            media.attributes.push(Attribute::Other(
                "rtcp-fb".into(),
                Some(format!("{} {}", fb.payload_type, fb.feedback)),
            ));
        }
        for extmap in &self.extmaps {
            media
                .attributes
                .push(Attribute::Other("extmap".into(), Some(extmap.clone())));
        }
        for ssrc in &self.ssrc {
            media
                .attributes
                .push(Attribute::Other("ssrc".into(), Some(ssrc.to_string())));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerMedia {
    pub addr: SocketAddr,
    pub payload_type: u8,
    pub codec: String,
    /// answer 选中编码的 a=rtpmap 时钟 (Hz). 0 = SDP 没写/无法解析.
    pub clock_rate: i32,
    /// answer 选中编码的 a=fmtp 参数 (不含 pt 前缀). H264 的
    /// profile-level-id 在这, 发送端可用它推对端解码上限
    pub fmtp: Option<String>,
    pub transport: TransportSpec,
}

impl PeerMedia {
    /// 把 answer `a=rtpmap` 解析出的 clock-rate 转成无符号值.
    ///
    /// 对端可能省略 rtpmap 或写出非法值, 解析后落在 0; 这种情况返回调用方
    /// 给出的编码默认时钟, 让媒体链仍能按标准时钟工作, 而不是把 0 传进
    /// rtpbin 导致 PTS 计算失败.
    pub fn clock_rate_or(&self, fallback: u32) -> u32 {
        if self.clock_rate > 0 {
            self.clock_rate as u32
        } else {
            fallback
        }
    }
}

/// offer 里声明的一个候选编码 (pt + 编码名 + 时钟 + 参数 + fmtp).
/// 顺序即对端偏好: m= 行的 fmt 列表按偏好降序排列 (RFC 3264),
/// 排前面的优先选.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferCodec {
    pub payload_type: u8,
    pub codec: String,
    /// rtpmap 时钟 (Hz). 0 = 未知 (规范外的 SDP).
    /// 注意同名编码不同时钟是两回事: telephone-event 常见 8000/48000
    /// 两种, opus 必须 48000 -- 只存编码名会把它们混为一谈
    pub clock_rate: i32,
    /// a=rtpmap 的编码参数 (通常是声道数, opus/48000/2 的 2)
    pub encoding_params: Option<i32>,
    /// a=fmtp 里该 pt 的编码参数 (不含 pt 前缀). answer 应回显选中
    /// 编码的 fmtp, 尤其是 H264 的 packetization-mode -- 不回显有些
    /// 对端按默认值理解, 协商错位
    pub fmtp: Option<String>,
}

/// offer 里解析出的本端媒体信息（用于构造 answer）.
/// `codecs` 是对端声明的全部候选编码 (按对端偏好排序), 调用方从
/// 中挑第一个自己支持的 -- 只看第一个就会把本来能谈的 G.711
/// 误判成 "不支持的编码" 而拒掉整路音频.
#[derive(Debug, Clone)]
pub struct OfferMedia {
    pub addr: IpAddr,
    pub port: u16,
    pub codecs: Vec<OfferCodec>,
    pub transport: TransportSpec,
}

/// offer 解析结果.
#[derive(Debug, Clone, Default)]
pub struct OfferMedias {
    pub audio: Option<OfferMedia>,
    pub video: Option<OfferMedia>,
}

/// 解析对端 (200 OK 或 18x) 带回的 SDP answer, 只取第一路媒体.
/// 音视频双路的场景用 `parse_answer_all`.
///
/// # Arguments
///
/// * `body`: SDP 文本字节
///
/// returns: Result<PeerMedia> — 对端媒体地址/pt/编码
///
/// # Examples
///
/// ```
///
/// ```
pub fn parse_answer(body: &[u8]) -> Result<PeerMedia> {
    let sdp = parse_sdp(body)?;
    let media = sdp
        .media_descriptions
        .first()
        .ok_or_else(|| anyhow!("answer has no media description"))?;
    peer_from_media(&sdp, media)
}

fn parse_sdp(body: &[u8]) -> Result<SessionDescription> {
    let text = std::str::from_utf8(body)?;
    SessionDescription::try_from(text).map_err(|e| anyhow!("invalid SDP: {e}"))
}

/// 按媒体类型分别提取 audio/video 两路. 两路都没有才算失败;
/// 只有一路是正常情况. offer/answer 的差别只在 from_media (offer 要
/// 全部候选编码, answer 取第一个).
fn parse_media_pair<T>(
    body: &[u8],
    what: &str,
    from_media: impl Fn(&SessionDescription, &MediaDescription) -> Result<T>,
) -> Result<(Option<T>, Option<T>)> {
    let sdp = parse_sdp(body)?;
    info!("{what} sdp:\n{sdp}");
    let mut audio = None;
    let mut video = None;
    for media in &sdp.media_descriptions {
        let parsed = from_media(&sdp, media)?;
        if media.media.media == MediaType::Audio {
            audio = Some(parsed);
        } else if media.media.media == MediaType::Video {
            video = Some(parsed);
        }
    }
    if audio.is_none() && video.is_none() {
        anyhow::bail!("{what} has no audio/video media");
    }
    Ok((audio, video))
}

/// 双路协商结果: audio/video 各自独立, 对端可能只接了一路
/// (比如老门禁没有摄像头, answer 里只有 m=audio).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerMedias {
    pub audio: Option<PeerMedia>,
    pub video: Option<PeerMedia>,
}

/// 解析 answer, 按媒体类型分别提取 audio/video 两路的协商结果.
///
/// # Arguments
///
/// * `body`: SDP 文本字节
///
/// returns: Result<PeerMedias> — 音视频协商结果
///
/// # Examples
///
/// ```
///
/// ```
pub fn parse_answer_all(body: &[u8]) -> Result<PeerMedias> {
    let (audio, video) = parse_media_pair(body, "answer", peer_from_media)?;
    Ok(PeerMedias { audio, video })
}

/// 解析 offer SDP, 按媒体类型提取 audio/video 两路的信息（用于构造 answer）.
///
/// # Arguments
///
/// * `body`: SDP 文本字节
///
/// returns: Result<OfferMedias> — offer 解析结果
///
/// # Examples
///
/// ```
///
/// ```
pub fn parse_offer_all(body: &[u8]) -> Result<OfferMedias> {
    let (audio, video) = parse_media_pair(body, "offer", offer_from_media)?;
    Ok(OfferMedias { audio, video })
}

fn offer_from_media(sdp: &SessionDescription, media: &MediaDescription) -> Result<OfferMedia> {
    Ok(OfferMedia {
        addr: media_ip(sdp.connection.as_ref(), media)?,
        port: media.media.port,
        codecs: parse_fmt_codecs(media)?,
        transport: transport_from_media(&sdp.attributes, media),
    })
}

fn other_value<'a>(attrs: &'a [Attribute], key: &str) -> Option<&'a str> {
    attrs.iter().find_map(|attr| match attr {
        Attribute::Other(name, Some(value)) if name == key => Some(value.as_str()),
        _ => None,
    })
}

/// 从一条 m-line + 会话属性解析传输信息; BUNDLE 归属需要 mid + 会话级
/// `a=group:BUNDLE`.
fn transport_from_media(session_attrs: &[Attribute], media: &MediaDescription) -> TransportSpec {
    let mid = other_value(&media.attributes, "mid")
        .map(str::trim)
        .filter(|mid| !mid.is_empty())
        .map(str::to_string);
    let rtcp_mux = media
        .attributes
        .iter()
        .any(|attr| matches!(attr, Attribute::Other(name, _) if name == "rtcp-mux"));
    let rtcp_port = other_value(&media.attributes, "rtcp")
        .and_then(|value| value.split_whitespace().next())
        .and_then(|port| port.parse::<u16>().ok());
    let rtcp_fb = media
        .attributes
        .iter()
        .filter_map(|attr| {
            let Attribute::Other(name, Some(value)) = attr else {
                return None;
            };
            if name != "rtcp-fb" {
                return None;
            }
            let mut parts = value.split_whitespace();
            let payload_type = parts.next()?.parse::<u8>().ok()?;
            let feedback = parts.collect::<Vec<_>>().join(" ");
            (!feedback.is_empty()).then_some(RtcpFeedback {
                payload_type,
                feedback,
            })
        })
        .collect();
    let extmaps = media
        .attributes
        .iter()
        .filter_map(|attr| {
            let Attribute::Other(name, Some(value)) = attr else {
                return None;
            };
            (name == "extmap")
                .then(|| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .collect();
    let ssrc = media
        .attributes
        .iter()
        .filter_map(|attr| {
            let Attribute::Other(name, Some(value)) = attr else {
                return None;
            };
            (name == "ssrc")
                .then(|| value.split_whitespace().next()?.parse::<u32>().ok())
                .flatten()
        })
        .collect();
    let bundle_group = mid.as_ref().and_then(|mid| {
        session_attrs.iter().find_map(|attr| {
            let Attribute::Other(name, Some(value)) = attr else {
                return None;
            };
            if name != "group" {
                return None;
            }
            let mut parts = value.split_whitespace();
            let semantics = parts.next()?;
            (semantics.eq_ignore_ascii_case("BUNDLE") && parts.any(|member| member == mid))
                .then(|| "BUNDLE".to_string())
        })
    });

    TransportSpec {
        mid,
        rtcp_mux,
        rtcp_port,
        rtcp_fb,
        extmaps,
        ssrc,
        bundle_group,
    }
}

/// 在 session 级写 `a=group:BUNDLE <mids>`; mids 为空时不写.
pub fn apply_bundle_group(sdp: &mut SessionDescription, semantics: &str, mids: &[String]) {
    if mids.is_empty() {
        return;
    }
    sdp.attributes.push(Attribute::Other(
        "group".into(),
        Some(format!("{} {}", semantics, mids.join(" "))),
    ));
}

/// 会话级/媒体级 c= 继承 (RFC 4566): 媒体级没带 c= 就用会话级的
fn media_ip(session_conn: Option<&Connection>, media: &MediaDescription) -> Result<IpAddr> {
    media
        .connections
        .first()
        .or(session_conn)
        .map(|c| c.connection_address.base)
        .ok_or_else(|| anyhow!("SDP has no connection address"))
}

/// 解析 m= 行 fmt 列表为候选编码列表, 顺序保持对端的偏好降序.
/// 空列表或非数字 pt 都报错.
fn parse_fmt_codecs(media: &MediaDescription) -> Result<Vec<OfferCodec>> {
    let codecs: Vec<OfferCodec> = media
        .media
        .fmt
        .split_whitespace()
        .map(|pt| {
            let payload_type: u8 = pt
                .parse()
                .map_err(|_| anyhow!("unsupported fmt list: {}", media.media.fmt))?;
            // 每个 pt 找它的 rtpmap (动态 pt >=96 必须有): 编码名/时钟/
            // 编码参数都从这来. 静态 pt 可以没有 rtpmap 行, 回退 RFC 3551
            // 静态表
            let rtpmap = media.attributes.iter().find_map(|a| match a {
                Attribute::Rtpmap(r) if r.payload_type == payload_type as u32 => Some(r),
                _ => None,
            });
            // 时钟: rtpmap 行里的必选值优先; 静态 pt 没写 rtpmap 行时
            // 查 RFC 3551 静态表 (时钟是编码的固有属性, 不是猜的)
            let (codec, clock_rate) = match rtpmap {
                Some(r) => (r.encoding_name.clone(), r.clock_rate),
                None => static_pt_info(payload_type)
                    .map(|(name, clock)| (name.to_string(), clock))
                    .unwrap_or_else(|| ("unknown".into(), 0)),
            };
            Ok(OfferCodec {
                payload_type,
                codec,
                clock_rate,
                encoding_params: rtpmap.and_then(|r| r.encoding_params),
                fmtp: resolve_fmtp(media, pt).map(str::to_string),
            })
        })
        .collect::<Result<_>>()?;
    if codecs.is_empty() {
        anyhow::bail!("m= line has no payload type");
    }
    Ok(codecs)
}

/// pt -> a=fmtp 参数: 取匹配 pt 的那条, 去掉 pt 前缀返回;
/// 该 pt 没有 fmtp 行返回 None.
fn resolve_fmtp<'a>(media: &'a MediaDescription, pt: &str) -> Option<&'a str> {
    media.attributes.iter().find_map(|a| match a {
        Attribute::Other(name, Some(value)) if name == "fmtp" => {
            let (prefix, params) = value.split_once(char::is_whitespace)?;
            (prefix == pt).then_some(params)
        }
        _ => None,
    })
}

/// 构造音视频通话的 SDP answer.
/// `selected_video_fmtp` 传对端 offer 里选中视频编码的 fmtp 参数
/// (回显, 见 `video_media_description`); 对端没带 fmtp 传 None.
///
/// # Arguments
///
/// * `local_ip`: 本机 IP
/// * `audio_port`: 本机音频 RTP 接收端口
/// * `video_port`: 本机视频 RTP 接收端口
/// * `selected_audio_pt`: 协商选中的音频 payload type
/// * `selected_video_pt`: 协商选中的视频 payload type
/// * `selected_video_fmtp`: 视频编码的 fmtp 参数 (可无)
///
/// returns: SessionDescription
///
/// # Examples
///
/// ```
///
/// ```
pub fn build_av_answer(
    local_ip: IpAddr,
    audio_port: u16,
    video_port: u16,
    selected_audio_pt: u8,
    selected_video_pt: u8,
    selected_video_fmtp: Option<&str>,
) -> SessionDescription {
    let mut sdp = build_audio_answer(local_ip, audio_port, selected_audio_pt);
    sdp.media_descriptions.push(video_media_description(
        video_port,
        selected_video_pt,
        selected_video_fmtp,
        VideoCodec::H264,
        true,
    ));
    sdp
}

fn build_audio_answer(local_ip: IpAddr, port: u16, selected_pt: u8) -> SessionDescription {
    // answer 的 sess_version 要大于 offer 的 ("1")
    let mut sdp = session_skeleton(local_ip, "2");
    sdp.media_descriptions
        .push(audio_media_description(port, &[selected_pt]));
    sdp
}

/// 从一路 MediaDescription 提取对端地址/编码. answer 每路只收窄到
/// 一个编码 (RFC 3264), 取 fmt 列表第一个.
fn peer_from_media(sdp: &SessionDescription, media: &MediaDescription) -> Result<PeerMedia> {
    let first = parse_fmt_codecs(media)?.remove(0);
    Ok(PeerMedia {
        addr: SocketAddr::new(media_ip(sdp.connection.as_ref(), media)?, media.media.port),
        payload_type: first.payload_type,
        codec: first.codec,
        clock_rate: first.clock_rate,
        fmtp: first.fmtp,
        transport: transport_from_media(&sdp.attributes, media),
    })
}

/// 从 H264 fmtp 的 profile-level-id 推对端解码上限对应的限宽 (像素).
/// level 字节 → 该 level 覆盖的典型分辨率宽度 (H.264 level 表的最大
/// 宏块数按常见档位折算: L1.x→QCIF, L2.x→CIF/D1, L3.1→720p, L4.x→1080p).
/// 没写 fmtp / 解析失败 / level ≥ 5.3 返回 None (不知道就不收紧).
///
/// 只用于向下收紧本端配置的发送宽度 (`clamp_max_width`), 永远不要
/// 用它放大 — 对端声明的能力可能虚标, 放宽的风险由配置项兜底
pub fn h264_recv_max_width(fmtp: Option<&str>) -> Option<u32> {
    let pli = fmtp?
        .split(';')
        .find_map(|p| p.trim().strip_prefix("profile-level-id="))?;
    if pli.len() != 6 {
        return None;
    }
    let level = u8::from_str_radix(&pli[4..6], 16).ok()?;
    Some(match level {
        10 | 11 => 176,      // QCIF
        12 | 13 | 20 => 352, // CIF
        21 => 704,           // 2CIF
        22 | 30 => 720,      // D1
        31 | 32 => 1280,     // 720p
        40..=42 => 1920,     // 1080p
        50..=52 => 3840,     // 4K
        _ => return None,    // 更高/未知 level: 不收窄
    })
}

/// 发送限宽: 配置上限与对端声明能力取小, 只收紧不放宽.
/// configured = None 表示配置不限; 对端没声明能力就用配置值
pub fn clamp_max_width(configured: Option<u32>, peer_fmtp: Option<&str>) -> Option<u32> {
    let max_width = h264_recv_max_width(peer_fmtp);
    info!(cfg_width = ?configured, width = ?max_width, ?peer_fmtp, "clamp ");
    match (configured, max_width) {
        (Some(c), Some(p)) => Some(c.min(p)),
        (Some(c), None) => Some(c),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// RFC 3551 静态 payload type 表: (编码名, 时钟 Hz). PCMA/PCMU 走
/// `AudioCodec` 的映射, 其余只列音频里常见的; 未分配的静态 pt 返回
/// None (没有 rtpmap 行时调用方报 "unknown"/0, 不猜).
/// 注意 G722 的时钟 RFC 3551 定死写 8000 (实际采样 16kHz, 历史上标错
/// 的值被标准化了), 这里返回的是写进 rtpmap 的那个值.
fn static_pt_info(payload_type: u8) -> Option<(&'static str, i32)> {
    match AudioCodec::from_static_pt(payload_type) {
        AudioCodec::Unknown => match payload_type {
            3 => Some(("GSM", 8000)),
            9 => Some(("G722", 8000)),
            18 => Some(("G729", 8000)),
            _ => None,
        },
        c => Some((c.rtpmap_name(), 8000)),
    }
}

/// 静态 pt 的编码名 (构造本端 SDP 用); 未知 pt 返回 "unknown"
fn codec_name(payload_type: u8) -> &'static str {
    static_pt_info(payload_type)
        .map(|(name, _)| name)
        .unwrap_or("unknown")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// PT_* 常量必须和 AudioCodec::static_pt 一致 (两处都是 RFC 3551 取值)
    #[test]
    fn pt_constants_match_static_pt() {
        assert_eq!(AudioCodec::G711U.static_pt(), Some(PT_PCMU));
        assert_eq!(AudioCodec::G711A.static_pt(), Some(PT_PCMA));
        assert_eq!(AudioCodec::from_static_pt(PT_PCMU), AudioCodec::G711U);
        assert_eq!(AudioCodec::from_static_pt(PT_PCMA), AudioCodec::G711A);
    }

    #[test]
    fn offer_roundtrip() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 11, 100));
        let offer = build_audio_offer(ip, 40000, &[PT_PCMU, PT_PCMA]);
        let text = offer.to_string();

        // 必须能被标准解析器读回来 (手拼字符串最容易死在这)
        let parsed = SessionDescription::try_from(text.as_str()).expect("offer must parse");
        let m = &parsed.media_descriptions[0];
        assert_eq!(m.media.port, 40000);
        assert_eq!(m.media.fmt, "0 8");
        assert!(
            text.contains("a=rtpmap:0 PCMU/8000") && text.contains("a=rtpmap:8 PCMA/8000"),
            "offer:\n{text}"
        );
        assert_eq!(
            parsed.connection.unwrap().connection_address.base,
            IpAddr::V4(Ipv4Addr::new(192, 168, 11, 100))
        );
        assert!(
            m.attributes.contains(&Attribute::Sendrecv),
            "offer must be sendrecv"
        );
    }

    #[test]
    fn opus_offer_roundtrip() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 11, 100));
        let offer = build_audio_offer(ip, 40000, &[PT_OPUS]).to_string();
        assert!(
            offer.contains("a=rtpmap:111 opus/48000/2"),
            "offer:\n{offer}"
        );
        let parsed = parse_offer_all(offer.as_bytes()).expect("opus offer must parse");
        let audio = parsed.audio.expect("audio offered");
        assert_eq!(audio.codecs[0].codec, "opus");
        assert_eq!(audio.codecs[0].clock_rate, 48000);
        assert_eq!(audio.codecs[0].encoding_params, Some(2));
    }

    #[test]
    fn av_offer_roundtrip() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 11, 100));
        let offer = build_av_offer(ip, 40000, 40002, &[PT_PCMU, PT_PCMA]);
        let text = offer.to_string();

        // 视频路的关键行必须原样出现在序列化结果里
        assert!(text.contains("m=video 40002 RTP/AVP 96"), "offer:\n{text}");
        assert!(text.contains("a=rtpmap:96 H264/90000"), "offer:\n{text}");
        assert!(
            text.contains("a=fmtp:96 profile-level-id="),
            "offer:\n{text}"
        );

        // 整体必须能被解析回来, 且两路齐全
        let parsed = SessionDescription::try_from(text.as_str()).expect("offer must parse");
        assert_eq!(parsed.media_descriptions.len(), 2);
        assert_eq!(parsed.media_descriptions[0].media.media, MediaType::Audio);
        assert_eq!(parsed.media_descriptions[1].media.media, MediaType::Video);
    }

    #[test]
    fn parse_answer_with_audio_and_video() {
        // 视频话机的典型 answer: 会话级 c=, 音频一路 + 视频一路
        let answer = concat!(
            "v=0\r\n",
            "o=doorphone 1 1 IN IP4 192.168.1.50\r\n",
            "s=call\r\n",
            "c=IN IP4 192.168.1.50\r\n",
            "t=0 0\r\n",
            "m=audio 30000 RTP/AVP 8\r\n",
            "a=rtpmap:8 PCMA/8000\r\n",
            "a=sendrecv\r\n",
            "m=video 30002 RTP/AVP 96\r\n",
            "a=rtpmap:96 H264/90000\r\n",
            "a=fmtp:96 profile-level-id=42e01f;packetization-mode=1\r\n",
            "a=sendrecv\r\n",
        );
        let peers = parse_answer_all(answer.as_bytes()).unwrap();
        let audio = peers.audio.expect("audio negotiated");
        let video = peers.video.expect("video negotiated");
        assert_eq!(audio.addr.port(), 30000);
        assert_eq!(audio.codec, "PCMA");
        assert_eq!(video.addr.port(), 30002);
        assert_eq!(video.payload_type, 96);
        assert_eq!(video.codec, "H264");
        // answer 里选中编码的 fmtp 要带上 (推对端解码上限用)
        assert_eq!(
            video.fmtp.as_deref(),
            Some("profile-level-id=42e01f;packetization-mode=1")
        );
        assert_eq!(audio.addr.ip(), video.addr.ip());
    }

    #[test]
    fn parse_answer_all_audio_only_is_ok() {
        // 老门禁没有摄像头: answer 只有 m=audio, 这是正常协商结果不是错误
        let answer = concat!(
            "v=0\r\n",
            "o=pbx 1 1 IN IP4 192.168.1.17\r\n",
            "s=call\r\n",
            "c=IN IP4 192.168.1.17\r\n",
            "t=0 0\r\n",
            "m=audio 18000 RTP/AVP 8\r\n",
        );
        let peers = parse_answer_all(answer.as_bytes()).unwrap();
        assert!(peers.audio.is_some());
        assert!(peers.video.is_none());
    }

    #[test]
    fn parse_typical_answer() {
        // 典型 PBX 回的 answer: session 级 c=, m= 不带 c=
        let answer = concat!(
            "v=0\r\n",
            "o=pbx 123 456 IN IP4 192.168.1.17\r\n",
            "s=call\r\n",
            "c=IN IP4 192.168.1.17\r\n",
            "t=0 0\r\n",
            "m=audio 18000 RTP/AVP 8\r\n",
            "a=rtpmap:8 PCMA/8000\r\n",
            "a=sendrecv\r\n",
        );
        let peer = parse_answer(answer.as_bytes()).unwrap();
        assert_eq!(
            peer,
            PeerMedia {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 17)), 18000),
                payload_type: 8,
                codec: "PCMA".into(),
                clock_rate: 8_000,
                fmtp: None,
                transport: Default::default(),
            }
        );
    }

    /// profile-level-id 的 level 字节 → 限宽档位: L3.1→720p, L2.2→D1,
    /// L1.0→QCIF; 带其他参数/畸形/缺省都不收紧
    #[test]
    fn h264_recv_max_width_from_level() {
        assert_eq!(
            h264_recv_max_width(Some("profile-level-id=42e01f")),
            Some(1280)
        );
        assert_eq!(
            h264_recv_max_width(Some("profile-level-id=42e01f;packetization-mode=1")),
            Some(1280)
        );
        assert_eq!(
            h264_recv_max_width(Some("profile-level-id=42c016")),
            Some(720)
        );
        assert_eq!(
            h264_recv_max_width(Some("profile-level-id=42e00a")),
            Some(176)
        );
        // 4K 档 + 未知/更高 level 不收窄
        assert_eq!(
            h264_recv_max_width(Some("profile-level-id=42e033")),
            Some(3840)
        );
        assert_eq!(h264_recv_max_width(Some("profile-level-id=42e03c")), None);
        assert_eq!(h264_recv_max_width(None), None);
        assert_eq!(h264_recv_max_width(Some("useinbandfec=1")), None);
        assert_eq!(h264_recv_max_width(Some("profile-level-id=zz")), None);
    }

    /// 限宽只收紧不放宽: 配置 640 + 对端 720p → 640; 配置不限 +
    /// 对端 D1 → 720; 两边都不限 → None
    #[test]
    fn clamp_max_width_only_tightens() {
        assert_eq!(
            clamp_max_width(Some(640), Some("profile-level-id=42e01f")),
            Some(640)
        );
        assert_eq!(
            clamp_max_width(None, Some("profile-level-id=42c016")),
            Some(720)
        );
        assert_eq!(
            clamp_max_width(Some(640), Some("profile-level-id=42c016")),
            Some(640)
        );
        assert_eq!(clamp_max_width(None, None), None);
        assert_eq!(clamp_max_width(Some(640), None), Some(640));
    }

    #[test]
    fn parse_answer_with_media_level_connection() {
        // m= 自带 c= 时优先于 session 级
        let answer = concat!(
            "v=0\r\n",
            "o=gw 1 1 IN IP4 10.0.0.1\r\n",
            "s=-\r\n",
            "c=IN IP4 10.0.0.1\r\n",
            "t=0 0\r\n",
            "m=audio 9000 RTP/AVP 0\r\n",
            "c=IN IP4 10.0.0.2\r\n",
        );
        let peer = parse_answer(answer.as_bytes()).unwrap();
        assert_eq!(
            peer.addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 9000)
        );
        // 静态 pt 无 rtpmap 时查表
        assert_eq!(peer.codec, "PCMU");
    }

    #[test]
    fn parse_offer_multi_pt_audio_keeps_all_candidates() {
        let offer = concat!(
            "v=0\r\n",
            "o=- 1790495688 1790495689 IN IP4 192.168.2.113\r\n",
            "s=-\r\n",
            "c=IN IP4 192.168.2.113\r\n",
            "t=0 0\r\n",
            "m=audio 13782 RTP/AVP 96 0 8 18 9 101 100\r\n",
            "a=sendrecv\r\n",
            "a=rtpmap:96 opus/48000/2\r\n",
            "a=fmtp:96 useinbandfec=1\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
            "a=rtpmap:8 PCMA/8000\r\n",
            "a=rtpmap:18 G729/8000\r\n",
            "a=fmtp:18 annexb=yes\r\n",
            "a=rtpmap:9 G722/8000\r\n",
            "a=rtpmap:101 telephone-event/48000\r\n",
            "a=rtpmap:100 telephone-event/8000\r\n",
        );
        let medias = parse_offer_all(offer.as_bytes()).unwrap();
        let audio = medias.audio.expect("audio offered");
        assert_eq!(audio.port, 13782);
        let names: Vec<&str> = audio.codecs.iter().map(|c| c.codec.as_str()).collect();
        assert_eq!(
            names,
            [
                "opus",
                "PCMU",
                "PCMA",
                "G729",
                "G722",
                "telephone-event",
                "telephone-event"
            ]
        );
        // fmtp 按 pt 各自归属: opus 的 useinbandfec, G729 的 annexb,
        // 没有 fmtp 行的 pt (PCMU/PCMA/G722/telephone-event) 是 None
        let fmtp_of = |pt: u8| {
            audio
                .codecs
                .iter()
                .find(|c| c.payload_type == pt)
                .and_then(|c| c.fmtp.as_deref())
        };
        assert_eq!(fmtp_of(96), Some("useinbandfec=1"));
        assert_eq!(fmtp_of(18), Some("annexb=yes"));
        assert_eq!(fmtp_of(8), None);
        assert_eq!(fmtp_of(9), None);
        // rtpmap 的时钟/编码参数: opus 是 48000/2声道, 两个
        // telephone-event 同名不同时钟 (48000 vs 8000) 必须区分开
        let codec_of = |pt: u8| audio.codecs.iter().find(|c| c.payload_type == pt).unwrap();
        assert_eq!(codec_of(96).clock_rate, 48000);
        assert_eq!(codec_of(96).encoding_params, Some(2));
        assert_eq!(codec_of(101).clock_rate, 48000);
        assert_eq!(codec_of(100).clock_rate, 8000);
        assert_eq!(codec_of(8).clock_rate, 8000);
        // 顺序即对端偏好, 调用方从前到后挑自己支持的 -> 8/PCMA 应可挑中
        let picked = audio
            .codecs
            .iter()
            .find(|c| c.codec == "PCMA" || c.codec == "PCMU")
            .expect("G.711 candidate must be selectable");
        assert_eq!(picked.payload_type, 0); // PCMU 排在 PCMA 前面
    }

    #[test]
    fn parse_offer_static_pt_without_rtpmap_uses_table() {
        let offer = concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 10.0.0.1\r\n",
            "s=-\r\n",
            "c=IN IP4 10.0.0.1\r\n",
            "t=0 0\r\n",
            "m=audio 9000 RTP/AVP 0 18\r\n",
        );
        let medias = parse_offer_all(offer.as_bytes()).unwrap();
        let audio = medias.audio.expect("audio offered");
        assert_eq!(audio.codecs[0].codec, "PCMU");
        assert_eq!(audio.codecs[0].clock_rate, 8000);
        assert_eq!(audio.codecs[0].encoding_params, None);
        assert_eq!(audio.codecs[1].codec, "G729");
        assert_eq!(audio.codecs[1].clock_rate, 8000);
    }

    #[test]
    fn parse_answer_rejects_garbage() {
        assert!(parse_answer(b"not sdp at all").is_err());
        // 没有 m= 行
        assert!(parse_answer(b"v=0\r\no=- 1 1 IN IP4 1.2.3.4\r\ns=-\r\nt=0 0\r\n").is_err());
    }

    #[test]
    fn parses_per_media_transport_phone_default() {
        let offer = concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 192.168.1.2\r\n",
            "s=-\r\n",
            "c=IN IP4 192.168.1.2\r\n",
            "t=0 0\r\n",
            "m=audio 6000 RTP/AVP 0\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
            "a=rtcp:6001\r\n",
            "a=sendrecv\r\n",
            "m=video 6200 RTP/AVP 96\r\n",
            "a=rtpmap:96 H264/90000\r\n",
            "a=rtcp:6201\r\n",
            "a=sendrecv\r\n",
        );
        let medias = parse_offer_all(offer.as_bytes()).unwrap();
        let audio = medias.audio.expect("audio");
        let video = medias.video.expect("video");
        assert!(!audio.transport.rtcp_mux);
        assert_eq!(audio.transport.rtcp_port, Some(6001));
        assert!(!video.transport.rtcp_mux);
        assert_eq!(video.transport.rtcp_port, Some(6201));
        assert_eq!(audio.transport.mid, None);
        assert_eq!(video.transport.bundle_group, None);
    }

    #[test]
    fn parses_mux_mid_bundle_and_rtcp_fb() {
        let offer = concat!(
            "v=0\r\n",
            "o=- 1 1 IN IP4 192.168.1.2\r\n",
            "s=-\r\n",
            "c=IN IP4 192.168.1.2\r\n",
            "t=0 0\r\n",
            "a=group:BUNDLE 0 1\r\n",
            "m=audio 5000 RTP/AVP 111\r\n",
            "a=mid:0\r\n",
            "a=rtcp-mux\r\n",
            "a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
            "a=rtcp-fb:111 nack pli\r\n",
            "a=ssrc:1234 cname:door\r\n",
            "m=video 5002 RTP/AVP 96\r\n",
            "a=mid:1\r\n",
            "a=rtcp-mux\r\n",
            "a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
            "a=rtcp-fb:96 ccm fir\r\n",
        );
        let medias = parse_offer_all(offer.as_bytes()).unwrap();
        let audio = medias.audio.expect("audio");
        let video = medias.video.expect("video");
        assert_eq!(audio.transport.mid.as_deref(), Some("0"));
        assert!(audio.transport.rtcp_mux);
        assert_eq!(audio.transport.bundle_group.as_deref(), Some("BUNDLE"));
        assert_eq!(
            audio.transport.rtcp_fb,
            vec![RtcpFeedback {
                payload_type: 111,
                feedback: "nack pli".into()
            }]
        );
        assert_eq!(
            audio.transport.extmaps,
            vec!["1 urn:ietf:params:rtp-hdrext:sdes:mid"]
        );
        assert!(extmap_is_sdes_mid(&audio.transport.extmaps[0]));
        assert_eq!(extmap_id(&audio.transport.extmaps[0]), Some(1));
        assert_eq!(audio.transport.ssrc, vec![1234]);
        assert_eq!(video.transport.mid.as_deref(), Some("1"));
        assert!(video.transport.rtcp_mux);
        assert_eq!(video.transport.bundle_group.as_deref(), Some("BUNDLE"));
        assert_eq!(
            video.transport.rtcp_fb,
            vec![RtcpFeedback {
                payload_type: 96,
                feedback: "ccm fir".into()
            }]
        );
        assert_eq!(
            video.transport.extmaps,
            vec!["1 urn:ietf:params:rtp-hdrext:sdes:mid"]
        );
    }

    #[test]
    fn applies_transport_attrs_to_answer_media() {
        let mut answer = build_av_answer(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
            40000,
            40002,
            PT_PCMU,
            PT_H264,
            None,
        );
        let spec = TransportSpec {
            mid: Some("0".into()),
            rtcp_mux: true,
            rtcp_fb: vec![RtcpFeedback {
                payload_type: 96,
                feedback: "nack pli".into(),
            }],
            extmaps: vec!["1 urn:ietf:params:rtp-hdrext:sdes:mid".into()],
            ..Default::default()
        };
        spec.apply_to(&mut answer.media_descriptions[0]);
        let text = answer.to_string();
        assert!(text.contains("a=mid:0"), "answer:\n{text}");
        assert!(text.contains("a=rtcp-mux"), "answer:\n{text}");
        assert!(
            text.contains("a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid"),
            "answer:\n{text}"
        );
        assert!(text.contains("a=rtcp-fb:96 nack pli"), "answer:\n{text}");
    }

    #[test]
    fn applies_non_mux_rtcp_port_and_bundle_group() {
        let mut answer = build_av_answer(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
            40000,
            40002,
            PT_PCMU,
            PT_H264,
            None,
        );
        let spec = TransportSpec {
            mid: Some("audio".into()),
            rtcp_port: Some(40001),
            ..Default::default()
        };
        spec.apply_to(&mut answer.media_descriptions[0]);
        apply_bundle_group(&mut answer, "BUNDLE", &["audio".into(), "video".into()]);
        let text = answer.to_string();
        assert!(text.contains("a=rtcp:40001"), "answer:\n{text}");
        assert!(!text.contains("a=rtcp-mux"), "answer:\n{text}");
        assert!(
            text.contains("a=group:BUNDLE audio video"),
            "answer:\n{text}"
        );
    }

    #[test]
    fn parses_real_1002_answer_non_mux_pcmu() {
        let answer = concat!(
            "v=0\r\n",
            "o=dnake 993882006 993882006 IN IP4 192.168.11.168\r\n",
            "s=dnake\r\n",
            "c=IN IP4 192.168.11.168\r\n",
            "t=0 0\r\n",
            "m=audio 6000 RTP/AVP 0 101\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
            "a=rtpmap:101 telephone-event/8000\r\n",
            "a=fmtp:101 0-11\r\n",
            "a=rtcp:6001\r\n",
            "a=sendrecv\r\n",
            "m=video 6200 RTP/AVP 96\r\n",
            "a=rtpmap:96 H264/90000\r\n",
            "a=fmtp:96 profile-level-id=42001F; packetization-mode=1\r\n",
            "a=ex_fmtp:96 2CIF=1\r\n",
            "a=rtcp:6201\r\n",
            "a=sendrecv\r\n",
        );
        let medias = parse_answer_all(answer.as_bytes()).unwrap();
        let audio = medias.audio.expect("audio");
        let video = medias.video.expect("video");
        assert_eq!(audio.codec, "PCMU");
        assert_eq!(audio.addr.port(), 6000);
        assert_eq!(audio.transport.rtcp_port, Some(6001));
        assert!(!audio.transport.rtcp_mux);
        assert_eq!(video.codec, "H264");
        assert_eq!(video.addr.port(), 6200);
        assert_eq!(video.transport.rtcp_port, Some(6201));
        assert!(!video.transport.rtcp_mux);
        assert_eq!(video.transport.bundle_group, None);
    }
}
