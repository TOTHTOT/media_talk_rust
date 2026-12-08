//! SIP + ICE 会话准备: 音频/可选视频 agent 收集/喂入/连通等待与 SDP 组装.
//!
//! SIP 路径的 ICE 使用标准媒体 SDP (`m=audio`/`m=video` 内嵌
//! `a=ice-ufrag`/`a=ice-pwd`/`a=candidate`), 对端不回 ICE 时由调用方
//! 回退普通 RTP. 音频必须协商成 Opus; 视频可选. payload type 按对端
//! offer/answer 动态取 (Linphone 默认 Opus 96, 本端 offer 用 111).

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use anyhow::{Context as _, Result};
use ipcam_core::{AudioCodec, AudioRtpCodec, VideoCodec, VideoRtpCodec};
use ipcam_gst::{RtpMid, VideoFrameSink};
use ipcam_ice::blob::IceBlob;
use ipcam_ice::sdp::{self, RemoteMedia};
use ipcam_ice::{IceAgent, IceConfig};
use ipcam_sip::negotiate;
use ipcam_sip::sdp::{OfferMedias, PT_H264, PT_OPUS, PeerMedias, extmap_id, extmap_is_sdes_mid};
use tracing::info;

use super::types::{CallConfig, RtpPorts};
use crate::media::{IceCallMedia, IceCodecs};

/// 建立阶段候选收集上限: 超时也接受已收集到的 host 候选, 不让 STUN
/// 不可达阻塞呼叫建立.
const GATHER_TIMEOUT: Duration = Duration::from_secs(3);
/// ICE 连通性检查上限.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 本端 agent 与 gather 结果. Drop 时关闭 agent (媒体句柄必须先停).
/// 音频 agent 必选; 对端 offer/answer 没有可用 H264 时视频 agent 为 None.
pub struct LocalIce {
    video_agent: Option<IceAgent>,
    audio_agent: Option<IceAgent>,
    pub video_blob: Option<IceBlob>,
    pub audio_blob: IceBlob,
    pub video_port: u16,
    pub audio_port: u16,
    /// 非 mux 时是 component 2 的实际端口; mux 时为 0.
    pub audio_rtcp_port: u16,
    pub video_rtcp_port: u16,
    /// 每条 m-line 是否走 rtcp-mux.
    pub audio_rtcp_mux: bool,
    pub video_rtcp_mux: bool,
    /// true = 音视频同一 ICE agent/5-tuple (真 BUNDLE).
    pub bundle: bool,
    /// BUNDLE offer 的 audio m-line MID 扩展; 非 BUNDLE/无 mid 时为 None.
    pub audio_mid: Option<RtpMid>,
    /// BUNDLE offer 的 video m-line MID 扩展; 非 BUNDLE/无视频时 None.
    pub video_mid: Option<RtpMid>,
    codecs: IceCodecs,
}

impl LocalIce {
    /// 写进 SIP SDP m= 行的接收端口 (也是 ICE 失败回退普通 RTP 的端口).
    /// 无视频 agent 时 video 为 0.
    pub fn ports(&self) -> RtpPorts {
        RtpPorts {
            audio: self.audio_port,
            video: self.video_port,
        }
    }

    /// answer 的 `a=rtcp` 端口; mux 时返回 None.
    pub fn audio_rtcp_endpoint(&self) -> Option<u16> {
        (!self.audio_rtcp_mux).then_some(self.audio_rtcp_port)
    }

    pub fn video_rtcp_endpoint(&self) -> Option<u16> {
        (!self.video_rtcp_mux).then_some(self.video_rtcp_port)
    }

    /// 把 ICE 属性注入普通 offer SDP.
    ///
    /// # Arguments
    ///
    /// * `plain`: 不带 ICE 属性的普通媒体 SDP
    ///
    /// returns: Result<String> — 带 ICE 凭据/候选和本端 RTCP 端口的 offer
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    pub fn offer_sdp(&self, plain: &str) -> Result<String> {
        let video = self
            .codecs
            .video
            .is_some()
            .then_some(self.video_blob.as_ref())
            .flatten();
        let sdp = sdp::append_ice(plain, video, Some(&self.audio_blob))?;
        Ok(inject_rtcp_ports(
            &sdp,
            self.audio_rtcp_endpoint(),
            self.video_rtcp_endpoint(),
        ))
    }

    /// 按对端 offer 构造带 ICE 的 answer. 音频必须协商成 Opus; 视频可选,
    /// 只有对端选了 H264/H265 且本端建了视频 agent 时才带 ICE.
    ///
    /// # Arguments
    ///
    /// * `offer`: 对端 offer 的解析结果
    /// * `local_ip`: 本机 IPv4, 用于 answer 的 c= 行
    ///
    /// returns: Result<Option<String>> — Some 为 answer SDP; 音频没有 Opus 时 None
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    pub fn answer_sdp(
        &mut self,
        offer: &OfferMedias,
        local_ip: Ipv4Addr,
    ) -> Result<Option<String>> {
        let (audio, video, answer) = negotiate::build_answer(
            offer,
            IpAddr::V4(local_ip),
            self.audio_port,
            self.video_port,
            ice_audio_pred,
            ice_video_pred,
        );
        let Some((audio_pt, AudioCodec::Opus)) = audio else {
            return Ok(None);
        };
        self.audio_mid = mid_ext_for(offer.audio.as_ref());
        self.video_mid = mid_ext_for(offer.video.as_ref());
        let video = match (&video, self.video_blob.as_ref()) {
            (Some((pt, codec @ (VideoCodec::H264 | VideoCodec::H265), _)), Some(_)) => {
                Some(VideoRtpCodec::new(
                    *pt,
                    *codec,
                    offer_clock_rate(offer.video.as_ref(), *pt, 90_000),
                ))
            }
            _ => None,
        };
        self.codecs = IceCodecs {
            audio: AudioRtpCodec::new(
                audio_pt,
                AudioCodec::Opus,
                offer_clock_rate(offer.audio.as_ref(), audio_pt, 48_000),
            ),
            video,
        };
        let video_blob = video
            .is_some()
            .then_some(self.video_blob.as_ref())
            .flatten();
        Ok(Some(sdp::append_ice(
            &answer,
            video_blob,
            Some(&self.audio_blob),
        )?))
    }

    /// 喂入对端标准媒体 SDP 中的 ICE 参数. 音频必须有; 视频只有在本端
    /// 启用了视频 agent 时才喂.
    ///
    /// # Arguments
    ///
    /// * `remote_text`: 对端 offer/answer 的 SDP 文本
    ///
    /// returns: Result<()>
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    pub async fn add_remote(&self, remote_text: &str) -> Result<()> {
        let remote = sdp::parse_offer(remote_text).context("parse remote ICE SDP")?;
        self.add_remote_media(&remote).await
    }

    async fn add_remote_media(&self, remote: &RemoteMedia) -> Result<()> {
        let audio = remote
            .audio
            .as_ref()
            .context("remote SDP has no audio ICE")?;
        self.audio_agent().add_remote(audio).await?;
        if self.bundle {
            // 真 BUNDLE: 音视频共用同一个 agent, 对端候选只喂一次.
            return Ok(());
        }
        if self.codecs.video.is_some()
            && let (Some(video), Some(agent)) = (remote.video.as_ref(), self.video_agent.as_ref())
        {
            agent.add_remote(video).await?;
        }
        Ok(())
    }

    /// 等已启用的媒体路 Connected (测试用; 生产路径由媒体管线先启动再等).
    ///
    /// # Arguments
    ///
    /// * 无: 使用内部 CONNECT_TIMEOUT
    ///
    /// returns: Result<(), ipcam_ice::IceError>
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    #[cfg(test)]
    pub async fn wait_connected(&self) -> Result<(), ipcam_ice::IceError> {
        let audio = self.audio_agent().wait_connected(CONNECT_TIMEOUT);
        if let Some(video) = self.video_agent.as_ref() {
            let (audio, video) = tokio::join!(audio, video.wait_connected(CONNECT_TIMEOUT),);
            audio?;
            video?;
        } else {
            audio.await?;
        }
        info!("SIP ICE connected");
        Ok(())
    }

