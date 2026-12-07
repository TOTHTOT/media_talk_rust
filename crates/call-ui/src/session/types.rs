//! 共享类型与常量: session 模块内跨 worker/incoming/outgoing 共用.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use ipcam_gst::{TrackSource, VideoFrameSink};
pub use ipcam_sip::{CallRoutes, UpdateMsg};
use parking_lot::Mutex;
use rsipstack::dialog::DialogId;
use rsipstack::sip as rsip;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::app::UiEvent;
use crate::bridge::UiHandle;
pub use crate::bridge::WorkerCmd;

/// RTP 端口默认值 (音频, 视频); 可通过 GuiSipConfig.rtp_ports 自定义
pub const DEFAULT_AUDIO_RTP_PORT: u16 = 40000;
pub const DEFAULT_VIDEO_RTP_PORT: u16 = 40002;

/// RTP 端口对: 本机用于接收 RTP 的音频/视频首选端口.
/// 主叫/被叫都会先尝试它, 被占时回退临时端口 (见 `bind_recv_sockets`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPorts {
    pub audio: u16,
    pub video: u16,
}

impl RtpPorts {
    pub const DEFAULT: Self = Self {
        audio: DEFAULT_AUDIO_RTP_PORT,
        video: DEFAULT_VIDEO_RTP_PORT,
    };
}

/// 一路通话的 RTP socket 对 (音频, 视频): udpsrc/udpsink 共享同一
/// socket — 对称 RTP, 发送源端口 == 接收端口 == SDP 声明端口, 过媒体
/// 锚定服务器 (按发送源 latch 转发) 的互通前提, 见 ipcam_gst::bind_udp_socket.
/// 从信令期 (端口写进 offer/answer) 一直持有到通话结束
pub struct RecvSockets {
    pub audio: ipcam_gst::SharedUdpSocket,
    pub video: ipcam_gst::SharedUdpSocket,
    /// 非 mux 的 RTCP socket; mux 时也绑定但不使用 (端口写 a=rtcp 后由
    /// Phase B 的 rtpbin 消费).
    pub audio_rtcp: ipcam_gst::SharedUdpSocket,
    pub video_rtcp: ipcam_gst::SharedUdpSocket,
}

impl RecvSockets {
    pub fn audio_rtcp_port(&self) -> Option<u16> {
        ipcam_gst::udp_socket_port(&self.audio_rtcp).ok()
    }

    pub fn video_rtcp_port(&self) -> Option<u16> {
        ipcam_gst::udp_socket_port(&self.video_rtcp).ok()
    }
}

/// 为本路通话绑定 RTP socket 并确定接收端口.
///
/// `preferred: Some` 先试配置端口, 被占 (典型: 同机还跑着别的
/// 通话进程) 回退临时端口; `None` 直接临时端口 (测试/强制临时端口).
///
/// 绑非 0 端口不带 SO_REUSEADDR, 端口被占会真实失败并回退; 不会出现
/// 同机两进程共享同一端口、Windows 把单播包全投给先绑者的问题.
///
/// # Arguments
///
/// * `local`: 本机绑定的 IPv4 地址
/// * `preferred`: 优先尝试的 RTP 端口对; None = 直接临时端口
///
/// returns: std::io::Result<(RtpPorts, RecvSockets)> — 实际 RTP 端口和共享 socket
///
/// # Examples
///
/// ```
///
/// ```
pub fn bind_recv_sockets(
    local: Ipv4Addr,
    preferred: Option<RtpPorts>,
) -> std::io::Result<(RtpPorts, RecvSockets)> {
    let bind_pair = |audio_port: u16, video_port: u16| {
        let audio = ipcam_gst::bind_udp_socket(std::net::IpAddr::V4(local), audio_port)?;
        let video = ipcam_gst::bind_udp_socket(std::net::IpAddr::V4(local), video_port)?;
        // RTCP 不要求 port+1 (answer 用 a=rtcp 写实际端口), 用临时端口
        // 避免和另一路 RTP 的自定义端口撞.
        let audio_rtcp = ipcam_gst::bind_udp_socket(std::net::IpAddr::V4(local), 0)?;
        let video_rtcp = ipcam_gst::bind_udp_socket(std::net::IpAddr::V4(local), 0)?;
        let ports = RtpPorts {
            audio: ipcam_gst::udp_socket_port(&audio)?,
            video: ipcam_gst::udp_socket_port(&video)?,
        };
        Ok::<_, std::io::Error>((
            ports,
            RecvSockets {
                audio,
                video,
                audio_rtcp,
                video_rtcp,
            },
        ))
    };
    if let Some(preferred) = preferred {
        match bind_pair(preferred.audio, preferred.video) {
            Ok((ports, sockets)) => {
                info!(%local, requested = ?preferred, actual = ?ports, "recv sockets bound at requested ports");
                return Ok((ports, sockets));
            }
            Err(e) => {
                let (ports, sockets) = bind_pair(0, 0)?;
                warn!(error = %e, %local, requested = ?preferred, actual = ?ports, "preferred RTP ports unavailable, fall back to ephemeral");
                return Ok((ports, sockets));
            }
        }
    }
    // preferred=None: 直接要临时端口 (0), 日志里 actual 就是 OS 分配的真实端口
    let (ports, sockets) = bind_pair(0, 0)?;
    info!(%local, requested = "ephemeral", actual = ?ports, "recv sockets bound at ephemeral ports");
    Ok((ports, sockets))
}

