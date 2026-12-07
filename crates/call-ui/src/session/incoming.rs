//! 被叫一路通话: ringing → 等用户接听/拒接/对端取消/超时 → accept 起
//! 媒体 → 通话 loop (对端 BYE / 本地挂断 / re-INVITE 重协商). 信令逻辑
//! 改写自 ipcam-sip 的 examples/answer.rs.

use std::net::IpAddr;

use anyhow::Result;
use ipcam_sip::negotiate;
use ipcam_sip::sdp::{OfferMedias, parse_offer_all};
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::sip as rsip;
use rsipstack::sip::headers::Header;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::call_loop::{call_loop, finish_call};
use super::ice::{self, LocalIce};
use super::types::INCOMING_TIMEOUT;
use super::types::{
    CallBase, CallCtlTx, CallGuard, CallRoutes, RecvSockets, RtpPorts, WorkerCmd,
    caller_from_request,
};
use crate::app::UiEvent;
use crate::bridge::UiHandle;
use crate::media;

/// 被叫一路通话: ringing → 等用户接听/拒接/对端取消/超时 → accept 起
/// 媒体 → 通话 loop (对端 BYE / 本地挂断 / re-INVITE 重协商).
/// 无论哪条路径退出, 收尾都要: 停媒体、摘路由、清 call_ctl_tx、通知 UI.
///
/// # Arguments
///
/// * `dialog`: 来电 InviteDialog
/// * `ctx`: 被叫通话上下文 (含 SIP 配置/UI 句柄/控制通道)
/// * `call_ctl_tx`: 通话控制通道发送端 (退出时清空释放占位)
/// * `routes`: 进行中通话路由表 (退出时摘除)
///
/// returns: ()
///
/// # Examples
///
/// ```
///
/// ```
pub(super) async fn handle_incoming(
    dialog: InviteDialog,
    mut ctx: CallBase,
    call_ctl_tx: CallCtlTx,
    routes: CallRoutes,
) {
    let mut guard = CallGuard::with_ui(call_ctl_tx, ctx.ui.clone());
    guard.watch_route(routes, dialog.id());
    let res = incoming_inner(&dialog, &mut ctx).await;
    finish_call(&ctx.ui, "incoming call", res);
    guard.clear();
}

/// 来电等待用户操作的决定: 接听 / 拒接 (带 SIP 状态码) / 对端取消
#[derive(Debug)]
enum Decision {
    Accept,
    Reject(rsip::StatusCode),
    PeerCancelled,
}

/// 先振铃 (不带 SDP, 无早期媒体), post Incoming 通知 UI, 然后等用户
/// 决定, 不立即 accept; 超时自动拒接, 避免对端挂死在 ringing
///
/// # Arguments
///
/// * `dialog`: 来电 InviteDialog
/// * `ui`: 事件回投句柄
/// * `caller`: 主叫号码 (UI 事件与超时日志用)
/// * `ctl_rx`: 用户操作控制通道
///
/// returns: Result<Decision>
///
/// # Examples
///
/// ```
///
/// ```
async fn wait_user_decision(
    dialog: &InviteDialog,
    ui: &UiHandle,
    caller: &str,
    ctl_rx: &mut mpsc::Receiver<WorkerCmd>,
) -> Result<Decision> {
    dialog.ringing(None, None)?;
    info!("post to ui, incoming from {caller}");
    ui.post(UiEvent::Incoming {
        caller: caller.to_string(),
    });

    let decision = tokio::select! {
        _ = dialog.cancel_token().cancelled() => Decision::PeerCancelled,
        ctl = ctl_rx.recv() => match ctl {
            Some(WorkerCmd::Accept) => Decision::Accept,
            // Reject 是用户拒接; Hangup/None (worker 退出) 兜底也走拒接
            _ => Decision::Reject(rsip::StatusCode::Decline),
        },
        _ = tokio::time::sleep(INCOMING_TIMEOUT) => {
            warn!(%caller, "incoming call timed out");
            Decision::Reject(rsip::StatusCode::TemporarilyUnavailable)
        }
    };
    Ok(decision)
}

/// 用户已点接听: 解析 offer 失败一律先回 488 再报错, 对端 INVITE
/// 事务不挂到 32s 超时
fn parse_offer_or_reject(dialog: &InviteDialog) -> Result<OfferMedias> {
    match parse_offer_all(dialog.initial_request().body()) {
        Ok(offer) => Ok(offer),
        Err(e) => {
            let _ = dialog.reject(Some(rsip::StatusCode::NotAcceptableHere), None);
            Err(e)
        }
    }
}

