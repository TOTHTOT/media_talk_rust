//! SIP worker 生命周期与主循环: spawn/worker_main/build_session/run_session —
//! 独立线程跑自己的 tokio runtime, 外层 supervisor 持有稳定的命令通道与通话
//! 槽位, 每个 session 持有一个 SipClient 及其注册/来电/dialog 状态循环.
//! 身份重载时 run_session 停掉旧 client 并返回新身份, 外层重建下一轮 session;
//! 来电与命令的入口分发在 dispatch.rs.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ipcam_gst::VideoFrameSink;
use ipcam_sip::{CallRoutes, SipClient, SipClientConfig, forward_update, run_dialog_state_loop};
use rsipstack::dialog::authenticate::Credential;
use rsipstack::dialog::dialog::{DialogStateReceiver, DialogStateSender};
use rsipstack::sip as rsip;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::app::{Notice, NoticeKind, UiEvent};
use crate::bridge::{UiHandle, WorkerCmd};

use super::dispatch::{handle_cmd, make_incoming_handler};
use super::types::{CallCtlTx, GuiSipOverrides, SipIdentity};

/// 一个 SIP session 的构造产物: client 与注册/来电循环所需的伴生状态.
/// endpoint 在 run_session 开始时才 spawn, 保证 reload 预构造阶段不收包/注册.
struct SessionParts {
    identity: SipIdentity,
    client: SipClient,
    credential: Credential,
    state_sender: DialogStateSender,
    state_receiver: DialogStateReceiver,
    local: Ipv4Addr,
}

/// run_session 的退出原因: 外层据此决定退出、重建还是等待下一次应用.
enum SessionExit {
    /// UI 命令通道关闭 / 窗口退出.
    Shutdown,
    /// 空闲时应用了新身份; 旧 session 已停止, 外层用该身份重建.
    Reload(SipIdentity),
    /// 建 client 或注册失败; 旧 client 已停止, 等待下一次应用.
    Idle,
}

/// 启动 SIP worker 线程: 独立线程跑自己的 tokio runtime, 注册常驻,
/// UI 命令逐条处理, 事件经 UiHandle 回投主线程.
///
/// # Arguments
///
/// * `identity`: 初始注册身份 (server/账号/密码/expires/local_ip);
///   应用并重连时 worker 会重新读 kv + CLI 覆盖
/// * `overrides`: CLI 覆盖项, 每通电话读取 kv 时保持覆盖优先级
/// * `cmd_rx`: UI 命令接收端 (bridge::cmd_channel 的另一半); 通道关闭
///   (UI 窗口已关) 即触发 worker 收尾退出
/// * `ui`: 事件回投句柄, worker 各阶段经它 post UiEvent 更新界面
/// * `tap`: 视频帧回调, 透传给媒体层把对端画面送 GUI 上屏
///
/// returns: anyhow::Result<std::thread::JoinHandle<()>> — worker 线程句柄,
/// UI 退出时 join 它; Err 是线程创建失败
///
/// # Examples
///
/// ```
///
/// ```
pub fn spawn(
    identity: SipIdentity,
    overrides: GuiSipOverrides,
    cmd_rx: UnboundedReceiver<WorkerCmd>,
    ui: UiHandle,
    tap: VideoFrameSink,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    let worker = move || {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                warn!(error = %e, "SIP worker: failed to create tokio runtime");
                return;
            }
        };
        rt.block_on(worker_main(identity, overrides, cmd_rx, ui, tap));
    };
    let handle = std::thread::Builder::new()
        .name("sip-worker".into())
        .spawn(worker)
        .map_err(|e| anyhow::anyhow!("failed to spawn SIP worker thread: {e}"))?;
    Ok(handle)
}