/// 来电振铃等待用户接听的最长时间, 超时自动拒接, 避免对端挂死在 ringing
pub const INCOMING_TIMEOUT: Duration = Duration::from_secs(30);

/// SIP 通话 ICE 配置.
#[derive(Debug, Clone, Default)]
pub struct SipIceConfig {
    /// 是否在 SIP offer/answer 中附带 ICE 参数并走 nicesink/nicesrc.
    /// 对端不回 ICE 时自动回退普通 RTP.
    pub enabled: bool,
    /// STUN URI (如 `stun://stun.miwifi.com:3478`); None = 仅 host 候选.
    pub stun: Option<String>,
}

/// 注册身份: 只在 SipClient 创建时使用, 变更需要重建 client 并重新注册.
#[derive(Debug, Clone)]
pub struct SipIdentity {
    /// SIP 服务器地址 (注册与呼叫都走它)
    pub server: SocketAddr,
    /// SIP 账号 (同时作为注册用户名)
    pub username: String,
    /// 账号密码 (digest 鉴权)
    pub password: String,
    /// 注册有效期 (秒), 续期按 75% 提前
    pub expires: u32,
    /// 强制绑定的本机 IPv4 网卡; None 走 ipcam_sip::local_ipv4() 自动选
    pub local_ip: Option<Ipv4Addr>,
}

/// 非核心 SIP 通话配置: 每通电话开始时取快照, 变更只影响下一通.
#[derive(Debug, Clone)]
pub struct CallConfig {
    /// 通话时回传给对端的音频源 (麦克风/文件)
    pub audio_src: TrackSource,
    /// 通话时发给对端的视频源 (相机/文件/RTSP)
    pub video_src: TrackSource,
    /// 视频限宽 (对端解码能力, 超宽源降采样); 0 = 不限
    pub max_width: u32,
    /// 通话 RTP 首选接收端口 (音频, 视频); 默认 RtpPorts::DEFAULT.
    /// 主叫/被叫都先尝试它, 被占时回退临时端口, 见 `bind_recv_sockets`
    pub rtp_ports: RtpPorts,
    /// SIP 通话 ICE 配置 (默认关闭, 保持原有普通 RTP 行为).
    pub ice: SipIceConfig,
}

/// SIP 配置: 服务器账号 + 本机媒体源, 由 UI 入口装配.
/// `rtp_ports` 允许自定义, 默认 (40000, 40002).
#[derive(Debug)]
pub struct GuiSipConfig {
    /// SIP 服务器地址 (注册与呼叫都走它)
    pub server: SocketAddr,
    /// SIP 账号 (同时作为注册用户名)
    pub username: String,
    /// 账号密码 (digest 鉴权)
    pub password: String,
    /// 注册有效期 (秒), 续期按 75% 提前
    pub expires: u32,
    /// 强制绑定的本机 IPv4 网卡; None 走 ipcam_sip::local_ipv4() 自动选
    pub local_ip: Option<Ipv4Addr>,
    /// 通话时回传给对端的音频源 (麦克风/文件)
    pub audio_src: TrackSource,
    /// 通话时发给对端的视频源 (相机/文件/RTSP)
    pub video_src: TrackSource,
    /// 视频限宽 (对端解码能力, 超宽源降采样); 0 = 不限
    pub max_width: u32,
    /// 通话 RTP 首选接收端口 (音频, 视频); 默认 RtpPorts::DEFAULT.
    /// 主叫/被叫都先尝试它, 被占时回退临时端口, 见 `bind_recv_sockets`
    pub rtp_ports: RtpPorts,
    /// SIP 通话 ICE 配置 (默认关闭, 保持原有普通 RTP 行为).
    pub ice: SipIceConfig,
}