/// 带 SDP answer accept; 失败先回 488 再报错.
fn accept_with_answer(
    dialog: &InviteDialog,
    caller: &str,
    ui: &UiHandle,
    answer: String,
) -> Result<()> {
    let headers = vec![Header::ContentType("application/sdp".into())];
    if let Err(e) = dialog.accept(Some(headers), Some(answer.clone().into_bytes())) {
        let _ = dialog.reject(Some(rsip::StatusCode::NotAcceptableHere), None);
        return Err(e.into());
    }
    info!("call accepted, answer SDP:\n{answer}");
    ui.post(UiEvent::Confirmed {
        peer: caller.to_string(),
    });
    Ok(())
}

/// 为带 ICE 的来电构造可用的 ICE answer; 任一步不满足就返回 None, 由调用方回退普通 RTP.
///
/// ICE 媒体链只支持 Opus 音频和 H264/H265 视频, 且必须有可用的远端候选.
/// 这里先解析远端 SDP, 按 BUNDLE 语义决定是否需要视频 agent, 再准备本地
/// agent 并生成 answer. 只有完整链路都成立才返回 Some, 避免 answer 已经
/// 宣称 ICE、媒体却半途起不来的状态; 返回 None 时 LocalIce 在函数内 drop,
/// 不会泄漏 agent.
async fn try_ice_answer(
    ctx: &CallBase,
    offer: &OfferMedias,
    offer_body: &[u8],
) -> Option<(LocalIce, String, media::IceCodecs)> {
    let offer_text = String::from_utf8_lossy(offer_body);
    let remote = parse_incoming_ice(&offer_text)?;
    let codecs = select_incoming_ice_codecs(offer)?;
    // BUNDLE offer 可能只在第一条 m-line 放 ICE 候选 (其余靠 group 复用),
    // 这种情况下 remote.video 为空但视频仍要走同一个 agent.
    let bundle = ice::offer_requests_bundle(&offer_text);
    let want_video = codecs.video.is_some() && (remote.video.is_some() || bundle);
    let local = prepare_incoming_ice(ctx, offer, offer_text.as_ref(), want_video).await?;
    build_incoming_ice_answer(local, ctx, offer, &offer_text, codecs)
}

/// 解析远端 ICE; 无 ICE / 无音频 ICE 都回退普通 RTP.
fn parse_incoming_ice(offer_text: &str) -> Option<ipcam_ice::sdp::RemoteMedia> {
    let remote = match ipcam_ice::sdp::parse_offer(offer_text) {
        Ok(remote) => {
            info!(remote_ice_offer = ?remote, "incoming offer has ICE");
            remote
        }
        Err(_) => {
            info!("incoming offer has no ICE, using plain RTP");
            return None;
        }
    };
    if remote.audio.is_none() {
        info!("incoming offer has no audio ICE, using plain RTP");
        return None;
    }
    Some(remote)
}

/// 本端 ICE 媒体链只支持 Opus 音频; 视频可选.
fn select_incoming_ice_codecs(offer: &OfferMedias) -> Option<media::IceCodecs> {
    match ice::offer_supports_ice(offer) {
        Some(codecs) => Some(codecs),
        None => {
            warn!("offer has no Opus at ICE payload types, using plain RTP");
            None
        }
    }
}

/// 为来电准备本端 ICE 候选和 agent; 失败时返回 None, 由调用方回退普通 RTP.
///
/// 从 offer 的每条 m-line 取 rtcp-mux/bundle 语义, 交给 `ice::prepare`
/// 建 agent. 这样 mux 和非 mux 的 component 数、端口和 BUNDLE 复用规则
/// 都来自对端 SDP, 而不是在调用点写死.
///
/// # Arguments
///
/// * `ctx`: 来电上下文 (本机 IP/STUN/媒体源)
/// * `offer`: 解析后的对端 offer
/// * `offer_text`: 原始 offer SDP, 用于 BUNDLE 判定
/// * `want_video`: 本路是否需要视频 agent/blob
///
/// returns: Option<LocalIce> — 准备失败时 None
///
/// # Examples
///
/// ```
///
/// ```
async fn prepare_incoming_ice(
    ctx: &CallBase,
    offer: &OfferMedias,
    offer_text: &str,
    want_video: bool,
) -> Option<LocalIce> {
    let audio_mux = offer
        .audio
        .as_ref()
        .is_some_and(|media| media.transport.rtcp_mux);
    let video_mux = offer
        .video
        .as_ref()
        .is_some_and(|media| media.transport.rtcp_mux);
    let bundle = ice::offer_requests_bundle(offer_text);
    match ice::prepare(
        ctx.local,
        ctx.call.ice.stun.clone(),
        false,
        want_video,
        audio_mux,
        video_mux,
        bundle,
    )
    .await
    {
        Ok(local) => Some(local),
        Err(e) => {
            warn!(error = %e, "ICE setup failed, using plain RTP");
            None
        }
    }
}