    /// 覆盖协商出的 payload type (主叫在 answer 到达后调用).
    ///
    /// 非 BUNDLE 没有视频 agent 就表示本路不收视频; BUNDLE 下视频复用
    /// audio agent, `video_agent` 本来就是 None, 不能据此把视频编码删掉.
    pub fn set_codecs(&mut self, mut codecs: IceCodecs) {
        if self.video_agent.is_none() && !self.bundle {
            codecs.video = None;
        }
        self.codecs = codecs;
    }

    /// 起 nicesink/nicesrc 媒体管线 (agent 所有权移入媒体句柄).
    /// 未协商视频时视频 agent 在这里关闭, 不进媒体管线.
    ///
    /// # Arguments
    ///
    /// * `cfg`: 本机媒体源与视频限宽配置
    /// * `tap`: 视频帧回调 (RGBA 帧)
    ///
    /// returns: Result<IceCallMedia>
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    pub fn into_media(mut self, cfg: &CallConfig, tap: &VideoFrameSink) -> Result<IceCallMedia> {
        let audio = self
            .audio_agent
            .take()
            .context("audio ICE agent already taken")?;
        let video = if self.bundle {
            // BUNDLE: 视频复用 audio agent, 不单独持有视频 agent.
            if let Some(video) = self.video_agent.take() {
                video.close();
            }
            None
        } else if self.codecs.video.is_some() {
            self.video_agent.take()
        } else {
            if let Some(video) = self.video_agent.take() {
                video.close();
            }
            None
        };
        // MID 扩展只在 BUNDLE 单 5-tuple 下有意义; 非 BUNDLE 每路独立
        // 传输, 不需要也不应该给 RTP 头增加扩展.
        let (audio_mid, video_mid) = if self.bundle {
            (self.audio_mid.take(), self.video_mid.take())
        } else {
            (None, None)
        };
        Ok(IceCallMedia::start(
            video,
            audio,
            self.codecs,
            cfg,
            tap,
            self.audio_rtcp_mux,
            self.video_rtcp_mux,
            self.bundle,
            audio_mid,
            video_mid,
        )?)
    }

    #[cfg(test)]
    fn video_agent(&self) -> &IceAgent {
        self.video_agent.as_ref().expect("video ICE agent alive")
    }

    fn audio_agent(&self) -> &IceAgent {
        self.audio_agent.as_ref().expect("audio ICE agent alive")
    }
}

impl Drop for LocalIce {
    fn drop(&mut self) {
        if let Some(video) = self.video_agent.take() {
            video.close();
        }
        if let Some(audio) = self.audio_agent.take() {
            audio.close();
        }
    }
}

/// 建音频 agent, 需要视频时再建视频 agent, 并收集本地候选.
///
/// 音频 agent 必选; 视频 agent 可选 (Linphone Desktop 默认 audio-only).
/// 建失败或 gather 失败时, 已建 agent 随早期返回自动 Drop 关闭.
///
/// # Arguments
///
/// * `local_ip`: 本机 ICE 候选使用的 IPv4 地址
/// * `stun`: 可选 STUN 服务器 URI
/// * `controlling`: true = 主叫/offerer, false = 被叫/answerer
/// * `want_video`: 是否需要视频 agent/blob
/// * `audio_rtcp_mux`: 音频是否 RTCP mux
/// * `video_rtcp_mux`: 视频是否 RTCP mux
/// * `bundle`: true = 音视频共用一个 agent/5-tuple
///
/// returns: Result<LocalIce>
///
/// # Examples
///
/// ```
///
/// ```
// reason: ICE 准备参数是 SDP 协商的直接结果, 拆结构体会多一层映射.
#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    local_ip: Ipv4Addr,
    stun: Option<String>,
    controlling: bool,
    want_video: bool,
    audio_rtcp_mux: bool,
    video_rtcp_mux: bool,
    bundle: bool,
) -> Result<LocalIce> {
    let endpoint = |blob: &IceBlob, component: u32, what: &str| -> Result<u16> {
        sdp::media_endpoint_for_component(blob, IpAddr::V4(local_ip), component)
            .map(|addr| addr.port())
            .with_context(|| {
                format!(
                    "ICE has no {what} UDP host candidate (component {component}) on {local_ip}"
                )
            })
    };
    if bundle {
        // 真 BUNDLE: 一个 agent 收发音视频, 只 gather 一份候选. RTCP 必须
        // mux (offer 已校验); 若调用方传了非 mux, 用 component 2 兜底.
        let mux = audio_rtcp_mux && video_rtcp_mux;
        let agent = IceAgent::new(IceConfig {
            stun,
            controlling,
            components: u32::from(!mux) + 1,
        })?;
        let blob = agent
            .local_blob_within(GATHER_TIMEOUT)
            .await?
            .retain_local_interface(IpAddr::V4(local_ip));
        let port = endpoint(&blob, 1, "bundle")?;
        let rtcp_port = if mux {
            0
        } else {
            endpoint(&blob, 2, "bundle RTCP")?
        };
        info!(
            port,
            rtcp_port, mux, "SIP ICE BUNDLE local candidates gathered"
        );
        return Ok(LocalIce {
            video_agent: None,
            audio_agent: Some(agent),
            video_blob: want_video.then(|| blob.clone()),
            audio_blob: blob,
            video_port: port,
            audio_port: port,
            audio_rtcp_port: rtcp_port,
            video_rtcp_port: rtcp_port,
            audio_rtcp_mux: mux,
            video_rtcp_mux: mux,
            bundle: true,
            audio_mid: None,
            video_mid: None,
            codecs: IceCodecs {
                audio: AudioRtpCodec::new(PT_OPUS, AudioCodec::Opus, 48_000),
                video: want_video.then_some(VideoRtpCodec::new(PT_H264, VideoCodec::H264, 90_000)),
            },
        });
    }

    let audio_components = u32::from(!audio_rtcp_mux) + 1;
    let video_components = u32::from(!video_rtcp_mux) + 1;
    let audio_agent = IceAgent::new(IceConfig {
        stun: stun.clone(),
        controlling,
        components: audio_components,
    })?;
    let video_agent = if want_video {
        Some(IceAgent::new(IceConfig {
            stun,
            controlling,
            components: video_components,
        })?)
    } else {
        None
    };
    let (audio_blob, video_blob) = if let Some(video_agent) = video_agent.as_ref() {
        let (audio, video) = tokio::try_join!(
            audio_agent.local_blob_within(GATHER_TIMEOUT),
            video_agent.local_blob_within(GATHER_TIMEOUT),
        )?;
        (
            audio.retain_local_interface(IpAddr::V4(local_ip)),
            Some(video.retain_local_interface(IpAddr::V4(local_ip))),
        )
    } else {
        (
            audio_agent
                .local_blob_within(GATHER_TIMEOUT)
                .await?
                .retain_local_interface(IpAddr::V4(local_ip)),
            None,
        )
    };
    let audio_port = endpoint(&audio_blob, 1, "audio")?;
    let audio_rtcp_port = if audio_rtcp_mux {
        0
    } else {
        endpoint(&audio_blob, 2, "audio RTCP")?
    };
    let video_port = match video_blob.as_ref() {
        Some(blob) => endpoint(blob, 1, "video")?,
        None => 0,
    };
    let video_rtcp_port = match video_blob.as_ref() {
        Some(blob) if !video_rtcp_mux => endpoint(blob, 2, "video RTCP")?,
        _ => 0,
    };
    info!(
        video_port,
        audio_port,
        audio_rtcp_port,
        video_rtcp_port,
        audio_rtcp_mux,
        video_rtcp_mux,
        "SIP ICE local candidates gathered"
    );
    Ok(LocalIce {
        video_agent,
        audio_agent: Some(audio_agent),
        video_blob,
        audio_blob,
        video_port,
        audio_port,
        audio_rtcp_port,
        video_rtcp_port,
        audio_rtcp_mux,
        video_rtcp_mux,
        bundle: false,
        audio_mid: None,
        video_mid: None,
        codecs: IceCodecs {
            audio: AudioRtpCodec::new(PT_OPUS, AudioCodec::Opus, 48_000),
            video: want_video.then_some(VideoRtpCodec::new(PT_H264, VideoCodec::H264, 90_000)),
        },
    })
}