impl Default for GuiSipConfig {
    fn default() -> Self {
        Self {
            server: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5060)),
            username: Default::default(),
            password: Default::default(),
            expires: 3600,
            local_ip: Default::default(),
            audio_src: TrackSource::Mic,
            video_src: TrackSource::LocalCamera { device: None },
            max_width: Default::default(),
            rtp_ports: RtpPorts::DEFAULT,
            ice: SipIceConfig::default(),
        }
    }
}

impl GuiSipConfig {
    /// 启动聚合配置中的注册身份.
    pub fn identity(&self) -> SipIdentity {
        SipIdentity {
            server: self.server,
            username: self.username.clone(),
            password: self.password.clone(),
            expires: self.expires,
            local_ip: self.local_ip,
        }
    }

    /// 启动聚合配置中的通话配置.
    pub fn call(&self) -> CallConfig {
        CallConfig {
            audio_src: self.audio_src.clone(),
            video_src: self.video_src.clone(),
            max_width: self.max_width,
            rtp_ports: self.rtp_ports,
            ice: self.ice.clone(),
        }
    }
}

/// 当前通话的控制通道发送端 (存入槽位, UI 发 Hangup 时取出发送).
/// Some = 通话中/响铃中, None = 空闲. WorkerCmd::Hangup → call_ctl_tx.try_send()
pub type CallCtlTx = Arc<Mutex<Option<mpsc::Sender<WorkerCmd>>>>;

/// 每通电话的退出清理: 占线槽位 + re-INVITE 路由.
///
/// 正常路径调用 `clear()`; panic 或任务 abort 跳过 `clear()` 时由 Drop
/// 兜底: 先补发 `UiEvent::Failed` 让 UI 回 Idle, 再清槽位/路由.
pub(crate) struct CallGuard {
    slot: CallCtlTx,
    route: Option<(CallRoutes, DialogId)>,
    /// panic/abort 时补发 Failed, 让 UI 回 Idle; 正常 clear 路径不持有.
    ui: Option<UiHandle>,
    armed: bool,
}

impl CallGuard {
    #[cfg(test)]
    pub fn new(slot: CallCtlTx) -> Self {
        Self {
            slot,
            route: None,
            ui: None,
            armed: true,
        }
    }

    /// 生产路径: 异常退出时除了清 slot/路由, 还要让 UI 回 Idle.
    pub fn with_ui(slot: CallCtlTx, ui: UiHandle) -> Self {
        Self {
            slot,
            route: None,
            ui: Some(ui),
            armed: true,
        }
    }

    /// 接管一个已登记的路由 (来电在 dispatch 里先登记再 spawn).
    pub fn watch_route(&mut self, routes: CallRoutes, id: DialogId) {
        self.route = Some((routes, id));
    }

    /// 登记并接管 re-INVITE 路由 (主叫在 INVITE 200 OK 后调用).
    pub fn register_route(
        &mut self,
        routes: CallRoutes,
        id: DialogId,
        update_tx: mpsc::Sender<UpdateMsg>,
    ) {
        routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), update_tx);
        self.watch_route(routes, id);
    }

    /// 正常收尾: 释放占线、摘除路由, 并解除 Drop 兜底.
    ///
    /// 调用方应先发终态 UI 事件再 `clear()`, 避免新通话在两步之间占槽后被
    /// 旧的 `Terminated`/`Failed` 事件覆盖.
    pub fn clear(&mut self) {
        let had_slot = self.slot.lock().take().is_some();
        let had_route = self.route.is_some();
        self.clear_route();
        self.armed = false;
        // 身份重载的空闲检查依赖这两项; 日志用于确认“UI 已回 Idle,
        // 但 slot/routes 尚未清空”的挂断回收窗口是否真的被触发.
        info!(had_slot, had_route, "call resources cleared");
    }

    fn clear_route(&mut self) {
        if let Some((routes, id)) = self.route.take() {
            routes.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if self.armed {
            let had_slot = self.slot.lock().is_some();
            let had_route = self.route.is_some();
            warn!(had_slot, had_route, "call guard dropped without clear");
            // 先发终态事件再释放槽位: 新通话必须等事件入队后才能占槽,
            // 避免旧 Failed 迟到把新通话打回 Idle.
            if let Some(ui) = &self.ui {
                // Drop 可能发生在 panic unwind 中; 不让 UI 投递失败变成
                // double panic, 清理动作必须继续.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ui.post(UiEvent::Failed {
                        reason: "通话任务异常退出".into(),
                    });
                }));
            }
            *self.slot.lock() = None;
            self.clear_route();
        }
    }
}