fn build_incoming_ice_answer(
    mut local: LocalIce,
    ctx: &CallBase,
    offer: &OfferMedias,
    offer_text: &str,
    codecs: media::IceCodecs,
) -> Option<(LocalIce, String, media::IceCodecs)> {
    match local.answer_sdp(offer, ctx.local) {
        Ok(Some(answer)) => {
            let answer = ice::mirror_offer_transport_attrs(
                &answer,
                offer_text,
                local.audio_rtcp_endpoint(),
                local.video_rtcp_endpoint(),
                local.bundle,
            );
            Some((local, answer, codecs))
        }
        Ok(None) => {
            warn!("ICE negotiation not usable for this offer, using plain RTP");
            None
        }
        Err(e) => {
            warn!(error = %e, "failed to build ICE answer, using plain RTP");
            None
        }
    }
}

/// 被叫通话内部流程: 等用户决策 -> 协商 answer -> 起媒体 -> 通话 loop.
/// Ok(reason) 是正常结束 (对端取消/本地拒接/挂断/对端 BYE),
/// Err 是失败 (信令或 SDP 错误), 由调用方分别映射 Terminated/Failed.
///
/// # Arguments
///
/// * `dialog`: 来电 InviteDialog
/// * `ctx`: 被叫通话上下文 (含 SIP 配置/UI 句柄/控制通道)
///
/// returns: Result<String> — Ok 为结束原因, Err 为信令/媒体层错误
///
/// # Examples
///
/// ```
///
/// ```
async fn incoming_inner(dialog: &InviteDialog, ctx: &mut CallBase) -> Result<String> {
    let caller = caller_from_request(&dialog.initial_request());
    info!(%caller, "incoming call");

    if let Some(reason) = resolve_incoming(dialog, ctx, &caller).await? {
        return Ok(reason);
    }

    let offer_body = dialog.initial_request().body().to_vec();
    let offer = parse_offer_or_reject(dialog)?;
    info!(?offer, "incoming offer");

    let plan = plan_incoming_media(dialog, ctx, &offer, &offer_body).await?;
    let rtp_ports = plan.rtp_ports;
    accept_with_answer(dialog, &caller, &ctx.ui, plan.answer.clone())?;
    let mut media = start_incoming_media(dialog, ctx, &offer, &offer_body, plan).await?;

    let reason = call_loop(
        dialog,
        &mut media,
        &mut ctx.call_answer_ctl_rx,
        &mut ctx.update_rx,
        ctx.local,
        rtp_ports,
    )
    .await?;
    if let Some(m) = media.take() {
        m.stop();
    }
    Ok(reason)
}

/// 等用户接听/拒接/对端取消; Some(reason) = 通话在起媒体前已正常结束.
async fn resolve_incoming(
    dialog: &InviteDialog,
    ctx: &mut CallBase,
    caller: &str,
) -> Result<Option<String>> {
    let decision = wait_user_decision(dialog, &ctx.ui, caller, &mut ctx.call_answer_ctl_rx).await?;
    info!(decision_result = ?decision);
    match decision {
        Decision::Accept => Ok(None),
        Decision::PeerCancelled => Ok(Some("peer cancelled".into())),
        Decision::Reject(code) => {
            if let Err(e) = dialog.reject(Some(code), None) {
                warn!(error = %e, "reject failed");
            }
            Ok(Some("local rejected".into()))
        }
    }
}

/// accept 前要写进 answer 的接收计划; sockets 只在普通 RTP 路径存在.
struct IncomingMediaPlan {
    rtp_ports: RtpPorts,
    sockets: Option<RecvSockets>,
    local_ice: Option<(LocalIce, media::IceCodecs)>,
    answer: String,
}