/// 对端 answer 是否协商出可用的 Opus (视频可选).
///
/// # Arguments
///
/// * `peers`: 解析后的对端 answer
///
/// returns: Option<IceCodecs> — 音频不是 Opus 时 None
///
/// # Examples
///
/// ```
///
/// ```
pub fn answer_supports_ice(peers: &PeerMedias) -> Option<IceCodecs> {
    let audio = peers.audio.as_ref()?;
    if audio.addr.port() == 0
        || !audio.codec.eq_ignore_ascii_case("opus")
        || audio.clock_rate_or(48_000) != 48_000
    {
        return None;
    }
    let video = peers.video.as_ref().and_then(|p| {
        if p.addr.port() == 0 {
            return None;
        }
        let codec = VideoCodec::from_name(&p.codec);
        matches!(codec, VideoCodec::H264 | VideoCodec::H265).then_some(VideoRtpCodec::new(
            p.payload_type,
            codec,
            p.clock_rate_or(90_000),
        ))
    });
    Some(IceCodecs {
        audio: AudioRtpCodec::new(
            audio.payload_type,
            AudioCodec::Opus,
            audio.clock_rate_or(48_000),
        ),
        video,
    })
}

/// 对端 offer 是否含 ICE 媒体链可用的 Opus (视频可选).
///
/// 动态段 PT 不能写死: Linphone 默认 Opus 是 96, 本端 offer 用 111.
///
/// # Arguments
///
/// * `offer`: 解析后的对端 offer
///
/// returns: Option<IceCodecs> — 没有 Opus 时 None
///
/// # Examples
///
/// ```
///
/// ```
pub fn offer_supports_ice(offer: &OfferMedias) -> Option<IceCodecs> {
    let audio = offer.audio.as_ref().and_then(|m| {
        if m.port == 0 {
            return None;
        }
        m.codecs
            .iter()
            .find(|c| c.codec.eq_ignore_ascii_case("opus") && c.clock_rate == 48_000)
            .map(|c| AudioRtpCodec::new(c.payload_type, AudioCodec::Opus, c.clock_rate as u32))
    })?;
    let video = offer.video.as_ref().filter(|m| m.port != 0).and_then(|m| {
        let (pt, codec, _fmtp) = negotiate::pick_video(offer, ice_video_pred)?;
        let clock_rate = m
            .codecs
            .iter()
            .find(|c| c.payload_type == pt)
            .and_then(|c| (c.clock_rate > 0).then_some(c.clock_rate as u32))
            .unwrap_or(90_000);
        Some(VideoRtpCodec::new(pt, codec, clock_rate))
    });
    Some(IceCodecs { audio, video })
}

/// ICE 音频协商谓词: 只接受 Opus.
pub fn ice_audio_pred(name: &str) -> Option<AudioCodec> {
    name.eq_ignore_ascii_case("opus")
        .then_some(AudioCodec::Opus)
}

/// ICE 视频协商谓词: 接受 H264/H265.
fn ice_video_pred(name: &str) -> Option<VideoCodec> {
    match VideoCodec::from_name(name) {
        vc @ (VideoCodec::H264 | VideoCodec::H265) => Some(vc),
        _ => None,
    }
}

/// 把 offer 里影响传输的属性镜像到 answer.
///
/// 当前 agent 只有 component 1; 如果 offer 声明了 `a=rtcp-mux` 而
/// answer 不回, Linphone 会为 RTCP 建 component 2, 连通检查可能永远
/// 等不到该 component, 表现为 ICE 不 Connected 或没有媒体. 单 m-line
/// 也回 `a=mid`, 避免部分实现对 BUNDLE offer 的 answer 校验过严.
///
/// # Arguments
///
/// * `answer`: 本端生成的 answer SDP
/// * `offer_text`: 对端原始 offer SDP, 用于提取 mid/mux/group
/// * `audio_rtcp`: 非 mux 时本端音频 RTCP 端口, mux 传 None
/// * `video_rtcp`: 非 mux 时本端视频 RTCP 端口, mux 传 None
/// * `bundle`: true = answer 写 a=group:BUNDLE + a=mid
///
/// returns: String — 补好传输属性的 answer SDP
///
/// # Examples
///
/// ```
///
/// ```
pub fn mirror_offer_transport_attrs(
    answer: &str,
    offer_text: &str,
    audio_rtcp: Option<u16>,
    video_rtcp: Option<u16>,
    bundle: bool,
) -> String {
    let transport = parse_offer_transport(offer_text);
    inject_answer_transport_attrs(answer, &transport, audio_rtcp, video_rtcp, bundle)
}