/// CLI 覆盖项: GUI 入口的每个参数都是可选覆盖, 缺省由 sip_settings::resolve
/// 按 "kv > 内置默认" 补全为 GuiSipConfig. 媒体源/端口/ICE 保持 CLI 原始
/// 字符串与语义, 合成时才经 parse_track_source 解析 (与原 main.rs 一致).
#[derive(Debug, Default, Clone)]
pub struct GuiSipOverrides {
    /// SIP 服务器地址覆盖 (注册与呼叫都走它)
    pub server: Option<SocketAddr>,
    /// SIP 账号覆盖 (同时作为注册用户名)
    pub username: Option<String>,
    /// 账号密码覆盖 (digest 鉴权)
    pub password: Option<String>,
    /// 注册有效期覆盖 (秒)
    pub expires: Option<u32>,
    /// 强制绑定的本机网卡覆盖; 仅支持 IPv4, 给 IPv6 直接报错 (与原 CLI 一致)
    pub local_ip: Option<IpAddr>,
    /// 视频源覆盖, CLI 原始串: "camera[:设备]" / "file:路径" / "rtsp://..."
    pub video_src: Option<String>,
    /// 音频源覆盖, CLI 原始串: "mic" / "file:路径"
    pub audio_src: Option<String>,
    /// 视频限宽覆盖 (对端解码能力); 0 = 不限
    pub max_width: Option<u32>,
    /// SIP ICE 开关覆盖
    pub ice: Option<bool>,
    /// STUN URI 覆盖 (空串 = 仅 host 候选)
    pub stun: Option<String>,
    /// 视频 RTP 首选端口覆盖
    pub video_rtp_port: Option<u16>,
    /// 音频 RTP 首选端口覆盖
    pub audio_rtp_port: Option<u16>,
}

impl GuiSipOverrides {
    /// 每通电话现读 kv 生成不可变快照.
    ///
    /// 解析失败直接返回错误, 由通话入口拒绝/中止并通知 UI, 不静默沿用旧配置.
    /// `Store` 每次独立打开, 不与 UI 线程的 `Rc<Store>` 共享.
    pub(crate) fn load_call_config(&self) -> anyhow::Result<Arc<CallConfig>> {
        let store = crate::store::Store::open()?;
        crate::sip_settings::resolve_call(&store, self).map(Arc::new)
    }
}

/// Dial 预检查返回: (被叫 URI, 控制通道接收端) 给 handle_outgoing 用.
/// 被叫 URI 来自 prepare_dial 的 callee_uri() 转换.
///
/// ```mermaid
/// sequenceDiagram
///     participant UI
///     participant handle_cmd
///     participant prepare_dial
///     participant CTX[CallCtlTx slot]
///
///     UI->>+handle_cmd: cmd_tx.send(Dial)
///     handle_cmd->>+prepare_dial: prepare_dial()
///     prepare_dial->>CTX: lock()
///     prepare_dial->>CTX: slot = Some(call_ctl_tx)
///     prepare_dial-->>-handle_cmd: (callee, call_answer_ctl_rx)
///     Note over handle_cmd: spawn handle_outgoing(call_answer_ctl_rx)
/// ```
pub type DialPrep = (rsip::Uri, mpsc::Receiver<WorkerCmd>);

/// 一路通话的公共上下文: 主叫 (OutgoingCtx 内嵌) 被叫 (直接当作 ctx)
/// 共用, 在 spawn 通话任务时打包, 整个通话生命周期内共享
///
/// ```mermaid
/// sequenceDiagram
///     participant handle_cmd
///     participant CTX[CallCtlTx slot]
///     participant call_loop
///     participant RSL[run_dialog_state_loop]
///
///     Note over handle_cmd: Dial 时
///     handle_cmd->>CTX: slot = Some(call_ctl_tx)
///     handle_cmd->>call_loop: spawn(call_answer_ctl_rx, update_rx)
///
///     Note over CTX: Hangup 时
///     CTX-->>call_loop: call_ctl_tx.send(Hangup)
///     call_loop->>call_loop: dialog.bye_with_headers()
///
///     Note over RSL: re-INVITE 时
///     RSL->>call_loop: update_rx.send((req, reply_tx))
///     call_loop->>RSL: reply_tx.send(answer SDP)
/// ```
pub(crate) struct CallBase {
    /// 本通电话的非核心 SIP 配置快照 (媒体源/RTP 端口/ICE)
    pub call: Arc<CallConfig>,
    /// UI 事件回投句柄
    pub ui: UiHandle,
    /// 视频帧回调 (对端画面送 GUI 上屏)
    pub tap: VideoFrameSink,
    /// 本机 IPv4 (用于 re-INVITE answer 的 c= 行)
    pub local: Ipv4Addr,
    /// 用户操作控制通道接收端: Hangup 时 call_ctl_tx 取出发送, 这里接收.
    /// 被叫等待时收到 Hangup → Reject; 通话中收到 Hangup → BYE
    pub call_answer_ctl_rx: mpsc::Receiver<WorkerCmd>,
    /// re-INVITE 更新消息通道接收端: forward_update 经 CallRoutes 路由,
    /// 把请求发到 update_rx, 通话任务处理后经 oneshot 回 answer SDP
    pub update_rx: mpsc::Receiver<UpdateMsg>,
}