/// 构造一轮 session: 选网卡 + SipClient + dialog 状态通道.
/// 不 spawn endpoint、不 REGISTER; 这些由 run_session 在旧 session 停止后启动.
///
/// # Arguments
///
/// * `identity`: SIP 注册身份 (构造 client 用)
///
/// returns: Result<SessionParts> — 网卡选择 / socket 绑定失败时返回 Err
async fn build_session(identity: SipIdentity) -> Result<SessionParts> {
    let local = match identity.local_ip {
        Some(ip) => ip,
        None => ipcam_sip::local_ipv4()?,
    };
    let client_addr = SocketAddr::V4(SocketAddrV4::new(local, 0));
    let config = SipClientConfig::new(
        identity.username.clone(),
        identity.username.clone(),
        identity.password.clone(),
        identity.server,
        client_addr,
        Some(identity.expires),
    );
    let credential = config.to_credential();
    let client = SipClient::new(config, CancellationToken::new()).await?;
    let (state_sender, state_receiver) = client.dialog_layer.new_dialog_state_channel();
    info!(
        server = %identity.server,
        username = %identity.username,
        "SIP session built"
    );
    Ok(SessionParts {
        identity,
        client,
        credential,
        state_sender,
        state_receiver,
        local,
    })
}

/// 现读 kv + CLI 覆盖, 严格解析注册身份. 失败时返回带用户可读原因的 Err.
fn resolve_apply_identity(overrides: &GuiSipOverrides) -> Result<SipIdentity> {
    let store = crate::store::Store::open()?;
    crate::sip_settings::resolve_identity_for_apply(&store, overrides)
}

/// 应用失败提示: 语法错误/读库失败不改变当前注册状态.
fn post_apply_error(ui: &UiHandle, err: &anyhow::Error) {
    warn!(error = %err, "reload identity rejected: invalid config");
    ui.post(UiEvent::Notify(
        Notice::error(NoticeKind::Raw).with_detail(format!("invalid identity config: {err}")),
    ));
}

/// 无 session 时等待下一次“应用并重连”; 返回 None 表示命令通道关闭.
/// 解析失败/误发命令只提示并继续等, 不重建 client.
async fn wait_for_reload(
    cmd_rx: &mut UnboundedReceiver<WorkerCmd>,
    overrides: &GuiSipOverrides,
    ui: &UiHandle,
) -> Option<SipIdentity> {
    loop {
        match cmd_rx.recv().await {
            Some(WorkerCmd::ReloadIdentity) => {
                info!("reload identity requested without active session");
                match resolve_apply_identity(overrides) {
                    Ok(identity) => return Some(identity),
                    Err(e) => post_apply_error(ui, &e),
                }
            }
            Some(cmd) => {
                if matches!(&cmd, WorkerCmd::Dial(_)) {
                    ui.post(UiEvent::Notify(
                        Notice::warn(NoticeKind::Raw)
                            .with_detail("SIP 未就绪，请先在设置页应用身份"),
                    ));
                } else {
                    info!(?cmd, "stale call command ignored: no SIP session");
                }
            }
            None => return None,
        }
    }
}

/// 外层 supervisor: 有身份时 build + run, 无身份时等下一次应用.
/// cmd_rx / call_ctl_tx / routes 在整个进程生命周期内保持同一份.
async fn worker_main(
    initial: SipIdentity,
    overrides: GuiSipOverrides,
    mut cmd_rx: UnboundedReceiver<WorkerCmd>,
    ui: UiHandle,
    tap: VideoFrameSink,
) {
    let routes: CallRoutes = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let call_ctl_tx: CallCtlTx = Arc::new(parking_lot::Mutex::new(None));
    let mut next = Some(initial);

    loop {
        let Some(identity) = next.take() else {
            let Some(identity) = wait_for_reload(&mut cmd_rx, &overrides, &ui).await else {
                break;
            };
            next = Some(identity);
            continue;
        };

        let parts = match build_session(identity).await {
            Ok(parts) => parts,
            Err(e) => {
                warn!(error = %e, "build SIP session failed");
                ui.post(UiEvent::RegisterFailed(e.to_string()));
                continue;
            }
        };

        next = match run_session(
            parts,
            &mut cmd_rx,
            &call_ctl_tx,
            &routes,
            &overrides,
            &ui,
            &tap,
        )
        .await
        {
            SessionExit::Shutdown => break,
            SessionExit::Reload(identity) => Some(identity),
            SessionExit::Idle => None,
        };
    }

    info!("SIP worker stopped");
}