/// 按已解析的 offer transport 给普通 RTP answer 补 `a=rtcp-mux` /
/// `a=rtcp:<port>`; 与 ICE 路径共用同一套注入规则.
///
/// # Arguments
///
/// * `answer`: 本端生成的 answer SDP
/// * `offer`: 已解析的对端 offer
/// * `audio_rtcp`: 非 mux 时本端音频 RTCP 端口, mux 传 None
/// * `video_rtcp`: 非 mux 时本端视频 RTCP 端口, mux 传 None
///
/// returns: String — 补好传输属性的 answer SDP
///
/// # Examples
///
/// ```
///
/// ```
pub fn answer_transport_attrs(
    answer: &str,
    offer: &OfferMedias,
    audio_rtcp: Option<u16>,
    video_rtcp: Option<u16>,
) -> String {
    let media = |media: Option<&ipcam_sip::sdp::OfferMedia>| MediaTransport {
        mid: media.and_then(|media| media.transport.mid.clone()),
        rtcp_mux: media.is_some_and(|media| media.transport.rtcp_mux),
        extmaps: media
            .map(|media| media.transport.extmaps.clone())
            .unwrap_or_default(),
        rtcp_fb: media
            .map(|media| {
                media
                    .transport
                    .rtcp_fb
                    .iter()
                    .map(|fb| (fb.payload_type, fb.feedback.clone()))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let transport = OfferTransport {
        audio: media(offer.audio.as_ref()),
        video: media(offer.video.as_ref()),
        bundle_mids: None,
    };
    inject_answer_transport_attrs(answer, &transport, audio_rtcp, video_rtcp, false)
}

/// 往 offer 的 m=audio/video 后插入本地 `a=rtcp:<port>`.
/// mux 时传 None, 不写. 普通 RTP 与 ICE 共用.
pub(super) fn inject_rtcp_ports(sdp: &str, audio: Option<u16>, video: Option<u16>) -> String {
    if audio.is_none() && video.is_none() {
        return sdp.to_string();
    }
    let mut out = String::with_capacity(sdp.len() + 64);
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("m=audio")
            && let Some(port) = audio
        {
            out.push_str(&format!("a=rtcp:{port}\r\n"));
        } else if line.starts_with("m=video")
            && let Some(port) = video
        {
            out.push_str(&format!("a=rtcp:{port}\r\n"));
        }
    }
    out
}

/// 一条 m-line 的传输属性.
#[derive(Default, Clone)]
struct MediaTransport {
    mid: Option<String>,
    rtcp_mux: bool,
    /// offer 原始 extmap 值 (不含 `a=extmap:` 前缀).
    extmaps: Vec<String>,
    /// offer 的 rtcp-fb: (payload type, 反馈名).
    rtcp_fb: Vec<(u8, String)>,
}

/// offer 里与本端传输相关的属性, 按 m-line 分开.
#[derive(Default)]
struct OfferTransport {
    audio: MediaTransport,
    video: MediaTransport,
    /// `a=group:BUNDLE` 的 mid 列表; 没写 group 时为 None.
    bundle_mids: Option<Vec<String>>,
}

/// 从原始 offer 提取每条 m-line 的 mid/rtcp-mux 和 BUNDLE 组.
///
/// 只解析传输相关属性, 不依赖完整 SDP 类型; 这样普通 RTP 和 ICE answer
/// 可以共用同一套镜像规则, 避免 mux/BUNDLE 判定分散在调用点.
///
/// # Arguments
///
/// * `offer_text`: 对端原始 offer SDP
///
/// returns: OfferTransport — 音频/视频传输属性 + BUNDLE mid 列表
///
/// # Examples
///
/// ```
///
/// ```
fn parse_offer_transport(offer_text: &str) -> OfferTransport {
    let mut sections: Vec<(String, MediaTransport)> = Vec::new();
    let mut current: Option<(String, MediaTransport)> = None;
    let mut bundle_mids: Option<Vec<String>> = None;
    for raw in offer_text.lines() {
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
            current = Some((media, MediaTransport::default()));
        } else if let Some(mids) = line.strip_prefix("a=group:BUNDLE")
            && current.is_none()
        {
            bundle_mids = Some(
                mids.split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            );
        } else if let Some(mid) = line.strip_prefix("a=mid:")
            && let Some((_, current)) = current.as_mut()
        {
            current.mid = Some(mid.trim().to_string());
        } else if line.eq_ignore_ascii_case("a=rtcp-mux")
            && let Some((_, current)) = current.as_mut()
        {
            current.rtcp_mux = true;
        } else if let Some(value) = line.strip_prefix("a=extmap:")
            && let Some((_, current)) = current.as_mut()
        {
            current.extmaps.push(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("a=rtcp-fb:")
            && let Some((_, current)) = current.as_mut()
        {
            let mut parts = value.split_whitespace();
            let Some(pt) = parts.next().and_then(|pt| pt.parse::<u8>().ok()) else {
                continue;
            };
            let feedback = parts.collect::<Vec<_>>().join(" ");
            if !feedback.is_empty() {
                current.rtcp_fb.push((pt, feedback));
            }
        }
    }
    if let Some(section) = current {
        sections.push(section);
    }

    let find = |media: &str| {
        sections
            .iter()
            .find(|(name, _)| name == media)
            .map(|(_, transport)| transport.clone())
            .unwrap_or_default()
    };
    OfferTransport {
        audio: find("audio"),
        video: find("video"),
        bundle_mids,
    }
}

/// offer 是否要求真 BUNDLE: 有 `a=group:BUNDLE`, 音视频两条 m-line 都在
/// 组里, 都声明 rtcp-mux, 且都协商了 sdes:mid 扩展. 本端 BUNDLE 路径要求
/// RTCP 与 RTP 同一 transport; 缺 mid 扩展时无法按 RFC 8843 分流, 回退为
/// 分开的 5-tuple 更安全.
pub fn offer_requests_bundle(offer_text: &str) -> bool {
    let transport = parse_offer_transport(offer_text);
    let Some(mids) = transport.bundle_mids.as_ref() else {
        return false;
    };
    let (Some(audio), Some(video)) = (transport.audio.mid.as_ref(), transport.video.mid.as_ref())
    else {
        return false;
    };
    let has_mid_ext = |media: &MediaTransport| {
        media
            .extmaps
            .iter()
            .any(|extmap| extmap_is_sdes_mid(extmap))
    };
    transport.audio.rtcp_mux
        && transport.video.rtcp_mux
        && has_mid_ext(&transport.audio)
        && has_mid_ext(&transport.video)
        && mids.iter().any(|mid| mid == audio)
        && mids.iter().any(|mid| mid == video)
}

/// 从 offer 的 rtpmap 读取指定 PT 的 clock-rate; 缺失/非法时用默认值.
fn offer_clock_rate(media: Option<&ipcam_sip::sdp::OfferMedia>, pt: u8, fallback: u32) -> u32 {
    media
        .and_then(|media| media.codecs.iter().find(|codec| codec.payload_type == pt))
        .and_then(|codec| (codec.clock_rate > 0).then_some(codec.clock_rate as u32))
        .unwrap_or(fallback)
}

/// 从一条 offer m-line 提取 BUNDLE 需要的 MID 扩展参数.
///
/// 只有同时有 `a=mid` 和 sdes:mid extmap 才返回 Some; ID 用 offer 的
/// 原值, 保证 answer 与 RTP 头里的扩展 ID 一致.
fn mid_ext_for(media: Option<&ipcam_sip::sdp::OfferMedia>) -> Option<RtpMid> {
    let media = media?;
    let mid = media.transport.mid.as_deref()?;
    let extmap = media
        .transport
        .extmaps
        .iter()
        .find(|extmap| extmap_is_sdes_mid(extmap))?;
    let id = extmap_id(extmap).filter(|id| *id > 0)?;
    Some(RtpMid {
        id,
        mid: mid.to_string(),
    })
}

/// 按 offer transport 给 answer 逐条 m-line 补 mid/mux/rtcp/BUNDLE.
///
/// 非 mux 写本端 `a=rtcp:<port>`, mux 只写 `a=rtcp-mux`; BUNDLE 时在
/// 第一条 m-line 前插入 `a=group:BUNDLE`, 让 answer 的声明和实际
/// 单 5-tuple 媒体管线一致.
///
/// # Arguments
///
/// * `answer`: 本端生成的 answer SDP
/// * `transport`: 从 offer 提取的传输属性
/// * `audio_rtcp`: 非 mux 时本端音频 RTCP 端口
/// * `video_rtcp`: 非 mux 时本端视频 RTCP 端口
/// * `bundle`: true = 写 a=group:BUNDLE
///
/// returns: String — 补好传输属性的 answer SDP
///
/// # Examples
///
/// ```
///
/// ```
fn inject_answer_transport_attrs(
    answer: &str,
    transport: &OfferTransport,
    audio_rtcp: Option<u16>,
    video_rtcp: Option<u16>,
    bundle: bool,
) -> String {
    if transport.audio.mid.is_none()
        && transport.video.mid.is_none()
        && transport.audio.extmaps.is_empty()
        && transport.video.extmaps.is_empty()
        && transport.audio.rtcp_fb.is_empty()
        && transport.video.rtcp_fb.is_empty()
        && !transport.audio.rtcp_mux
        && !transport.video.rtcp_mux
        && audio_rtcp.is_none()
        && video_rtcp.is_none()
        && !bundle
    {
        return answer.to_string();
    }

    // 非 BUNDLE: 本端 audio/video 各用一个独立 ICE agent + 独立 5-tuple,
    // 无法把 video 塞进 audio 的 BUNDLE transport; answer 明确不写
    // `a=group:BUNDLE`, 让对端对两条 m-line 各走各的 ICE.
    // BUNDLE: 单 agent/session, answer 写回 group + mid, 端口相同.
    // 被拒的 m-line (answer 端口 0) 不放进 BUNDLE group: 它没有媒体
    // transport, 留在 group 里会让对端等一条永远不会通的流.
    let accepted = |media: &str| answer_accepts_media(answer, media);
    let bundle_mids: Vec<&str> = if bundle {
        [
            (transport.audio.mid.as_deref(), accepted("m=audio")),
            (transport.video.mid.as_deref(), accepted("m=video")),
        ]
        .into_iter()
        .filter_map(|(mid, accepted)| accepted.then_some(mid).flatten())
        .collect()
    } else {
        Vec::new()
    };
    // BUNDLE 的两条 m-line 必须都声明 sdes:mid; 若 offer 只在其中一条写了,
    // 用同一条镜像到另一条, 避免 answer 自己造出半套 BUNDLE 声明.
    let bundle_mid_ext = if bundle {
        transport
            .audio
            .extmaps
            .iter()
            .chain(transport.video.extmaps.iter())
            .find(|extmap| extmap_is_sdes_mid(extmap))
            .cloned()
    } else {
        None
    };
    let mut out = String::with_capacity(answer.len() + 128);
    let mut wrote_group = false;
    for raw in answer.lines() {
        let line = raw.trim_end_matches('\r');
        if !wrote_group && !bundle_mids.is_empty() && line.starts_with("m=") {
            out.push_str(&format!("a=group:BUNDLE {}\r\n", bundle_mids.join(" ")));
            wrote_group = true;
        }
        out.push_str(line);
        out.push_str("\r\n");
        if line.starts_with("m=audio") {
            push_media_transport_attrs(
                &mut out,
                &transport.audio,
                audio_rtcp,
                answer_payload_type(line),
                bundle,
                bundle_mid_ext.as_deref(),
            );
        } else if line.starts_with("m=video") {
            push_media_transport_attrs(
                &mut out,
                &transport.video,
                video_rtcp,
                answer_payload_type(line),
                bundle,
                bundle_mid_ext.as_deref(),
            );
        }
    }
    out
}

/// answer 是否接受某路媒体 (对应 m= 行端口大于 0).
fn answer_accepts_media(answer: &str, media_prefix: &str) -> bool {
    answer.lines().any(|raw| {
        let line = raw.trim_end_matches('\r');
        line.starts_with(media_prefix) && answer_payload_type(line).is_some()
    })
}

/// answer m= 行选中的 payload type; 端口 0 (拒路) 或格式异常返回 None.
fn answer_payload_type(line: &str) -> Option<u8> {
    let mut parts = line.strip_prefix("m=")?.split_whitespace();
    parts.next()?; // media
    let port = parts.next()?.parse::<u16>().ok()?;
    parts.next()?; // proto
    (port > 0)
        .then(|| parts.next()?.parse::<u8>().ok())
        .flatten()
}

/// answer 是否回写该 rtcp-fb.
///
/// 只回本端确实能处理的反馈: rtpsession 收到 PLI/FIR 会向上游发
/// GstForceKeyUnit, 让编码器立刻出 IDR; 通用 NACK/REMB 等没有重传或
/// 拥塞控制实现, 回写会误导对端.
fn supported_rtcp_fb(feedback: &str) -> bool {
    matches!(
        feedback.to_ascii_lowercase().as_str(),
        "nack pli" | "ccm fir"
    )
}

fn push_media_transport_attrs(
    out: &mut String,
    transport: &MediaTransport,
    rtcp_port: Option<u16>,
    selected_pt: Option<u8>,
    bundle: bool,
    bundle_mid_ext: Option<&str>,
) {
    if let Some(mid) = transport.mid.as_deref() {
        out.push_str(&format!("a=mid:{mid}\r\n"));
    }
    if transport.rtcp_mux {
        out.push_str("a=rtcp-mux\r\n");
    } else if let Some(port) = rtcp_port {
        out.push_str(&format!("a=rtcp:{port}\r\n"));
    }
    if selected_pt.is_none() {
        return;
    }
    // sdes:mid 只在真 BUNDLE 下有意义; 非 BUNDLE 每路独立传输, answer
    // 不应协商一个实际不会写进 RTP 头的扩展.
    if bundle {
        let mut wrote_mid_ext = false;
        for extmap in &transport.extmaps {
            if extmap_is_sdes_mid(extmap) {
                out.push_str(&format!("a=extmap:{extmap}\r\n"));
                wrote_mid_ext = true;
            }
        }
        if !wrote_mid_ext && let Some(extmap) = bundle_mid_ext {
            out.push_str(&format!("a=extmap:{extmap}\r\n"));
        }
    }
    if let Some(pt) = selected_pt {
        for (fb_pt, feedback) in &transport.rtcp_fb {
            if *fb_pt == pt && supported_rtcp_fb(feedback) {
                out.push_str(&format!("a=rtcp-fb:{pt} {feedback}\r\n"));
            }
        }
    }
}

/// 喂入对端 ICE -> 起媒体 -> 等连通. 先起 media 再等, 保证 nicesink/
/// nicesrc 已接管 component I/O (部分平台靠它们推进连通检查). 连通超时
/// 不阻断 (后续连通后自动开始收发); 组件 Failed 或喂入失败则停媒体并报错.
pub async fn activate(
    mut local: LocalIce,
    remote_sdp: &str,
    cfg: &CallConfig,
    tap: &VideoFrameSink,
    codecs: IceCodecs,
) -> Result<IceCallMedia> {
    local.set_codecs(codecs);
    local.add_remote(remote_sdp).await?;
    let media = local.into_media(cfg, tap)?;
    match media.wait_connected(CONNECT_TIMEOUT).await {
        Ok(()) => info!("SIP ICE media connected"),
        Err(ipcam_ice::IceError::Timeout(_)) => {
            let (
                audio_state,
                audio_pair,
                audio_rtcp_pair,
                video_state,
                video_pair,
                video_rtcp_pair,
            ) = media.debug_state().await;
            tracing::warn!(
                ?audio_state,
                ?audio_pair,
                ?audio_rtcp_pair,
                ?video_state,
                ?video_pair,
                ?video_rtcp_pair,
                "ICE not connected yet, media keeps trying in background"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(media)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipcam_sip::sdp::{PT_H264, PT_OPUS, PT_PCMA, PT_PCMU, build_av_offer, parse_offer_all};

    /// 给测试 offer 加 a=group:BUNDLE + 每段 a=mid + a=rtcp-mux.
    fn add_bundle_attrs(sdp: &str) -> String {
        let mut out = String::with_capacity(sdp.len() + 128);
        for raw in sdp.lines() {
            let line = raw.trim_end_matches('\r');
            out.push_str(line);
            out.push_str("\r\n");
            if line.starts_with("t=") {
                out.push_str("a=group:BUNDLE 0 1\r\n");
            } else if line.starts_with("m=audio") {
                out.push_str(
                    "a=mid:0\r\na=rtcp-mux\r\n\
                     a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
                );
            } else if line.starts_with("m=video") {
                out.push_str(
                    "a=mid:1\r\na=rtcp-mux\r\n\
                     a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
                );
            }
        }
        out
    }

    /// 真实 Linphone BUNDLE offer 片段: 即使开了 rtcp-mux, 媒体段里
    /// 仍带 component 2 候选; 单 component agent 必须能喂入.
    const LINPHONE_BUNDLE_OFFER: &str = "v=0\r\n\
        o=- 1 1 IN IP4 192.168.11.17\r\n\
        s=Talk\r\n\
        c=IN IP4 192.168.11.17\r\n\
        t=0 0\r\n\
        a=ice-ufrag:3cd27131\r\n\
        a=ice-pwd:2b931e6a1f5b806a3d96f528\r\n\
        a=group:BUNDLE as vs\r\n\
        m=audio 52251 RTP/AVP 96\r\n\
        a=rtpmap:96 opus/48000/2\r\n\
        a=rtcp-mux\r\n\
        a=mid:as\r\n\
        a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
        a=candidate:1 1 UDP 2130706303 192.168.11.17 52251 typ host\r\n\
        a=candidate:1 2 UDP 2130706302 192.168.11.17 52252 typ host\r\n\
        m=video 52253 RTP/AVP 97\r\n\
        a=rtpmap:97 H264/90000\r\n\
        a=fmtp:97 profile-level-id=42801F\r\n\
        a=rtcp-mux\r\n\
        a=mid:vs\r\n\
        a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
        a=candidate:2 1 UDP 2130706303 192.168.11.17 52253 typ host\r\n\
        a=candidate:2 2 UDP 2130706302 192.168.11.17 52254 typ host\r\n";

    /// 只有音频的 Linphone 风格 offer: Opus 动态 PT 96, 不带视频.
    fn audio_only_offer(ip: Ipv4Addr, port: u16) -> String {
        format!(
            "v=0\r\n\
             o=- 1 1 IN IP4 {ip}\r\n\
             s=-\r\n\
             c=IN IP4 {ip}\r\n\
             t=0 0\r\n\
             m=audio {port} RTP/AVP 96\r\n\
             a=rtpmap:96 opus/48000/2\r\n\
             a=fmtp:96 useinbandfec=1\r\n\
             a=sendrecv\r\n"
        )
    }

    /// SIP offer/answer 的 ICE 属性注入与回读: 双向都是 Opus(111)+H264(96),
    /// 且每路媒体各有独立 ufrag/候选.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sip_ice_offer_answer_roundtrip() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let offerer = match prepare(ip, None, true, true, true, true, false).await {
            Ok(local) => local,
            Err(_) => return, // libnice 不可用
        };
        let plain = build_av_offer(
            IpAddr::V4(ip),
            offerer.audio_port,
            offerer.video_port,
            &[PT_PCMU, PT_PCMA, PT_OPUS],
        )
        .to_string();
        let offer = offerer.offer_sdp(&plain).expect("offer SDP");
        let parsed_offer = parse_offer_all(offer.as_bytes()).expect("parse offer");
        let offer_codecs = offer_supports_ice(&parsed_offer).expect("offer ICE codecs");
        assert_eq!(offer_codecs.audio.pt, PT_OPUS);
        assert_eq!(offer_codecs.video.map(|v| v.pt), Some(PT_H264));
        let offer_ice = ipcam_ice::sdp::parse_offer(&offer).expect("offer ICE");
        assert!(offer_ice.video.is_some() && offer_ice.audio.is_some());

        let mut answerer = match prepare(ip, None, false, true, true, true, false).await {
            Ok(local) => local,
            Err(_) => return,
        };
        let answer = answerer
            .answer_sdp(&parsed_offer, ip)
            .expect("answer build")
            .expect("ICE answer");
        let parsed_answer =
            ipcam_sip::sdp::parse_answer_all(answer.as_bytes()).expect("parse answer");
        let answer_codecs = answer_supports_ice(&parsed_answer).expect("answer ICE codecs");
        assert_eq!(answer_codecs.audio.pt, PT_OPUS);
        assert_eq!(answer_codecs.video.map(|v| v.pt), Some(PT_H264));
        assert_eq!(parsed_answer.audio.as_ref().unwrap().payload_type, PT_OPUS);
        assert_eq!(parsed_answer.video.as_ref().unwrap().payload_type, PT_H264);
        let answer_ice = ipcam_ice::sdp::parse_offer(&answer).expect("answer ICE");
        assert!(answer_ice.video.is_some() && answer_ice.audio.is_some());
    }

    /// 两个本端 agent 通过 SIP offer/answer 交换 ICE 参数后能真正连通.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sip_ice_two_endpoints_connect() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let offerer = match prepare(ip, None, true, true, true, true, false).await {
            Ok(local) => local,
            Err(_) => return, // libnice 不可用
        };
        let plain = build_av_offer(
            IpAddr::V4(ip),
            offerer.audio_port,
            offerer.video_port,
            &[PT_PCMU, PT_PCMA, PT_OPUS],
        )
        .to_string();
        let offer = offerer.offer_sdp(&plain).expect("offer SDP");
        let parsed_offer = parse_offer_all(offer.as_bytes()).expect("parse offer");

        let mut answerer = match prepare(ip, None, false, true, true, true, false).await {
            Ok(local) => local,
            Err(_) => return,
        };
        let answer = answerer
            .answer_sdp(&parsed_offer, ip)
            .expect("answer build")
            .expect("ICE answer");

        // 本测试不建媒体管线, 用 attach_recv 接管两路 component I/O
        // (部分平台/libnice 版本不开接管则连通检查不推进).
        let (a, b, c, d) = tokio::join!(
            offerer.video_agent().attach_recv(|_| {}),
            offerer.audio_agent().attach_recv(|_| {}),
            answerer.video_agent().attach_recv(|_| {}),
            answerer.audio_agent().attach_recv(|_| {}),
        );
        a.expect("offerer video attach");
        b.expect("offerer audio attach");
        c.expect("answerer video attach");
        d.expect("answerer audio attach");

        let (a, b) = tokio::join!(offerer.add_remote(&answer), answerer.add_remote(&offer),);
        a.expect("offerer add_remote");
        b.expect("answerer add_remote");
        let (a, b) = tokio::join!(offerer.wait_connected(), answerer.wait_connected());
        a.expect("offerer connected");
        b.expect("answerer connected");
    }

    #[test]
    fn mirrors_offer_transport_attrs_into_answer() {
        let offer = "v=0\r\n\
            a=group:BUNDLE as vs\r\n\
            m=audio 60656 RTP/AVP 96\r\n\
            a=mid:as\r\n\
            a=rtcp-mux\r\n\
            m=video 60658 RTP/AVP 96\r\n\
            a=mid:vs\r\n";
        let answer = "v=0\r\n\
            c=IN IP4 192.168.11.17\r\n\
            t=0 0\r\n\
            m=audio 40000 RTP/AVP 96\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=ice-ufrag:local\r\n\
            m=video 0 RTP/AVP 96\r\n\
            a=rtpmap:96 AV1/90000\r\n";
        let out = mirror_offer_transport_attrs(answer, offer, None, Some(40003), false);
        assert!(
            !out.contains("a=group:BUNDLE"),
            "separate ICE agents must not claim BUNDLE:\n{out}"
        );
        assert!(out.contains("a=mid:as"), "answer:\n{out}");
        assert!(out.contains("a=mid:vs"), "answer:\n{out}");
        assert_eq!(
            out.matches("a=rtcp-mux").count(),
            1,
            "only the audio m-line offered mux:\n{out}"
        );
        let audio_pos = out.find("m=audio").expect("audio m-line");
        let mux_pos = out.find("a=rtcp-mux").expect("audio mux");
        let video_pos = out.find("m=video").expect("video m-line");
        assert!(
            audio_pos < mux_pos && mux_pos < video_pos,
            "mux must stay on the audio m-line:\n{out}"
        );
        let rtcp_pos = out.find("a=rtcp:40003").expect("video a=rtcp");
        assert!(
            rtcp_pos > video_pos,
            "non-mux video must get a=rtcp after m=video:\n{out}"
        );
        assert!(out.contains("a=rtpmap:96 opus/48000/2"), "answer:\n{out}");
    }

    /// 声明了 group:BUNDLE + mux 但没有 sdes:mid 的 offer 不可信:
    /// answer 不能单方面补扩展, 回退为分开的 transport.
    #[test]
    fn bundle_offer_without_mid_extmap_falls_back() {
        let offer = "v=0\r\n\
            a=group:BUNDLE as vs\r\n\
            m=audio 60656 RTP/AVP 111\r\n\
            a=mid:as\r\n\
            a=rtcp-mux\r\n\
            m=video 60656 RTP/AVP 97\r\n\
            a=mid:vs\r\n\
            a=rtcp-mux\r\n";
        assert!(!offer_requests_bundle(offer));
    }

    /// BUNDLE answer 必须回写 sdes:mid, 且只为选中的 PT 回写能处理的
    /// rtcp-fb; 否则 Linphone 会认为 BUNDLE 协商不完整.
    #[test]
    fn bundle_answer_mirrors_mid_extmap_and_rtcp_fb() {
        let offer = "v=0\r\n\
            a=group:BUNDLE as vs\r\n\
            m=audio 60656 RTP/AVP 111\r\n\
            a=mid:as\r\n\
            a=rtcp-mux\r\n\
            a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
            a=rtcp-fb:111 nack pli\r\n\
            m=video 60656 RTP/AVP 97\r\n\
            a=mid:vs\r\n\
            a=rtcp-mux\r\n\
            a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
            a=rtcp-fb:97 nack pli\r\n\
            a=rtcp-fb:97 ccm fir\r\n";
        let answer = "v=0\r\n\
            c=IN IP4 192.168.11.17\r\n\
            t=0 0\r\n\
            m=audio 40000 RTP/AVP 111\r\n\
            a=rtpmap:111 opus/48000/2\r\n\
            m=video 40000 RTP/AVP 97\r\n\
            a=rtpmap:97 H264/90000\r\n";
        let out = mirror_offer_transport_attrs(answer, offer, None, None, true);
        assert_eq!(
            out.matches("a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid")
                .count(),
            2,
            "both m-lines need sdes:mid:\n{out}"
        );
        assert!(
            out.contains("a=rtcp-fb:111 nack pli"),
            "audio feedback missing:\n{out}"
        );
        assert!(
            out.contains("a=rtcp-fb:97 nack pli") && out.contains("a=rtcp-fb:97 ccm fir"),
            "video feedback missing:\n{out}"
        );
    }

    /// Linphone Desktop 风格: audio-only + Opus 动态 PT 96.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sip_ice_audio_only_opus_pt_96_roundtrip() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let offerer = match prepare(ip, None, true, false, true, true, false).await {
            Ok(local) => local,
            Err(_) => return, // libnice 不可用
        };
        let plain = audio_only_offer(ip, offerer.audio_port);
        let offer = offerer.offer_sdp(&plain).expect("offer SDP");
        let parsed_offer = parse_offer_all(offer.as_bytes()).expect("parse offer");
        let offer_codecs = offer_supports_ice(&parsed_offer).expect("audio-only ICE offer");
        assert_eq!(offer_codecs.audio.pt, 96);
        assert_eq!(offer_codecs.video.map(|v| v.pt), None);
        let offer_ice = ipcam_ice::sdp::parse_offer(&offer).expect("offer ICE");
        assert!(offer_ice.audio.is_some());
        assert!(offer_ice.video.is_none());

        let mut answerer = match prepare(ip, None, false, false, true, true, false).await {
            Ok(local) => local,
            Err(_) => return,
        };
        let answer = answerer
            .answer_sdp(&parsed_offer, ip)
            .expect("answer build")
            .expect("ICE answer");
        assert!(answer.contains("m=audio"), "answer:\n{answer}");
        assert!(
            answer.contains("a=rtpmap:96 opus/48000/2"),
            "answer:\n{answer}"
        );
        assert!(!answer.contains("m=video"), "answer:\n{answer}");
        let parsed_answer =
            ipcam_sip::sdp::parse_answer_all(answer.as_bytes()).expect("parse answer");
        let answer_codecs = answer_supports_ice(&parsed_answer).expect("audio-only ICE answer");
        assert_eq!(answer_codecs.audio.pt, 96);
        assert_eq!(answer_codecs.video.map(|v| v.pt), None);
        let answer_ice = ipcam_ice::sdp::parse_offer(&answer).expect("answer ICE");
        assert!(answer_ice.audio.is_some());
        assert!(answer_ice.video.is_none());
    }

    /// audio-only 双端实际连通 (只 attach 音频 component).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sip_ice_audio_only_two_endpoints_connect() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let offerer = match prepare(ip, None, true, false, true, true, false).await {
            Ok(local) => local,
            Err(_) => return, // libnice 不可用
        };
        let plain = audio_only_offer(ip, offerer.audio_port);
        let offer = offerer.offer_sdp(&plain).expect("offer SDP");
        let parsed_offer = parse_offer_all(offer.as_bytes()).expect("parse offer");

        let mut answerer = match prepare(ip, None, false, false, true, true, false).await {
            Ok(local) => local,
            Err(_) => return,
        };
        let answer = answerer
            .answer_sdp(&parsed_offer, ip)
            .expect("answer build")
            .expect("ICE answer");

        let (a, b) = tokio::join!(
            offerer.audio_agent().attach_recv(|_| {}),
            answerer.audio_agent().attach_recv(|_| {}),
        );
        a.expect("offerer audio attach");
        b.expect("answerer audio attach");

        let (a, b) = tokio::join!(offerer.add_remote(&answer), answerer.add_remote(&offer),);
        a.expect("offerer add_remote");
        b.expect("answerer add_remote");
        let (a, b) = tokio::join!(offerer.wait_connected(), answerer.wait_connected());
        a.expect("offerer connected");
        b.expect("answerer connected");
    }

    /// 非 mux: agent 必须有两个 component, offer 带 component 2 候选和
    /// 本地 a=rtcp; answer 侧 mirror 仍写回同一个 RTCP 端口.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn non_mux_prepare_writes_component2_and_rtcp_ports() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let Ok(mut local) = prepare(ip, None, true, true, false, false, false).await else {
            return; // libnice 不可用
        };
        assert!(local.audio_rtcp_port > 0, "audio RTCP port");
        assert!(local.video_rtcp_port > 0, "video RTCP port");

        let plain = build_av_offer(
            IpAddr::V4(ip),
            local.audio_port,
            local.video_port,
            &[PT_OPUS],
        )
        .to_string();
        let offer = local.offer_sdp(&plain).expect("offer SDP");
        assert!(
            offer.contains(&format!("a=rtcp:{}", local.audio_rtcp_port)),
            "audio a=rtcp missing:\n{offer}"
        );
        assert!(
            offer.contains(&format!("a=rtcp:{}", local.video_rtcp_port)),
            "video a=rtcp missing:\n{offer}"
        );
        assert!(
            offer.contains(" 2 UDP "),
            "component 2 candidate missing:\n{offer}"
        );

        let parsed = parse_offer_all(offer.as_bytes()).expect("parse offer");
        let audio_transport = &parsed.audio.as_ref().expect("audio offer").transport;
        assert!(!audio_transport.rtcp_mux);
        assert_eq!(audio_transport.rtcp_port, Some(local.audio_rtcp_port));

        let answer = local
            .answer_sdp(&parsed, ip)
            .expect("answer build")
            .expect("ICE answer");
        let answer = mirror_offer_transport_attrs(
            &answer,
            &offer,
            local.audio_rtcp_endpoint(),
            local.video_rtcp_endpoint(),
            false,
        );
        assert!(
            answer.contains(&format!("a=rtcp:{}", local.audio_rtcp_port)),
            "answer audio a=rtcp missing:\n{answer}"
        );
        assert!(
            answer.contains(&format!("a=rtcp:{}", local.video_rtcp_port)),
            "answer video a=rtcp missing:\n{answer}"
        );
    }

    /// 真实 Linphone BUNDLE offer 带 component 2 候选时, 本端单
    /// component agent 不能整份拒绝; 这正是 `remote SDP rejected` 的
    /// 回归点.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundle_offer_with_component2_candidates_is_accepted() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let Ok(mut local) = prepare(ip, None, false, true, true, true, true).await else {
            return; // libnice 不可用
        };
        let offer = parse_offer_all(LINPHONE_BUNDLE_OFFER.as_bytes()).expect("parse offer");
        let answer = local
            .answer_sdp(&offer, ip)
            .expect("answer build")
            .expect("ICE answer");
        let answer = mirror_offer_transport_attrs(
            &answer,
            LINPHONE_BUNDLE_OFFER,
            local.audio_rtcp_endpoint(),
            local.video_rtcp_endpoint(),
            true,
        );
        assert!(answer.contains("a=group:BUNDLE as vs"), "answer:\n{answer}");
        let codecs = offer_supports_ice(&offer).expect("ICE codecs");
        local.set_codecs(codecs);
        assert!(
            local.codecs.video.is_some(),
            "BUNDLE reuses audio agent, video codec must survive set_codecs"
        );
        local
            .add_remote(LINPHONE_BUNDLE_OFFER)
            .await
            .expect("component 2 candidates must not reject the offer");
    }

    /// 真 BUNDLE offer: 单 agent/同端口, answer 写回 a=group:BUNDLE +
    /// a=mid, 两路 media 共用一个 5-tuple, 且音频 component 能连通.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundle_offer_answer_uses_single_agent() {
        let ip = ipcam_sip::local_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let Ok(offerer) = prepare(ip, None, true, true, true, true, true).await else {
            return; // libnice 不可用
        };
        assert!(offerer.bundle);
        assert_eq!(offerer.audio_port, offerer.video_port);
        assert!(offerer.video_agent.is_none(), "bundle reuses audio agent");

        let plain = format!(
            "v=0\r\n\
             o=- 1 1 IN IP4 {ip}\r\n\
             s=-\r\n\
             c=IN IP4 {ip}\r\n\
             t=0 0\r\n\
             m=audio {port} RTP/AVP 111\r\n\
             a=rtpmap:111 opus/48000/2\r\n\
             a=sendrecv\r\n\
             m=video {port} RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n\
             a=sendrecv\r\n",
            port = offerer.audio_port
        );
        let offer = offerer.offer_sdp(&plain).expect("offer SDP");
        let offer = add_bundle_attrs(&offer);
        assert!(offer_requests_bundle(&offer), "offer must parse as BUNDLE");

        let parsed = parse_offer_all(offer.as_bytes()).expect("parse bundle offer");
        let mut answerer = prepare(ip, None, false, true, true, true, true)
            .await
            .expect("answerer");
        let answer = answerer
            .answer_sdp(&parsed, ip)
            .expect("answer build")
            .expect("ICE answer");
        let answer = mirror_offer_transport_attrs(&answer, &offer, None, None, true);
        assert!(answer.contains("a=group:BUNDLE 0 1"), "answer:\n{answer}");
        assert!(answer.contains("a=mid:0") && answer.contains("a=mid:1"));
        assert_eq!(
            answer
                .matches("a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid")
                .count(),
            2,
            "BUNDLE answer must mirror sdes:mid on both m-lines:\n{answer}"
        );
        assert_eq!(
            answerer.audio_port, answerer.video_port,
            "BUNDLE m-lines share one port"
        );
        assert_eq!(
            answerer
                .audio_mid
                .as_ref()
                .map(|mid| (mid.id, mid.mid.as_str())),
            Some((1, "0")),
            "audio MID must come from offer extmap/mid"
        );
        assert_eq!(
            answerer
                .video_mid
                .as_ref()
                .map(|mid| (mid.id, mid.mid.as_str())),
            Some((1, "1")),
            "video MID must come from offer extmap/mid"
        );
        let answer_hosts: Vec<&str> = answer
            .lines()
            .filter(|line| {
                line.starts_with("a=candidate:")
                    && line.contains(" 1 UDP ")
                    && line.ends_with("typ host")
            })
            .collect();
        assert_eq!(
            answer_hosts.len(),
            2,
            "one host candidate per bundled m-line:\n{answer}"
        );
        assert!(
            answer_hosts
                .iter()
                .all(|line| line.contains(&format!(" {} ", answerer.audio_port))),
            "all host candidates must use the m= port:\n{answer}"
        );

        answerer.add_remote(&offer).await.expect("answerer remote");
        offerer.add_remote(&answer).await.expect("offerer remote");
        let (a, b) = tokio::join!(
            offerer.audio_agent().attach_recv(|_| {}),
            answerer.audio_agent().attach_recv(|_| {}),
        );
        a.expect("offerer audio attach");
        b.expect("answerer audio attach");
        let (a, b) = tokio::join!(offerer.wait_connected(), answerer.wait_connected());
        a.expect("offerer connected");
        b.expect("answerer connected");
    }

    /// H265-only 视频 offer: ICE 协商仍应选中 H265, 而不是把视频拒掉.
    #[test]
    fn h265_ice_offer_selects_h265() {
        let ip = Ipv4Addr::new(192, 168, 2, 109);
        let offer = format!(
            "v=0\r\n\
             o=- 1 1 IN IP4 {ip}\r\n\
             s=-\r\n\
             c=IN IP4 {ip}\r\n\
             t=0 0\r\n\
             m=audio 5000 RTP/AVP 96\r\n\
             a=rtpmap:96 opus/48000/2\r\n\
             a=ice-ufrag:abcd\r\n\
             a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
             a=candidate:1 1 UDP 2015363327 {ip} 5000 typ host\r\n\
             a=end-of-candidates\r\n\
             m=video 5002 RTP/AVP 97\r\n\
             a=rtpmap:97 H265/90000\r\n\
             a=ice-ufrag:abcd\r\n\
             a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
             a=candidate:1 1 UDP 2015363327 {ip} 5002 typ host\r\n\
             a=end-of-candidates\r\n"
        );
        let parsed = parse_offer_all(offer.as_bytes()).expect("parse H265 offer");
        let codecs = offer_supports_ice(&parsed).expect("ICE codecs");
        assert_eq!(codecs.audio.pt, 96);
        assert_eq!(codecs.audio.codec, AudioCodec::Opus);
        let video = codecs.video.expect("H265 video");
        assert_eq!(video.pt, 97);
        assert_eq!(video.codec, VideoCodec::H265);
        assert_eq!(video.clock_rate, 90_000);
    }

    #[test]
    fn plain_answer_mirrors_rtcp_transport() {
        let answer = "v=0\r\n\
             o=- 1 1 IN IP4 192.168.2.109\r\n\
             s=-\r\n\
             c=IN IP4 192.168.2.109\r\n\
             t=0 0\r\n\
             m=audio 40000 RTP/AVP 0\r\n\
             a=rtpmap:0 PCMU/8000\r\n\
             m=video 40002 RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n";
        let non_mux_offer = "v=0\r\n\
             o=- 1 1 IN IP4 192.168.2.109\r\n\
             s=-\r\n\
             c=IN IP4 192.168.2.109\r\n\
             t=0 0\r\n\
             m=audio 6000 RTP/AVP 0\r\n\
             a=rtpmap:0 PCMU/8000\r\n\
             a=rtcp:6001 IN IP4 192.168.2.109\r\n\
             m=video 6200 RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n\
             a=rtcp:6201 IN IP4 192.168.2.109\r\n";
        let offer = parse_offer_all(non_mux_offer.as_bytes()).expect("parse non-mux offer");
        let out = answer_transport_attrs(answer, &offer, Some(40001), Some(40003));
        assert!(out.contains("a=rtcp:40001"), "audio a=rtcp:\n{out}");
        assert!(out.contains("a=rtcp:40003"), "video a=rtcp:\n{out}");
        assert!(!out.contains("a=rtcp-mux"), "must stay non-mux:\n{out}");
        assert!(!out.contains("a=group:BUNDLE"), "no BUNDLE:\n{out}");

        let mux_offer = non_mux_offer
            .replace("a=rtcp:6001 IN IP4 192.168.2.109\r\n", "a=rtcp-mux\r\n")
            .replace("a=rtcp:6201 IN IP4 192.168.2.109\r\n", "a=rtcp-mux\r\n");
        let offer = parse_offer_all(mux_offer.as_bytes()).expect("parse mux offer");
        let out = answer_transport_attrs(answer, &offer, Some(40001), Some(40003));
        assert!(out.contains("a=rtcp-mux"), "mux mirror:\n{out}");
        assert!(
            !out.contains("a=rtcp:40001"),
            "mux must not add a=rtcp:\n{out}"
        );
        assert!(!out.contains("a=group:BUNDLE"), "no BUNDLE:\n{out}");
    }
}