/// 从 INVITE 的 From 头提取主叫号码 (sip:<user>@host 的 user 段)
pub fn caller_from_request(req: &rsip::Request) -> String {
    use rsipstack::sip::HeadersExt;
    req.from_header()
        .ok()
        .and_then(|h| h.uri().ok())
        .and_then(|u| u.auth.map(|a| a.user))
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn dialog_id() -> DialogId {
        DialogId {
            call_id: "call-1".into(),
            local_tag: "local".into(),
            remote_tag: "remote".into(),
        }
    }

    #[test]
    fn call_guard_clears_slot_on_drop() {
        let slot: CallCtlTx = Arc::new(Mutex::new(None));
        let (tx, _rx) = mpsc::channel(1);
        {
            let _guard = CallGuard::new(slot.clone());
            *slot.lock() = Some(tx);
            assert!(slot.lock().is_some());
        }
        assert!(slot.lock().is_none());
    }

    #[test]
    fn call_guard_clear_does_not_clear_next_call() {
        let slot: CallCtlTx = Arc::new(Mutex::new(None));
        let (tx, _rx) = mpsc::channel(1);
        let mut guard = CallGuard::new(slot.clone());
        *slot.lock() = Some(tx);

        guard.clear();
        assert!(slot.lock().is_none());

        // 旧任务退出前, 新通话已占用槽位: 旧 guard 不得再清一次.
        let (next_tx, _next_rx) = mpsc::channel(1);
        *slot.lock() = Some(next_tx);
        drop(guard);
        assert!(slot.lock().is_some());
    }

    #[test]
    fn call_guard_removes_route_on_drop() {
        let routes: CallRoutes = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let id = dialog_id();
        let (tx, _rx) = mpsc::channel(1);
        routes.lock().unwrap().insert(id.clone(), tx);

        {
            let mut guard = CallGuard::new(Arc::new(Mutex::new(None)));
            guard.watch_route(routes.clone(), id.clone());
            assert!(routes.lock().unwrap().contains_key(&id));
        }

        assert!(routes.lock().unwrap().get(&id).is_none());
    }

    /// preferred=None (强制临时端口): 拿到非 0 端口, 音/视频不同;
    /// socket 活着期间端口确实被占住
    #[test]
    fn forced_ephemeral_binding_gets_ports() {
        let (ports, _sockets) = bind_recv_sockets(LOOPBACK, None).unwrap();
        assert_ne!(ports.audio, 0);
        assert_ne!(ports.video, 0);
        assert_ne!(ports.audio, ports.video);
        assert!(
            std::net::UdpSocket::bind((LOOPBACK, ports.audio)).is_err(),
            "socket must keep the audio port occupied"
        );
    }

    /// 首选端口空闲时按配置绑; 端口值原样返回 (主叫/被叫共用)
    #[test]
    fn preferred_ports_are_used_when_free() {
        // 先问 OS 要两个临时端口再立刻释放, 得到两个当前大概率空闲的
        // 端口号当"配置值", 避免测试钉死端口撞车
        let (free, _tmp) = bind_recv_sockets(LOOPBACK, None).unwrap();
        drop(_tmp);
        let (ports, _sockets) = bind_recv_sockets(LOOPBACK, Some(free)).unwrap();
        assert_eq!(ports, free);
    }

    /// 首选端口已被占 (同机另一个通话进程) 时回退临时端口,
    /// 且回退端口不等于被占的配置值
    #[test]
    fn preferred_ports_fall_back_when_occupied() {
        let (occupied, _blockers) = bind_recv_sockets(LOOPBACK, None).unwrap();
        let (ports, _sockets) = bind_recv_sockets(LOOPBACK, Some(occupied)).unwrap();
        assert_ne!(ports.audio, occupied.audio);
        assert_ne!(ports.video, occupied.video);
        assert_ne!(ports.audio, ports.video);
    }
}
