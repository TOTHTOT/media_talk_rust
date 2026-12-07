//! 标准媒体 SDP 与 ICE 属性的组装/解析.
//!
//! libnice 的 `nice_agent_generate_local_sdp` 只产出 ICE-only SDP
//! (`m=- ... ICE/SDP`). 本模块把 ICE 凭据/候选合并进标准 `m=video` /
//! `m=audio` 媒体段 (sigserver 直连与 SIP offer/answer 共用).
//!
//! 媒体编码固定与 `ipcam-gst::ice_media` 对齐:
//! - video: H264, payload 96, clock 90000
//! - audio: Opus, payload 111, clock 48000, channels 2

use crate::blob::IceBlob;

pub const VIDEO_PT: u8 = 96;
pub const VIDEO_CLOCK: u32 = 90000;
pub const AUDIO_PT: u8 = 111;
pub const AUDIO_CLOCK: u32 = 48000;
pub const AUDIO_CHANNELS: u8 = 2;

/// SDP 组装/解析错误.
#[derive(Debug, thiserror::Error)]
pub enum SdpError {
    #[error("ICE SDP is missing {0}")]
    MissingIce(&'static str),
    #[error("SDP has no {0} media section")]
    MissingMedia(&'static str),
    #[error("SDP has no usable ICE candidate for {0}")]
    MissingCandidate(&'static str),
}

/// 解析后的对端媒体 ICE 信息. 至少一路存在 (解析时校验).
#[derive(Debug)]
pub struct RemoteMedia {
    pub video: Option<IceBlob>,
    pub audio: Option<IceBlob>,
}

#[derive(Default)]
struct IcePart {
    ufrag: String,
    pwd: String,
    candidates: Vec<String>,
}

impl IcePart {
    fn is_complete(&self) -> bool {
        !self.ufrag.is_empty() && !self.pwd.is_empty()
    }
}

/// 把一路本端 ICE blob (libnice 生成) 包装成标准音视频 SDP.
///
/// `video_ice` 必填; `audio_ice` 为 None 时只输出 `m=video`.
pub fn build_offer(video_ice: &IceBlob, audio_ice: Option<&IceBlob>) -> Result<String, SdpError> {
    let video = parse_ice_blob(video_ice)?;
    let audio = audio_ice.map(parse_ice_blob).transpose()?;
    let session_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut sdp = String::new();
    push_line(&mut sdp, "v=0");
    push_line(&mut sdp, &format!("o=- {session_id} 2 IN IP4 127.0.0.1"));
    push_line(&mut sdp, "s=-");
    push_line(&mut sdp, "t=0 0");

    push_media(
        &mut sdp,
        "video",
        VIDEO_PT,
        "H264",
        VIDEO_CLOCK,
        None,
        &video,
    );
    if let Some(audio) = &audio {
        push_media(
            &mut sdp,
            "audio",
            AUDIO_PT,
            "opus",
            AUDIO_CLOCK,
            Some(AUDIO_CHANNELS),
            audio,
        );
    }
    Ok(sdp)
}

/// build_offer 的 IceBlob 包装: 调用点少一层 from_sdp 样板.
pub fn build_offer_blob(
    video_ice: &IceBlob,
    audio_ice: Option<&IceBlob>,
) -> Result<IceBlob, SdpError> {
    build_offer(video_ice, audio_ice).map(IceBlob::from_sdp)
}

/// 从对端标准媒体 SDP 中提取 video/audio 各自的 ICE 参数.
/// 至少一路带完整 ICE (ufrag+pwd+候选), 否则报错; 只有一路是正常情况.
pub fn parse_offer(sdp: &str) -> Result<RemoteMedia, SdpError> {
    let (session_attrs, sections) = split_sections(sdp);

    // 没有 ICE 的媒体段 (典型: answer 里被拒的 m=video 0) 直接跳过,
    // 只要另一路有完整 ICE 就继续. 之前这里对每个存在的段都 ? 传播,
    // 会把 "audio 有 ICE + video 被拒" 的合法 answer 整份判失败.
    let video = sections
        .iter()
        .find(|section| section.media == "video")
        .and_then(|section| extract_ice(&section.attrs, &session_attrs, "video").ok());
    let audio = sections
        .iter()
        .find(|section| section.media == "audio")
        .and_then(|section| extract_ice(&section.attrs, &session_attrs, "audio").ok());
    if video.is_none() && audio.is_none() {
        return Err(SdpError::MissingMedia("audio/video"));
    }

    Ok(RemoteMedia {
        video: video.map(|part| ice_only_blob(&part)),
        audio: audio.map(|part| ice_only_blob(&part)),
    })
}

/// 把本端 ICE 参数注入一份标准媒体 SDP (SIP offer/answer 文本).
///
/// 按 `m=video` / `m=audio` 段追加 `a=ice-ufrag` / `a=ice-pwd` /
/// `a=candidate` 行; 传入的 blob 必须有对应媒体段, 否则报错.
/// 文本统一输出 CRLF (SIP SDP 约定), 与 `ice_only_blob` 的 LF 不同.
pub fn append_ice(
    sdp: &str,
    video: Option<&IceBlob>,
    audio: Option<&IceBlob>,
) -> Result<String, SdpError> {
    let video = video.map(parse_ice_blob).transpose()?;
    let audio = audio.map(parse_ice_blob).transpose()?;
    if video.is_none() && audio.is_none() {
        return Err(SdpError::MissingMedia("audio/video"));
    }

    let mut out = String::with_capacity(sdp.len() + 1024);
    let mut current: Option<&str> = None;
    let mut seen_video = false;
    let mut seen_audio = false;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            // 上一个媒体段结束, 在下一段开始前追加它的 ICE 属性.
            push_section_ice(
                &mut out,
                current,
                &video,
                &audio,
                &mut seen_video,
                &mut seen_audio,
            );
            current = rest.split_whitespace().next();
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    push_section_ice(
        &mut out,
        current,
        &video,
        &audio,
        &mut seen_video,
        &mut seen_audio,
    );
    if video.is_some() && !seen_video {
        return Err(SdpError::MissingMedia("video"));
    }
    if audio.is_some() && !seen_audio {
        return Err(SdpError::MissingMedia("audio"));
    }
    Ok(out)
}

/// 本端某个媒体 (video/audio) 的默认 RTP 端点: 指定网卡上的首个 UDP
/// host 候选. 用于 SIP SDP 的 `m=` 端口 (ICE 失败回退普通 RTP 时复用).
pub fn media_endpoint(blob: &IceBlob, ip: std::net::IpAddr) -> Option<std::net::SocketAddr> {
    media_endpoint_for_component(blob, ip, 1)
}

/// 与 [`media_endpoint`] 相同, 但按 component 取端口:
/// RTP=1, RTCP=2. 非 mux 的 answer `a=rtcp` 用 component 2.
///
/// # Arguments
///
/// * `blob`: 本端 ICE blob (libnice 生成的 SDP 文本)
/// * `ip`: 要匹配的本机网卡地址
/// * `component`: 目标 component, 1 = RTP, 2 = RTCP
///
/// returns: Option<SocketAddr> — 该 component 的首个 UDP host 候选, 没有则 None
///
/// # Examples
///
/// ```
///
/// ```
pub fn media_endpoint_for_component(
    blob: &IceBlob,
    ip: std::net::IpAddr,
    component: u32,
) -> Option<std::net::SocketAddr> {
    blob.as_str().lines().find_map(|raw| {
        let fields: Vec<&str> = raw
            .trim()
            .strip_prefix("a=candidate:")?
            .split_whitespace()
            .collect();
        // foundation component transport priority addr port typ kind
        if fields.len() < 8
            || fields[1].parse::<u32>().ok() != Some(component)
            || fields[2] != "UDP"
            || fields[7] != "host"
        {
            return None;
        }
        let addr: std::net::IpAddr = fields[4].parse().ok()?;
        if addr != ip {
            return None;
        }
        Some(std::net::SocketAddr::new(addr, fields[5].parse().ok()?))
    })
}

fn push_section_ice(
    out: &mut String,
    media: Option<&str>,
    video: &Option<IcePart>,
    audio: &Option<IcePart>,
    seen_video: &mut bool,
    seen_audio: &mut bool,
) {
    let part = match media {
        Some("video") => {
            *seen_video = true;
            video.as_ref()
        }
        Some("audio") => {
            *seen_audio = true;
            audio.as_ref()
        }
        _ => None,
    };
    let Some(part) = part else { return };
    push_line(out, &format!("a=ice-ufrag:{}", part.ufrag));
    push_line(out, &format!("a=ice-pwd:{}", part.pwd));
    for candidate in &part.candidates {
        push_line(out, candidate);
    }
    push_line(out, "a=end-of-candidates");
}

struct Section {
    media: String,
    attrs: Vec<String>,
}

fn split_sections(sdp: &str) -> (Vec<String>, Vec<Section>) {
    let mut session_attrs = Vec::new();
    let mut sections = Vec::new();
    let mut current: Option<Section> = None;

    for raw in sdp.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            let media = rest
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            current = Some(Section {
                media,
                attrs: Vec::new(),
            });
        } else if line.starts_with("a=") {
            match current.as_mut() {
                Some(section) => section.attrs.push(line.to_string()),
                None => session_attrs.push(line.to_string()),
            }
        }
    }
    if let Some(section) = current {
        sections.push(section);
    }
    (session_attrs, sections)
}

fn extract_ice(
    attrs: &[String],
    session_attrs: &[String],
    what: &'static str,
) -> Result<IcePart, SdpError> {
    let mut part = IcePart::default();
    for line in attrs {
        apply_ice_line(&mut part, line);
    }
    // 会话级 ufrag/pwd 只在媒体段没有时兜底; 候选只在媒体段取.
    for line in session_attrs {
        apply_ice_credentials(&mut part, line, true);
    }
    if !part.is_complete() {
        return Err(SdpError::MissingIce(what));
    }
    if part.candidates.is_empty() {
        return Err(SdpError::MissingCandidate(what));
    }
    Ok(part)
}

/// 解析一行 ICE 属性; 本地 blob 和远端媒体段共用.
fn apply_ice_line(part: &mut IcePart, line: &str) {
    if apply_ice_credentials(part, line, false) {
        return;
    }
    if line.starts_with("a=candidate:")
        && candidate_component(line).is_none_or(|component| matches!(component, 1 | 2))
        && candidate_is_udp(line)
    {
        part.candidates.push(line.to_string());
    }
}

/// 解析 ufrag/pwd; 返回 false 表示这一行不是凭据.
fn apply_ice_credentials(part: &mut IcePart, line: &str, only_if_empty: bool) -> bool {
    if let Some(v) = line.strip_prefix("a=ice-ufrag:") {
        if !only_if_empty || part.ufrag.is_empty() {
            part.ufrag = v.trim().to_string();
        }
        return true;
    }
    if let Some(v) = line.strip_prefix("a=ice-pwd:") {
        if !only_if_empty || part.pwd.is_empty() {
            part.pwd = v.trim().to_string();
        }
        return true;
    }
    false
}

fn candidate_component(line: &str) -> Option<u32> {
    let rest = line.strip_prefix("a=candidate:")?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// 本端媒体链只跑 UDP; libnice 默认还会收集 ICE-TCP 候选, 把
/// `tcptype active/passive` 一起写进 SDP 会让对端去试本端并不消费的
/// TCP component, 增加无谓的失败路径.
fn candidate_is_udp(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("a=candidate:") else {
        return false;
    };
    rest.split_whitespace()
        .nth(2)
        .is_none_or(|transport| transport.eq_ignore_ascii_case("UDP"))
}

fn parse_ice_blob(blob: &IceBlob) -> Result<IcePart, SdpError> {
    let mut part = IcePart::default();
    for raw in blob.as_str().lines() {
        apply_ice_line(&mut part, raw.trim());
    }
    if !part.is_complete() {
        return Err(SdpError::MissingIce("local"));
    }
    if part.candidates.is_empty() {
        return Err(SdpError::MissingCandidate("local"));
    }
    Ok(part)
}

/// 重建 libnice 可直接喂入 `nice_agent_parse_remote_sdp` 的 ICE-only SDP.
///
/// 必须用 `\n` 分行: libnice 只按 `\n` 切分, 且候选行解析不做 trim,
/// CRLF 会让最后一个 token 变成 `host\r`, 类型判断失败.
fn ice_only_blob(part: &IcePart) -> IceBlob {
    // 与 libnice `nice_agent_generate_local_sdp` 的输出形状保持一致:
    // 只有 m=-/c=/a=ice-*/a=candidate, 不带 v=/o=/s=/t= 会话行.
    let (addr, port) = part
        .first_udp_candidate()
        .unwrap_or_else(|| ("0.0.0.0".to_string(), 9));
    let ipver = if addr.contains(':') { "IP6" } else { "IP4" };

    let mut lines = vec![
        format!("m=- {port} ICE/SDP"),
        format!("c=IN {ipver} {addr}"),
        format!("a=ice-ufrag:{}", part.ufrag),
        format!("a=ice-pwd:{}", part.pwd),
    ];
    lines.extend(part.candidates.iter().cloned());
    lines.push(String::new());
    IceBlob::from_sdp(lines.join("\n"))
}

impl IcePart {
    fn first_udp_candidate(&self) -> Option<(String, u16)> {
        let find = |component: Option<u32>| {
            self.candidates.iter().find_map(|line| {
                let fields: Vec<&str> = line
                    .strip_prefix("a=candidate:")?
                    .split_whitespace()
                    .collect();
                // foundation component transport priority addr port typ ...
                if fields.len() < 6 || fields[2] != "UDP" {
                    return None;
                }
                if component
                    .is_some_and(|component| fields[1].parse::<u32>().ok() != Some(component))
                {
                    return None;
                }
                let addr = fields[4].to_string();
                let port = fields[5].parse().ok()?;
                Some((addr, port))
            })
        };
        // m=- 行必须是 RTP component 1 的端口; 没有 1 时才退回第一个 UDP.
        find(Some(1)).or_else(|| find(None))
    }
}

fn push_media(
    sdp: &mut String,
    media: &str,
    pt: u8,
    encoding: &str,
    clock: u32,
    channels: Option<u8>,
    ice: &IcePart,
) {
    push_line(sdp, &format!("m={media} 9 RTP/AVP {pt}"));
    push_line(sdp, "c=IN IP4 0.0.0.0");
    let rtpmap = match channels {
        Some(channels) => format!("a=rtpmap:{pt} {encoding}/{clock}/{channels}"),
        None => format!("a=rtpmap:{pt} {encoding}/{clock}"),
    };
    push_line(sdp, &rtpmap);
    if media == "video" {
        push_line(sdp, &format!("a=fmtp:{pt} packetization-mode=1"));
    }
    push_line(sdp, &format!("a=ice-ufrag:{}", ice.ufrag));
    push_line(sdp, &format!("a=ice-pwd:{}", ice.pwd));
    for candidate in &ice.candidates {
        push_line(sdp, candidate);
    }
    push_line(sdp, "a=end-of-candidates");
}

fn push_line(sdp: &mut String, line: &str) {
    sdp.push_str(line);
    sdp.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL_ICE: &str = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        a=ice-ufrag:abcd\r\n\
        a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
        m=- 9 ICE/SDP\r\n\
        c=IN IP4 0.0.0.0\r\n\
        a=candidate:1 1 UDP 2015363327 192.168.2.109 65025 typ host\r\n\
        a=end-of-candidates\r\n";

    #[test]
    fn builds_media_sections_with_ice() {
        let ice = IceBlob::from_sdp(LOCAL_ICE.into());
        let sdp = build_offer(&ice, Some(&ice)).unwrap();
        assert!(sdp.contains("m=video 9 RTP/AVP 96"));
        assert!(sdp.contains("a=rtpmap:96 H264/90000"));
        assert!(sdp.contains("m=audio 9 RTP/AVP 111"));
        assert!(sdp.contains("a=rtpmap:111 opus/48000/2"));
        assert_eq!(sdp.matches("a=ice-ufrag:abcd").count(), 2);
        assert_eq!(sdp.matches("a=candidate:").count(), 2);
    }

    #[test]
    fn parses_remote_media_ice() {
        let ice = IceBlob::from_sdp(LOCAL_ICE.into());
        let sdp = build_offer(&ice, Some(&ice)).unwrap();
        let remote = parse_offer(&sdp).unwrap();
        let video = remote.video.expect("video section");
        assert!(video.as_str().contains("a=candidate:"));
        // libnice 按 "\n" 切分且不 trim, 重建的 ICE-only SDP 必须无 CR.
        assert!(!video.as_str().contains('\r'));
        let audio = remote.audio.expect("audio section");
        assert!(audio.as_str().contains("a=candidate:"));
        assert!(!audio.as_str().contains('\r'));
    }

    #[test]
    fn filters_tcp_candidates() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 192.168.2.109\r\n\
            s=-\r\n\
            c=IN IP4 192.168.2.109\r\n\
            t=0 0\r\n\
            m=audio 65025 RTP/AVP 96\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=ice-ufrag:abcd\r\n\
            a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
            a=candidate:1 1 UDP 2015363327 192.168.2.109 65025 typ host\r\n\
            a=candidate:2 1 TCP 1015021823 192.168.2.109 9 typ host tcptype active\r\n\
            a=end-of-candidates\r\n";
        let remote = parse_offer(sdp).unwrap();
        let audio = remote.audio.expect("audio ICE");
        assert!(audio.as_str().contains("UDP"));
        assert!(!audio.as_str().contains("TCP"));
    }

    #[test]
    fn parses_audio_ice_with_rejected_video() {
        // answer 里 video 被拒 (port 0) 且没有 ICE 属性; audio 仍有完整
        // ICE, 这份 SDP 是合法的, 不能因为 video 段没有 ICE 就整份失败.
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 192.168.2.109\r\n\
            s=-\r\n\
            c=IN IP4 192.168.2.109\r\n\
            t=0 0\r\n\
            m=audio 65025 RTP/AVP 96\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=ice-ufrag:abcd\r\n\
            a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
            a=candidate:1 1 UDP 2015363327 192.168.2.109 65025 typ host\r\n\
            a=end-of-candidates\r\n\
            m=video 0 RTP/AVP 96\r\n";
        let remote = parse_offer(sdp).unwrap();
        assert!(remote.audio.is_some());
        assert!(remote.video.is_none());
    }

    #[test]
    fn injects_ice_into_sip_media_sdp() {
        let ice = IceBlob::from_sdp(LOCAL_ICE.into());
        let with_ice = build_offer(&ice, Some(&ice)).unwrap();
        // 去掉 build_offer 自带的 ICE 行, 模拟一份普通 SIP offer.
        let plain: String = with_ice
            .lines()
            .filter(|l| !l.starts_with("a=ice-") && !l.starts_with("a=candidate:"))
            .map(|l| format!("{l}\r\n"))
            .collect();
        let out = append_ice(&plain, Some(&ice), Some(&ice)).unwrap();
        assert_eq!(out.matches("a=ice-ufrag:abcd").count(), 2);
        assert_eq!(out.matches("a=candidate:").count(), 2);
        // ICE 属性必须落在各自媒体段内 (video 段在 audio 段之前).
        let video_pos = out.find("m=video").unwrap();
        let audio_pos = out.find("m=audio").unwrap();
        let first_ufrag = out.find("a=ice-ufrag:abcd").unwrap();
        let last_ufrag = out.rfind("a=ice-ufrag:abcd").unwrap();
        assert!(video_pos < first_ufrag && first_ufrag < audio_pos);
        assert!(audio_pos < last_ufrag);
        // SIP 文本统一 CRLF, 且不能有 CRLF -> CR 的重复.
        assert!(out.contains("\r\n"));
        assert!(!out.contains("\r\r"));
    }

    #[test]
    fn media_endpoint_picks_udp_host_on_local_ip() {
        let ice = IceBlob::from_sdp(LOCAL_ICE.into());
        let ip = "192.168.2.109".parse().unwrap();
        assert_eq!(
            media_endpoint(&ice, ip),
            Some(std::net::SocketAddr::new(ip, 65025))
        );
        assert_eq!(media_endpoint(&ice, "192.168.2.110".parse().unwrap()), None);
    }

    #[test]
    fn missing_audio_is_allowed() {
        let ice = IceBlob::from_sdp(LOCAL_ICE.into());
        let sdp = build_offer(&ice, None).unwrap();
        assert!(!sdp.contains("m=audio"));
        let remote = parse_offer(&sdp).unwrap();
        assert!(remote.audio.is_none());
    }

    #[test]
    fn keeps_component2_candidates_and_endpoints() {
        let local = IceBlob::from_sdp(
            "m=- 0 ICE/SDP\n\
             c=IN IP4 192.168.2.109\n\
             a=ice-ufrag:abcd\n\
             a=ice-pwd:efghEFGHefghEFGHefgh\n\
             a=candidate:1 1 UDP 2015363327 192.168.2.109 5000 typ host\n\
             a=candidate:2 2 UDP 2015363326 192.168.2.109 5001 typ host\n"
                .into(),
        );
        let ip = "192.168.2.109".parse().unwrap();
        assert_eq!(
            media_endpoint(&local, ip),
            Some(std::net::SocketAddr::new(ip, 5000))
        );
        assert_eq!(
            media_endpoint_for_component(&local, ip, 2),
            Some(std::net::SocketAddr::new(ip, 5001))
        );

        let remote_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 192.168.2.109\r\n\
            s=-\r\n\
            c=IN IP4 192.168.2.109\r\n\
            t=0 0\r\n\
            m=audio 5000 RTP/AVP 96\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=ice-ufrag:abcd\r\n\
            a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
            a=candidate:1 1 UDP 2015363327 192.168.2.109 5000 typ host\r\n\
            a=candidate:2 2 UDP 2015363326 192.168.2.109 5001 typ host\r\n\
            a=end-of-candidates\r\n";
        let remote = parse_offer(remote_sdp).unwrap();
        let audio = remote.audio.expect("audio ICE");
        assert!(audio.as_str().contains(" 1 UDP "));
        assert!(audio.as_str().contains(" 2 UDP "));
    }
}
