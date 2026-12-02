//! SIP 通话设置卡: 启动时把 "CLI 覆盖 > kv > 内置默认" 合成 GuiSipConfig,
//! 并装配设置页 SIP 卡片的写 kv 回调. 非核心通话参数下一通生效; 注册身份
//! (server/账号/密码/expires/local_ip) 写 kv 后点“应用并重连”生效.
//!
//! kv 缺失时用内置默认播种, 设置页总要有值可显示; 播种值是内置默认而非
//! CLI 覆盖 — 覆盖只影响本次启动, 不落库.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::rc::Rc;

use anyhow::bail;
use slint::ComponentHandle as _;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info, warn};

use crate::MainWindow;
use crate::app::{NoticeKind, NoticeLevel};
use crate::bridge::WorkerCmd;
use crate::session::{
    CallConfig, DEFAULT_AUDIO_RTP_PORT, DEFAULT_VIDEO_RTP_PORT, GuiSipConfig, GuiSipOverrides,
    RtpPorts, SipIceConfig, SipIdentity,
};
use crate::store::Store;

/// kv 键: SIP 服务器地址 (ip:port).
pub(crate) const KV_SIP_SERVER: &str = "sip_server";
/// kv 键: SIP 账号 (同时作为注册用户名).
pub(crate) const KV_SIP_USERNAME: &str = "sip_username";
/// kv 键: 账号密码 (digest 鉴权).
pub(crate) const KV_SIP_PASSWORD: &str = "sip_password";
/// kv 键: 注册有效期 (秒).
pub(crate) const KV_SIP_EXPIRES: &str = "sip_expires";
/// kv 键: SIP ICE 开关 ("1"/"0").
pub(crate) const KV_SIP_ICE: &str = "sip_ice";
/// kv 键: SIP STUN URI; 显式置空 = 仅 host 候选.
pub(crate) const KV_SIP_STUN: &str = "sip_stun";
/// kv 键: 强制绑定的本机 IPv4 网卡; 留空 = 自动选择网卡.
pub(crate) const KV_SIP_LOCAL_IP: &str = "sip_local_ip";
/// kv 键: 视频源原始串 ("camera[:设备]" / "file:路径" / "rtsp://...").
pub(crate) const KV_SIP_VIDEO_SRC: &str = "sip_video_src";
/// kv 键: 音频源原始串 ("mic" / "file:路径").
pub(crate) const KV_SIP_AUDIO_SRC: &str = "sip_audio_src";
/// kv 键: 视频限宽 (对端解码能力); 0 = 不限.
pub(crate) const KV_SIP_MAX_WIDTH: &str = "sip_max_width";
/// kv 键: 被叫侧音频 RTP 首选端口.
pub(crate) const KV_SIP_RTP_AUDIO: &str = "sip_rtp_audio";
/// kv 键: 被叫侧视频 RTP 首选端口.
pub(crate) const KV_SIP_RTP_VIDEO: &str = "sip_rtp_video";

/// 内置默认 SIP 服务器地址 (与原 CLI default_value 一致).
const DEFAULT_SERVER: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 11, 17), 5062));
/// 内置默认账号.
const DEFAULT_USERNAME: &str = "9999";
/// 内置默认密码.
const DEFAULT_PASSWORD: &str = "changeme";
/// 内置默认注册有效期 (秒).
const DEFAULT_EXPIRES: u32 = 60;
/// 内置默认视频源.
const DEFAULT_VIDEO_SRC: &str = "camera";
/// 内置默认音频源.
const DEFAULT_AUDIO_SRC: &str = "mic";
/// 内置默认视频限宽.
const DEFAULT_MAX_WIDTH: u32 = 1920;
/// 内置默认 STUN URI.
const DEFAULT_STUN: &str = "stun://stun.miwifi.com:3478";