/// 处理一轮 session 内收到的 UI 命令; 返回 Some(identity) 表示要重建 session.
/// ReloadIdentity 在这里消费, 其余命令仍交给 dispatch::handle_cmd.
#[allow(clippy::too_many_arguments)]
fn handle_session_cmd(
    cmd: WorkerCmd,
    client: &SipClient,
    credential: &Credential,
    state_sender: &DialogStateSender,
    call_ctl_tx: &CallCtlTx,
    routes: &CallRoutes,
    ui: &UiHandle,
    tap: &VideoFrameSink,
    overrides: &GuiSipOverrides,
    local: Ipv4Addr,
) -> Option<SipIdentity> {
    match cmd {
        WorkerCmd::ReloadIdentity => {
            let identity = try_reload(call_ctl_tx, routes, overrides, ui)?;
            info!(
                server = %identity.server,
                username = %identity.username,
                "SIP session reloading"
            );
            Some(identity)
        }
        cmd => {
            handle_cmd(
                cmd,
                client,
                credential,
                state_sender,
                call_ctl_tx,
                routes,
                ui,
                tap,
                overrides,
                local,
            );
            None
        }
    }
}

/// 一轮 session 主循环: 注册/入向分发/dialog 状态循环常驻, UI 命令逐条处理.
/// 三个常驻 future 只创建一次, loop 里 select 复用 (每次重建
/// incoming_transactions 会丢包, state_receiver 更是 move 语义).
///
/// # Arguments
///
/// * `parts`: build_session 产物 (client 及其伴生状态)
/// * `cmd_rx`: UI 命令接收端; 跨 session 复用
/// * `call_ctl_tx`: 通话槽位 (外层稳定持有)
/// * `routes`: re-INVITE 路由表 (外层稳定持有)
/// * `overrides`: CLI 覆盖项, 每通电话读取 kv 时保持覆盖优先级
/// * `ui`: 事件回投句柄
/// * `tap`: 视频帧回调
///
/// returns: SessionExit — Shutdown / Reload / Idle; 返回前旧 client 已停止
async fn run_session(
    parts: SessionParts,
    cmd_rx: &mut UnboundedReceiver<WorkerCmd>,
    call_ctl_tx: &CallCtlTx,
    routes: &CallRoutes,
    overrides: &GuiSipOverrides,
    ui: &UiHandle,
    tap: &VideoFrameSink,
) -> SessionExit {
    let SessionParts {
        identity,
        client,
        credential,
        state_sender,
        state_receiver,
        local,
    } = parts;

    // endpoint 只在本 session 活跃时启动; reload 预构造阶段不建收包循环.
    let endpoint = client.spawn_endpoint();

    let on_incoming_call = make_incoming_handler(
        call_ctl_tx.clone(),
        routes.clone(),
        ui.clone(),
        tap.clone(),
        overrides.clone(),
        local,
    );
    let on_update = {
        let routes = routes.clone();
        move |id: rsipstack::dialog::DialogId, req: rsip::Request| {
            forward_update(routes.clone(), id, req)
        }
    };

    info!(
        server = %identity.server,
        username = %identity.username,
        "SIP session started"
    );

    let mut reg = Box::pin(client.process_register());
    let mut incoming = Box::pin(client.run_incoming_loop(&state_sender));
    let mut state_loop = Box::pin(run_dialog_state_loop(
        client.dialog_layer.clone(),
        state_receiver,
        on_incoming_call,
        on_update,
    ));
    let mut client_status = client.status();
    let mut status_open = true;
    let mut reg_done = false;
    let mut registered = false;

    let exit = loop {
        tokio::select! {
            r = client_status.changed(), if status_open => {
                match r {
                    Ok(()) => {
                        let state = client_status.borrow_and_update();
                        if state.registered {
                            if !registered {
                                registered = true;
                                ui.post(UiEvent::Registered);
                            }
                        } else {
                            registered = false;
                        }
                    }
                    Err(e) => {
                        warn!(error=?e, "client status change failed, info");
                        status_open = false
                    },
                }
            }
            r = &mut reg, if !reg_done => {
                reg_done = true;
                match r {
                    Ok(()) => {
                        info!("register loop exited cleanly");
                        break SessionExit::Shutdown;
                    }
                    Err(e) => {
                        warn!(error = %e, "register loop exited");
                        ui.post(UiEvent::RegisterFailed(e.to_string()));
                        break SessionExit::Idle;
                    }
                }
            }
            r = &mut incoming => {
                if let Err(e) = r {
                    warn!(error = %e, "incoming request loop error");
                }
                ui.post(UiEvent::RegisterFailed(
                    "SIP incoming loop exited unexpectedly".into(),
                ));
                break SessionExit::Idle;
            }
            r = &mut state_loop => {
                if let Err(e) = r {
                    warn!(error = %e, "dialog state loop error");
                }
                ui.post(UiEvent::RegisterFailed(
                    "SIP dialog state loop exited unexpectedly".into(),
                ));
                break SessionExit::Idle;
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    info!("UI command channel closed, worker exiting");
                    break SessionExit::Shutdown;
                };
                if let Some(identity) = handle_session_cmd(
                    cmd,
                    &client,
                    &credential,
                    &state_sender,
                    call_ctl_tx,
                    routes,
                    ui,
                    tap,
                    overrides,
                    local,
                ) {
                    break SessionExit::Reload(identity);
                }
            }
        }
    };

    // 旧 future 先收尾, 再让 client 在本函数结束时 drop; 这样新 session
    // 不会和旧 client 的 REGISTER / 收包循环重叠.
    finish_session(&client, reg, reg_done, call_ctl_tx, endpoint).await;
    exit
}