/// 先尝试 ICE (offer 有 ICE 且编码/端口可用), 失败回退普通 RTP.
async fn plan_incoming_media(
    dialog: &InviteDialog,
    ctx: &CallBase,
    offer: &OfferMedias,
    offer_body: &[u8],
) -> Result<IncomingMediaPlan> {
    if let Some((local, answer, codecs)) = try_ice_answer(ctx, offer, offer_body).await {
        return Ok(IncomingMediaPlan {
            rtp_ports: local.ports(),
            sockets: None,
            local_ice: Some((local, codecs)),
            answer,
        });
    }
    plan_plain_rtp(dialog, ctx, offer)
}

/// 普通 RTP 路径的接收计划: 先绑 socket, 再按 offer 生成 answer.
///
/// 被叫优先用配置端口, 被占 (同机另一个通话进程) 回退临时端口; 端口
/// 必须写进 answer SDP, socket 从 accept 前绑好活到通话结束. udpsrc/udpsink
/// 共享 socket 是对称 RTP 和媒体锚定服务器的互通前提.
///
/// # Arguments
///
/// * `dialog`: 当前 INVITE dialog, 绑定失败时用它回 503
/// * `ctx`: 来电上下文 (本机 IP/端口/RTP socket)
/// * `offer`: 解析后的对端 offer
///
/// returns: Result<IncomingMediaPlan> — 端口/socket/answer
///
/// # Examples
///
/// ```
///
/// ```
fn plan_plain_rtp(
    dialog: &InviteDialog,
    ctx: &CallBase,
    offer: &OfferMedias,
) -> Result<IncomingMediaPlan> {
    let (ports, sockets) =
        match super::types::bind_recv_sockets(ctx.local, Some(ctx.call.rtp_ports)) {
            Ok(ok) => ok,
            Err(e) => {
                let _ = dialog.reject(Some(rsip::StatusCode::TemporarilyUnavailable), None);
                return Err(e.into());
            }
        };
    let (audio, video, answer) = negotiate::build_answer(
        offer,
        IpAddr::V4(ctx.local),
        ports.audio,
        ports.video,
        media::audio_pred,
        media::video_pred,
    );
    // 非 mux 的 offer 必须在 answer 写回本端 RTCP 端口; mux 的 offer
    // 只回 a=rtcp-mux. 门口机 1002 就是 non-mux + 显式 a=rtcp 的形态.
    let answer = ice::answer_transport_attrs(
        &answer,
        offer,
        sockets.audio_rtcp_port(),
        sockets.video_rtcp_port(),
    );
    if audio.is_none() && video.is_none() {
        warn!("no supported media in offer, call kept up without media");
    }
    Ok(IncomingMediaPlan {
        rtp_ports: ports,
        sockets: Some(sockets),
        local_ice: None,
        answer,
    })
}

/// answer 已发出后起媒体; ICE 失败无法回退普通 RTP, 先 BYE 再报错.
async fn start_incoming_media(
    dialog: &InviteDialog,
    ctx: &CallBase,
    offer: &OfferMedias,
    offer_body: &[u8],
    plan: IncomingMediaPlan,
) -> Result<Option<media::CallMedia>> {
    if let Some((local, codecs)) = plan.local_ice {
        return activate_incoming_ice(dialog, ctx, offer_body, local, codecs).await;
    }
    Ok(media::start_incoming(
        offer,
        plan.rtp_ports,
        plan.sockets.expect("plain RTP path bound sockets"),
        &ctx.call,
        &ctx.tap,
    ))
}

async fn activate_incoming_ice(
    dialog: &InviteDialog,
    ctx: &CallBase,
    offer_body: &[u8],
    local: LocalIce,
    codecs: media::IceCodecs,
) -> Result<Option<media::CallMedia>> {
    let offer_text = String::from_utf8_lossy(offer_body);
    match ice::activate(local, offer_text.as_ref(), &ctx.call, &ctx.tap, codecs).await {
        Ok(media) => Ok(Some(media::CallMedia::Ice(media))),
        Err(e) => {
            // answer 已经宣称 ICE, 无法再回退普通 RTP; 先 BYE 再报错,
            // 避免对端停留在已接通状态. 这里必须把原始错误打出来, 否则
            // 日志里只看到本端 BYE, 容易误判成对端先挂断.
            warn!(error = %e, "ICE media activation failed, sending BYE");
            if let Err(bye) = dialog.bye_with_headers(None).await {
                warn!(error = %bye, "failed to send BYE after ICE setup failure");
            }
            Err(e)
        }
    }
}