/// 读 kv; 缺失时用默认值播种并返回默认 (设置页总要有值可显示).
/// 读取出错记日志回退默认 (库刚打开, 出错属异常路径).
/// 每次读取都打一条 INFO, 便于现场核对空的/异常的 kv 值 (密码与媒体源脱敏).
fn kv_or_seed(store: &Store, key: &str, default: &str) -> String {
    let (value, source) = match store.kv_get(key) {
        Ok(Some(v)) => (v, "kv"),
        Ok(None) => {
            if let Err(e) = store.kv_set(key, default) {
                error!(err = %e, key, "seed sip setting failed");
            }
            (default.to_string(), "seed")
        }
        Err(e) => {
            error!(err = %e, key, "read sip setting failed");
            (default.to_string(), "default")
        }
    };
    info!(key, value = %redact_kv(key, &value), source, "sip setting");
    value
}

/// 日志脱敏: 密码不落日志; 媒体源 URL 可能带 user:pass, 去掉 userinfo.
fn redact_kv(key: &str, value: &str) -> String {
    if key == KV_SIP_PASSWORD {
        return "<redacted>".to_string();
    }
    if key == KV_SIP_VIDEO_SRC || key == KV_SIP_AUDIO_SRC {
        return redact_url_credentials(value);
    }
    value.to_string()
}

/// rtsp://user:pass@host/path → rtsp://***@host/path; 无 userinfo 原样返回.
fn redact_url_credentials(value: &str) -> String {
    let Some((scheme, rest)) = value.split_once("://") else {
        return value.to_string();
    };
    let Some((_, host)) = rest.split_once('@') else {
        return value.to_string();
    };
    format!("{scheme}://***@{host}")
}

/// 解析 kv 字符串; 空值视为未配置, 静默回退默认; 非空但非法才记警告 —
/// 坏 kv 不该让 GUI 起不来, 卡片显示生效值 (回退结果), 用户重输即修复.
fn parse_kv<T>(key: &str, raw: &str, default: T) -> T
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let raw = raw.trim();
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<T>() {
        Ok(v) => v,
        Err(e) => {
            warn!(
                key,
                raw,
                error = %e,
                "invalid sip setting in kv, fall back to default"
            );
            default
        }
    }
}

/// 通话配置数值项: 空值用默认; 非空但非法直接报错, 由通话入口通知 UI.
/// 与 `parse_kv` 不同, 这里不静默回退 — 坏配置必须让本次通话显式失败.
fn parse_call_kv<T>(key: &str, raw: &str, default: T) -> anyhow::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(default);
    }
    raw.parse::<T>()
        .map_err(|e| anyhow::anyhow!("{key} value {raw:?} is invalid: {e}"))
}