/// session 收尾: 停 client / 等注册循环 / 等 endpoint, 不影响 SessionExit.
async fn finish_session<'a>(
    client: &'a SipClient,
    reg: std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>,
    reg_done: bool,
    call_ctl_tx: &CallCtlTx,
    endpoint: tokio::task::JoinHandle<()>,
) {
    shutdown(client, reg, reg_done, call_ctl_tx).await;
    if tokio::time::timeout(Duration::from_secs(2), endpoint)
        .await
        .is_err()
    {
        warn!("endpoint serve loop did not stop within 2s");
    }
}

/// 应用并重连的前置检查: 空闲 + 严格解析.
/// 忙/解析失败时已向 UI 报错并返回 None, 调用方继续旧 session.
fn try_reload(
    call_ctl_tx: &CallCtlTx,
    routes: &CallRoutes,
    overrides: &GuiSipOverrides,
    ui: &UiHandle,
) -> Option<SipIdentity> {
    let slot_busy = call_ctl_tx.lock().is_some();
    let route_count = routes.lock().unwrap_or_else(|e| e.into_inner()).len();
    info!(slot_busy, route_count, "reload identity requested");

    if slot_busy || route_count > 0 {
        warn!(
            slot_busy,
            route_count, "reload identity rejected: call resources not released"
        );
        ui.post(UiEvent::Notify(
            Notice::warn(NoticeKind::Raw).with_detail("通话资源回收中，请稍后再试"),
        ));
        return None;
    }

    match resolve_apply_identity(overrides) {
        Ok(identity) => {
            ui.post(UiEvent::Reloading {
                account: format!("{}@{}", identity.username, identity.server.ip()),
            });
            Some(identity)
        }
        Err(e) => {
            post_apply_error(ui, &e);
            None
        }
    }
}

/// 收尾: 进行中通话补 BYE (给通话任务留 BYE 窗口), 停 client, 等注销跑完
///
/// # Arguments
///
/// * `client`: SIP 客户端句柄
/// * `reg`: 注册循环 future (已在 select 里跑完则 reg_done 为 true)
/// * `reg_done`: 注册循环是否已完成 (完成再 await 会 double-await panic)
/// * `call_ctl_tx`: 通话槽位 (有通话则先送 Hangup)
///
/// returns: ()
///
/// # Examples
///
/// ```
///
/// ```
async fn shutdown<'a>(
    client: &'a SipClient,
    reg: std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>,
    reg_done: bool,
    call_ctl_tx: &CallCtlTx,
) {
    info!("stopping");
    {
        let ctl = call_ctl_tx.lock().clone();
        if let Some(ctl) = ctl {
            let _ = ctl.try_send(WorkerCmd::Hangup);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    client.stop();
    if !reg_done {
        let _ = reg.await;
    }
}