/// 合成最终 SIP 配置: CLI 覆盖 > kv > 内置默认; kv 缺失时播种内置默认.
/// 媒体源解析与 local_ip 仅 IPv4 的报错语义与原 main.rs 装配完全一致.
///
/// # Arguments
///
/// * `store`: kv 持久化
/// * `over`: CLI 覆盖项, 全部 None 时完全由 kv/默认决定
///
/// returns: anyhow::Result<GuiSipConfig>
///
/// # Examples
///
/// ```
///
/// ```
pub fn resolve(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<GuiSipConfig> {
    let identity = resolve_identity(store, over)?;
    let call = resolve_call(store, over)?;
    Ok(GuiSipConfig {
        server: identity.server,
        username: identity.username,
        password: identity.password,
        expires: identity.expires,
        local_ip: identity.local_ip,
        audio_src: call.audio_src,
        video_src: call.video_src,
        max_width: call.max_width,
        rtp_ports: call.rtp_ports,
        ice: call.ice,
    })
}

/// 只解析注册身份 (server/账号/密码/expires/local_ip).
pub fn resolve_identity(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<SipIdentity> {
    let server = over.server.unwrap_or_else(|| {
        parse_kv(
            KV_SIP_SERVER,
            &kv_or_seed(store, KV_SIP_SERVER, &DEFAULT_SERVER.to_string()),
            DEFAULT_SERVER,
        )
    });
    let username = over
        .username
        .clone()
        .unwrap_or_else(|| kv_or_seed(store, KV_SIP_USERNAME, DEFAULT_USERNAME));
    let password = over
        .password
        .clone()
        .unwrap_or_else(|| kv_or_seed(store, KV_SIP_PASSWORD, DEFAULT_PASSWORD));
    let expires = over.expires.unwrap_or_else(|| {
        parse_kv(
            KV_SIP_EXPIRES,
            &kv_or_seed(store, KV_SIP_EXPIRES, &DEFAULT_EXPIRES.to_string()),
            DEFAULT_EXPIRES,
        )
    });
    // CLI 只收 IPv4 (与原 main.rs 一致, IPv6 直接报错); kv 存 IP 字符串,
    // 留空/缺失 = 自动选网卡, 非法值忽略并记警告
    let local_ip = match over.local_ip {
        Some(IpAddr::V4(v4)) => Some(v4),
        Some(IpAddr::V6(_)) => bail!("only support IPv4 for now!"),
        None => {
            let raw = kv_or_seed(store, KV_SIP_LOCAL_IP, "");
            if raw.trim().is_empty() {
                None
            } else {
                match raw.trim().parse::<IpAddr>() {
                    Ok(IpAddr::V4(v4)) => Some(v4),
                    Ok(IpAddr::V6(_)) => {
                        warn!(raw, "sip local_ip in kv is IPv6, ignored (IPv4 only)");
                        None
                    }
                    Err(_) => {
                        warn!(raw, "sip local_ip in kv unparsable, ignored");
                        None
                    }
                }
            }
        }
    };
    Ok(SipIdentity {
        server,
        username,
        password,
        expires,
        local_ip,
    })
}

/// “应用并重连”专用: 严格解析注册身份, 坏值直接报错, 不静默回退默认.
///
/// 与 [`resolve_identity`] 的区别:
/// - server/expires 显式清空或非法 → Err, 不回退内置默认;
/// - server 端口 0、空账号、`expires = 0` → Err;
/// - local_ip 非空必须是 IPv4, 非法不再静默忽略;
/// - CLI 覆盖仍然优先, 被覆盖的 kv 值不参与解析.
pub fn resolve_identity_for_apply(
    store: &Store,
    over: &GuiSipOverrides,
) -> anyhow::Result<SipIdentity> {
    Ok(SipIdentity {
        server: apply_server(store, over)?,
        username: apply_username(store, over)?,
        password: apply_password(store, over),
        expires: apply_expires(store, over)?,
        local_ip: apply_local_ip(store, over)?,
    })
}

/// server: CLI 覆盖或严格解析 kv; 端口 0 视为非法.
fn apply_server(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<SocketAddr> {
    let server = match over.server {
        Some(server) => server,
        None => {
            let raw = kv_or_seed(store, KV_SIP_SERVER, &DEFAULT_SERVER.to_string());
            parse_apply::<SocketAddr>(KV_SIP_SERVER, &raw)?
        }
    };
    if server.port() == 0 {
        bail!("{KV_SIP_SERVER} port must not be 0");
    }
    Ok(server)
}

/// 账号: CLI 覆盖或 kv; 空账号视为非法.
fn apply_username(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<String> {
    let username = match &over.username {
        Some(username) => username.trim().to_string(),
        None => kv_or_seed(store, KV_SIP_USERNAME, DEFAULT_USERNAME)
            .trim()
            .to_string(),
    };
    if username.is_empty() {
        bail!("{KV_SIP_USERNAME} must not be empty");
    }
    Ok(username)
}

/// 密码: CLI 覆盖或 kv. 允许为空 (部分内网服务器不校验); 不 trim.
fn apply_password(store: &Store, over: &GuiSipOverrides) -> String {
    over.password
        .clone()
        .unwrap_or_else(|| kv_or_seed(store, KV_SIP_PASSWORD, DEFAULT_PASSWORD))
}

/// 有效期: CLI 覆盖或严格解析 kv; 0 视为非法.
fn apply_expires(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<u32> {
    let expires = match over.expires {
        Some(expires) => expires,
        None => {
            let raw = kv_or_seed(store, KV_SIP_EXPIRES, &DEFAULT_EXPIRES.to_string());
            parse_apply::<u32>(KV_SIP_EXPIRES, &raw)?
        }
    };
    if expires == 0 {
        bail!("{KV_SIP_EXPIRES} must be greater than 0");
    }
    Ok(expires)
}

/// 本机 IP: 空 = 自动选网卡; 非空必须是 IPv4.
fn apply_local_ip(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<Option<Ipv4Addr>> {
    match over.local_ip {
        Some(IpAddr::V4(v4)) => Ok(Some(v4)),
        Some(IpAddr::V6(_)) => bail!("only support IPv4 for now!"),
        None => {
            let raw = kv_or_seed(store, KV_SIP_LOCAL_IP, "");
            let raw = raw.trim();
            if raw.is_empty() {
                return Ok(None);
            }
            match raw.parse::<IpAddr>() {
                Ok(IpAddr::V4(v4)) => Ok(Some(v4)),
                Ok(IpAddr::V6(_)) => bail!("{KV_SIP_LOCAL_IP} supports IPv4 only"),
                Err(e) => bail!("{KV_SIP_LOCAL_IP} value {raw:?} is invalid: {e}"),
            }
        }
    }
}

/// 严格解析非空字符串; 空串直接报错 (应用路径不接受静默默认).
fn parse_apply<T>(key: &str, raw: &str) -> anyhow::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("{key} must not be empty");
    }
    raw.parse::<T>()
        .map_err(|e| anyhow::anyhow!("{key} value {raw:?} is invalid: {e}"))
}

/// 取 CLI 覆盖或 kv 字符串; kv 缺失时播种默认.
fn over_or_kv(over: Option<&str>, store: &Store, key: &str, default: &str) -> String {
    over.map(str::to_owned)
        .unwrap_or_else(|| kv_or_seed(store, key, default))
}

/// 数值项: CLI 覆盖优先, 否则读 kv 并严格解析.
fn over_or_kv_num<T>(over: Option<T>, store: &Store, key: &str, default: T) -> anyhow::Result<T>
where
    T: std::str::FromStr + std::fmt::Display,
    T::Err: std::fmt::Display,
{
    match over {
        Some(v) => Ok(v),
        None => parse_call_kv(key, &kv_or_seed(store, key, &default.to_string()), default),
    }
}

/// 媒体源: CLI 覆盖或 kv 原始串, 再解析为 `TrackSource`.
fn over_or_kv_source(
    over: Option<&str>,
    store: &Store,
    key: &str,
    default: &str,
) -> anyhow::Result<ipcam_gst::TrackSource> {
    let raw = over_or_kv(over, store, key, default);
    ipcam_gst::parse_track_source(&raw).map_err(anyhow::Error::msg)
}

/// 只解析非核心通话配置 (媒体源/限宽/RTP 端口/ICE/STUN).
pub fn resolve_call(store: &Store, over: &GuiSipOverrides) -> anyhow::Result<CallConfig> {
    // 源存 CLI 原始串, 合成时才解析 (与原 main.rs 相同, 解析错直接报错)
    let video_src = over_or_kv_source(
        over.video_src.as_deref(),
        store,
        KV_SIP_VIDEO_SRC,
        DEFAULT_VIDEO_SRC,
    )?;
    let audio_src = over_or_kv_source(
        over.audio_src.as_deref(),
        store,
        KV_SIP_AUDIO_SRC,
        DEFAULT_AUDIO_SRC,
    )?;
    let max_width = over_or_kv_num(over.max_width, store, KV_SIP_MAX_WIDTH, DEFAULT_MAX_WIDTH)?;
    let ice = over
        .ice
        .unwrap_or_else(|| kv_or_seed(store, KV_SIP_ICE, "0") == "1");
    // STUN 与原 main.rs 一致: 空串 = None (仅 host 候选), 不 trim
    let stun = over_or_kv(over.stun.as_deref(), store, KV_SIP_STUN, DEFAULT_STUN);
    let stun = (!stun.is_empty()).then_some(stun);
    let video_rtp_port = over_or_kv_num(
        over.video_rtp_port,
        store,
        KV_SIP_RTP_VIDEO,
        DEFAULT_VIDEO_RTP_PORT,
    )?;
    let audio_rtp_port = over_or_kv_num(
        over.audio_rtp_port,
        store,
        KV_SIP_RTP_AUDIO,
        DEFAULT_AUDIO_RTP_PORT,
    )?;
    Ok(CallConfig {
        audio_src,
        video_src,
        max_width,
        rtp_ports: RtpPorts {
            audio: audio_rtp_port,
            video: video_rtp_port,
        },
        ice: SipIceConfig { enabled: ice, stun },
    })
}

/// SIP 设置页回显值: resolve 合成结果的字符串形式, 启动时刷进卡片输入框
/// (媒体源从 TrackSource 反向序列化, 与 parse_track_source 语法一一对应).
pub(crate) struct SipUiStrings {
    pub server: String,
    pub username: String,
    pub password: String,
    pub expires: String,
    pub stun: String,
    pub local_ip: String,
    pub video_src: String,
    pub audio_src: String,
    pub max_width: String,
    pub rtp_audio: String,
    pub rtp_video: String,
}

/// TrackSource 反向序列化为 CLI 原始串 (file:路径 / rtsp://uri / camera[:设备] / mic).
fn src_raw(src: &ipcam_gst::TrackSource) -> String {
    match src {
        ipcam_gst::TrackSource::File(p) => format!("file:{}", p.display()),
        ipcam_gst::TrackSource::Rtsp { uri } => uri.clone(),
        ipcam_gst::TrackSource::LocalCamera { device: None } => "camera".to_string(),
        ipcam_gst::TrackSource::LocalCamera { device: Some(d) } => format!("camera:{d}"),
        ipcam_gst::TrackSource::Mic => "mic".to_string(),
    }
}

/// GuiSipConfig → 卡片回显字符串.
pub(crate) fn ui_strings(cfg: &GuiSipConfig) -> SipUiStrings {
    SipUiStrings {
        server: cfg.server.to_string(),
        username: cfg.username.clone(),
        password: cfg.password.clone(),
        expires: cfg.expires.to_string(),
        stun: cfg.ice.stun.clone().unwrap_or_default(),
        local_ip: cfg.local_ip.map(|ip| ip.to_string()).unwrap_or_default(),
        video_src: src_raw(&cfg.video_src),
        audio_src: src_raw(&cfg.audio_src),
        max_width: cfg.max_width.to_string(),
        rtp_audio: cfg.rtp_ports.audio.to_string(),
        rtp_video: cfg.rtp_ports.video.to_string(),
    }
}

/// 装配 SIP 设置页回调: 文本项 trim 后写 kv, ICE 开关写 "1"/"0";
/// 数字项在 Rust 侧解析, 非法输入不写 kv. 非核心通话配置下一通生效,
/// 注册身份字段保存后提示点“应用并重连”.
///
/// # Arguments
///
/// * `ui`: 主窗口
/// * `store`: kv 持久化
pub(crate) fn wire_sip_settings(
    ui: &MainWindow,
    store: &Rc<Store>,
    cmd_tx: &UnboundedSender<WorkerCmd>,
) {
    wire_sip_server(ui, store);
    wire_sip_username(ui, store);
    wire_sip_password(ui, store);
    wire_sip_expires(ui, store);
    wire_sip_stun(ui, store);
    wire_sip_local_ip(ui, store);
    wire_sip_video_src(ui, store);
    wire_sip_audio_src(ui, store);
    wire_sip_max_width(ui, store);
    wire_sip_ice(ui, store);
    wire_sip_rtp_audio(ui, store);
    wire_sip_rtp_video(ui, store);
    wire_apply_identity(ui, cmd_tx);
}

/// “应用并重连”: 只发命令, 身份由 worker 现读 kv + CLI 覆盖.
/// 逐字符编辑仍然只写 kv, 不触发重建.
fn wire_apply_identity(ui: &MainWindow, cmd_tx: &UnboundedSender<WorkerCmd>) {
    let cmd_tx = cmd_tx.clone();
    ui.on_apply_sip_identity(move || {
        if let Err(e) = cmd_tx.send(WorkerCmd::ReloadIdentity) {
            error!(error = %e, "send reload identity failed");
        }
    });
}

fn save_text(store: &Store, key: &str, value: &str, label: &str) -> bool {
    let value = value.trim();
    if let Err(e) = store.kv_set(key, value) {
        error!(err = %e, key, label, "save sip setting failed");
        false
    } else {
        // 成功保存默认只弹 toast, 不刷 INFO; 排查时用
        // RUST_LOG=call_ui::sip_settings=debug 看每次写入.
        debug!(key, value = %redact_kv(key, value), label, "sip setting saved");
        true
    }
}

fn save_parsed<T>(store: &Store, key: &str, raw: &str, label: &str) -> bool
where
    T: std::str::FromStr + ToString,
{
    let Ok(n) = raw.trim().parse::<T>() else {
        debug!(key, raw, label, "ignore invalid sip setting input");
        return false;
    };
    save_text(store, key, &n.to_string(), label)
}

fn save_flag(store: &Store, key: &str, value: bool, label: &str) -> bool {
    save_text(store, key, if value { "1" } else { "0" }, label)
}

fn notify_saved_next(weak: &slint::Weak<MainWindow>) {
    if let Some(ui) = weak.upgrade() {
        ui.invoke_notify(
            NoticeLevel::Info as i32,
            NoticeKind::Raw as i32,
            "已保存, 下一通生效".into(),
        );
    }
}

fn notify_saved_apply(weak: &slint::Weak<MainWindow>) {
    if let Some(ui) = weak.upgrade() {
        ui.invoke_notify(
            NoticeLevel::Info as i32,
            NoticeKind::Raw as i32,
            "已保存, 点“应用并重连”生效".into(),
        );
    }
}

/// 媒体源非法时不写 kv, 避免下一通读取配置失败而无法起媒体.
fn source_valid(value: &str) -> bool {
    ipcam_gst::parse_track_source(value.trim()).is_ok()
}

fn wire_sip_server(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_server(move |v| {
        if save_text(&store, KV_SIP_SERVER, v.as_str(), "server") {
            notify_saved_apply(&weak);
        }
    });
}

fn wire_sip_username(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_username(move |v| {
        if save_text(&store, KV_SIP_USERNAME, v.as_str(), "username") {
            notify_saved_apply(&weak);
        }
    });
}

fn wire_sip_password(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_password(move |v| {
        if save_text(&store, KV_SIP_PASSWORD, v.as_str(), "password") {
            notify_saved_apply(&weak);
        }
    });
}

fn wire_sip_expires(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_expires(move |v| {
        if save_parsed::<u32>(&store, KV_SIP_EXPIRES, v.as_str(), "expires") {
            notify_saved_apply(&weak);
        }
    });
}

fn wire_sip_stun(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_stun(move |v| {
        if save_text(&store, KV_SIP_STUN, v.as_str(), "stun") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_local_ip(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_local_ip(move |v| {
        if save_text(&store, KV_SIP_LOCAL_IP, v.as_str(), "local ip") {
            notify_saved_apply(&weak);
        }
    });
}

fn wire_sip_video_src(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_video_src(move |v| {
        if !source_valid(v.as_str()) {
            debug!(
                key = KV_SIP_VIDEO_SRC,
                value = v.as_str(),
                "ignore invalid media source"
            );
            return;
        }
        if save_text(&store, KV_SIP_VIDEO_SRC, v.as_str(), "video src") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_audio_src(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_audio_src(move |v| {
        if !source_valid(v.as_str()) {
            debug!(
                key = KV_SIP_AUDIO_SRC,
                value = v.as_str(),
                "ignore invalid media source"
            );
            return;
        }
        if save_text(&store, KV_SIP_AUDIO_SRC, v.as_str(), "audio src") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_max_width(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_max_width(move |v| {
        if save_parsed::<u32>(&store, KV_SIP_MAX_WIDTH, v.as_str(), "max width") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_ice(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_ice(move |v| {
        if save_flag(&store, KV_SIP_ICE, v, "ice") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_rtp_audio(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_rtp_audio(move |v| {
        if save_parsed::<u16>(&store, KV_SIP_RTP_AUDIO, v.as_str(), "rtp audio") {
            notify_saved_next(&weak);
        }
    });
}

fn wire_sip_rtp_video(ui: &MainWindow, store: &Rc<Store>) {
    let (store, weak) = (store.clone(), ui.as_weak());
    ui.on_set_sip_rtp_video(move |v| {
        if save_parsed::<u16>(&store, KV_SIP_RTP_VIDEO, v.as_str(), "rtp video") {
            notify_saved_next(&weak);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        KV_SIP_EXPIRES, KV_SIP_ICE, KV_SIP_LOCAL_IP, KV_SIP_MAX_WIDTH, KV_SIP_PASSWORD,
        KV_SIP_RTP_AUDIO, KV_SIP_SERVER, KV_SIP_USERNAME, KV_SIP_VIDEO_SRC, parse_kv, redact_kv,
        resolve_call, resolve_identity_for_apply,
    };
    use crate::session::GuiSipOverrides;
    use crate::store::Store;

    fn test_store() -> Store {
        Store::open_at(Path::new(":memory:")).unwrap()
    }

    #[test]
    fn resolve_call_uses_defaults_when_kv_empty() {
        let store = test_store();
        let cfg = resolve_call(&store, &GuiSipOverrides::default()).unwrap();
        assert_eq!(cfg.max_width, 1920);
        assert_eq!(cfg.rtp_ports.audio, 40000);
        assert_eq!(cfg.rtp_ports.video, 40002);
        assert!(!cfg.ice.enabled);
        assert_eq!(cfg.ice.stun.as_deref(), Some("stun://stun.miwifi.com:3478"));
        assert!(matches!(&cfg.audio_src, ipcam_gst::TrackSource::Mic));
    }

    #[test]
    fn resolve_call_cli_overrides_win_over_kv() {
        let store = test_store();
        store.kv_set(KV_SIP_ICE, "0").unwrap();
        let over = GuiSipOverrides {
            max_width: Some(640),
            ice: Some(true),
            stun: Some(String::new()),
            audio_rtp_port: Some(45000),
            video_rtp_port: Some(45002),
            ..Default::default()
        };
        let cfg = resolve_call(&store, &over).unwrap();
        assert_eq!(cfg.max_width, 640);
        assert!(cfg.ice.enabled);
        assert_eq!(cfg.ice.stun, None);
        assert_eq!(cfg.rtp_ports.audio, 45000);
        assert_eq!(cfg.rtp_ports.video, 45002);
    }

    #[test]
    fn resolve_call_rejects_invalid_media_source() {
        let store = test_store();
        store.kv_set(KV_SIP_VIDEO_SRC, "not-a-source").unwrap();
        assert!(resolve_call(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn resolve_call_rejects_invalid_numeric_value() {
        let store = test_store();
        store.kv_set(KV_SIP_RTP_AUDIO, "not-a-port").unwrap();
        assert!(resolve_call(&store, &GuiSipOverrides::default()).is_err());
    }

    /// 每通电话各自解析: 后一次 kv 变更不影响已取出的快照.
    #[test]
    fn successive_call_configs_are_isolated() {
        let store = test_store();
        store.kv_set(KV_SIP_MAX_WIDTH, "640").unwrap();
        let over = GuiSipOverrides::default();
        let first = std::sync::Arc::new(resolve_call(&store, &over).unwrap());

        store.kv_set(KV_SIP_MAX_WIDTH, "800").unwrap();
        let second = std::sync::Arc::new(resolve_call(&store, &over).unwrap());

        assert_eq!(first.max_width, 640);
        assert_eq!(second.max_width, 800);
    }

    #[test]
    fn parse_kv_empty_or_blank_uses_default_without_warning() {
        assert_eq!(parse_kv("sip_expires", "", 60u32), 60);
        assert_eq!(parse_kv("sip_expires", "  \t", 60u32), 60);
    }

    #[test]
    fn parse_kv_trims_and_falls_back_on_invalid() {
        assert_eq!(parse_kv("sip_expires", " 120 ", 60u32), 120);
        assert_eq!(parse_kv("sip_expires", "abc", 60u32), 60);
    }

    #[test]
    fn apply_identity_uses_seeded_defaults() {
        let store = test_store();
        let id = resolve_identity_for_apply(&store, &GuiSipOverrides::default()).unwrap();
        assert_eq!(id.server.to_string(), "192.168.11.17:5062");
        assert_eq!(id.username, "9999");
        assert_eq!(id.expires, 60);
        assert_eq!(id.local_ip, None);
    }

    #[test]
    fn apply_identity_rejects_invalid_server() {
        let store = test_store();
        store.kv_set(KV_SIP_SERVER, "not-a-server").unwrap();
        assert!(resolve_identity_for_apply(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn apply_identity_rejects_zero_port() {
        let store = test_store();
        store.kv_set(KV_SIP_SERVER, "192.168.11.17:0").unwrap();
        assert!(resolve_identity_for_apply(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn apply_identity_rejects_empty_username() {
        let store = test_store();
        store.kv_set(KV_SIP_USERNAME, "  ").unwrap();
        assert!(resolve_identity_for_apply(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn apply_identity_rejects_zero_expires() {
        let store = test_store();
        store.kv_set(KV_SIP_EXPIRES, "0").unwrap();
        assert!(resolve_identity_for_apply(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn apply_identity_rejects_invalid_local_ip() {
        let store = test_store();
        store.kv_set(KV_SIP_LOCAL_IP, "not-an-ip").unwrap();
        assert!(resolve_identity_for_apply(&store, &GuiSipOverrides::default()).is_err());
    }

    #[test]
    fn apply_identity_allows_empty_local_ip() {
        let store = test_store();
        store.kv_set(KV_SIP_LOCAL_IP, "").unwrap();
        let id = resolve_identity_for_apply(&store, &GuiSipOverrides::default()).unwrap();
        assert_eq!(id.local_ip, None);
    }

    /// CLI 覆盖优先: 被覆盖的坏 kv 不参与解析, 也不能让应用失败.
    #[test]
    fn apply_identity_cli_overrides_win_over_invalid_kv() {
        let store = test_store();
        store.kv_set(KV_SIP_SERVER, "not-a-server").unwrap();
        store.kv_set(KV_SIP_USERNAME, "").unwrap();
        store.kv_set(KV_SIP_EXPIRES, "0").unwrap();
        let over = GuiSipOverrides {
            server: Some("192.168.1.10:5060".parse().unwrap()),
            username: Some("1001".into()),
            expires: Some(120),
            ..Default::default()
        };
        let id = resolve_identity_for_apply(&store, &over).unwrap();
        assert_eq!(id.server.to_string(), "192.168.1.10:5060");
        assert_eq!(id.username, "1001");
        assert_eq!(id.expires, 120);
    }

    #[test]
    fn apply_identity_rejects_cli_zero_expires() {
        let store = test_store();
        let over = GuiSipOverrides {
            expires: Some(0),
            ..Default::default()
        };
        assert!(resolve_identity_for_apply(&store, &over).is_err());
    }

    #[test]
    fn redact_kv_hides_password_and_url_userinfo() {
        assert_eq!(redact_kv(KV_SIP_PASSWORD, "changeme"), "<redacted>");
        assert_eq!(
            redact_kv(KV_SIP_VIDEO_SRC, "rtsp://user:pass@192.168.1.10/stream"),
            "rtsp://***@192.168.1.10/stream"
        );
        assert_eq!(
            redact_kv(KV_SIP_SERVER, "192.168.11.17:5062"),
            "192.168.11.17:5062"
        );
    }
}
