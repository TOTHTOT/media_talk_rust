//! 通话 GUI: Slint 三态界面 (拨号/来电/通话中), SIP 信令在后台线程.
//! 本文件只做编排 (run/smoke); 各职责在子模块:
//! app=状态机, bridge=UI↔worker 桥, props=状态→属性, wiring=回调装配,
//! keyboard=屏幕键盘引擎/控制器与属性回写, persist=SQLite 装配, session=SIP worker,
//! store=库, video=视频帧, weather=天气拉取 (Open-Meteo)
slint::include_modules!();

pub mod app;
pub mod bridge;
mod camera;
mod ice;
mod keyboard;
mod media;
mod persist;
mod props;
mod screen;
pub mod session;
pub mod sip_settings;
pub mod store;
pub mod video;
mod weather;
mod wiring;
use anyhow::Context as _;
pub use app::Phase;
pub use session::{GuiSipConfig, GuiSipOverrides};
use slint::ComponentHandle as _;
use slint::platform::{Key, WindowEvent};
use std::rc::Rc;
use tracing::info;

/// 启动通话 GUI: 主线程跑 slint 事件循环, SIP worker 在后台线程.
/// 窗口关闭后命令通道断开, worker 收到后 client.stop() 优雅退出.
///
/// # Arguments
///
/// * `over`: CLI 覆盖项; 缺省字段由 "kv > 内置默认" 补全 (sip_settings::resolve)
///
/// returns: anyhow::Result<()>
///
/// # Examples
///
/// ```
///
/// ```
pub fn run(over: GuiSipOverrides) -> anyhow::Result<()> {
    info!(gui_overrides = ?over, "start gui");

    let ui = MainWindow::new()?;
    // Kit 服务必须在窗口显示前安装 (弹层定位/选择/焦点/主题全局)
    slint_kit::install(&ui);
    let _clock_timer = props::start_clock_timer(&ui); // 保活到 ui.run() 返回

    let app: bridge::SharedApp =
        std::sync::Arc::new(parking_lot::Mutex::new(app::AppState::default()));

    // SQLite 持久化 (通讯录 + 通话记录 + kv 设置)
    let store = persist::open_store()?;
    persist::backfill_call_log(&app, &store);
    // SIP 设置合成: CLI 覆盖 > kv > 内置默认 (kv 缺失播种默认), 状态栏账号
    // 信息取自合成结果; 通话配置由 worker 每通现读.
    let cfg = sip_settings::resolve(&store, &over)?;
    let account = format!("{}@{}", cfg.username, cfg.server.ip());
    app.lock().account = account.clone();
    ui.set_account(account.into());
    let identity = cfg.identity();

    let handle = bridge::UiHandle::new(ui.as_weak(), app.clone());
    let weather_timer = setup_weather(&ui, &store, handle.clone());

    // 屏幕键盘控制器: 回调驱动引擎, 输出经 kb_flush 派发原生按键事件,
    // 由当前聚焦的 KitTextField 原生编辑器消费.
    let kb = std::rc::Rc::new(std::cell::RefCell::new(keyboard::KeyboardController::new()));
    // 中文引擎仅 linux 可用 (Task 4 接 librime); 不可用时隐藏中文模式键并回退英文
    let zh_available = kb.borrow().zh_available();
    ui.set_kb_zh_available(zh_available);
    ui.set_kb_mode(match kb.borrow().mode() {
        keyboard::Mode::Zh => 0,
        keyboard::Mode::En => 1,
        keyboard::Mode::Num => 2,
    });

    // 前端控件和后端程序通信
    let (cmd_tx, cmd_rx) = bridge::cmd_channel();
    // 视频接收的闭包 (监控查看与对讲通话共享同一个 tap)
    let tap = video::make_frame_sink(ui.as_weak());
    let (ice_ctl, _ice_worker) = setup_ice(&ui, &store, &cfg, handle.clone(), tap.clone())?;
    setup_sip_ui(&ui, &cfg);
    let worker = session::spawn(identity, over, cmd_rx, handle.clone(), tap.clone())?;

    // UI 回调 → 状态机决策 → Effect 翻译 worker 命令 → 刷属性
    let monitor = std::rc::Rc::new(std::cell::RefCell::new(camera::MonitorController::new()));
    wiring::wire_callbacks(&ui, &app, &cmd_tx, &monitor);
    wiring::wire_weather_settings(&ui, &store, handle.clone());
    ice::wire_ice(&ui, &store, &ice_ctl);
    sip_settings::wire_sip_settings(&ui, &store, &cmd_tx);
    wiring::wire_keyboard(&ui, &kb);
    // 熄屏 + 亮度: RK3566 走背光/DPMS, 其他平台只由状态栏按钮弹 toast
    let screen = std::rc::Rc::new(std::cell::RefCell::new(screen::ScreenController::new()));
    wiring::wire_screen(&ui, &screen, &store);
    persist::wire_contacts(&ui, &store);
    camera::wire_settings(&ui, &store);
    camera::wire_monitor(&ui, &store, &monitor, &tap, &handle);

    wire_keyboard_callbacks(&ui, &kb);

    ui.run()?;
    // 停掉周期天气刷新; 若恰有一次刷新在途, 异步任务拉完自己结束
    drop(weather_timer);
    persist::drain_unsaved(&app, &store);
    // 窗口已关: 显式 drop 本作用域持有的命令发送端 (回调里的克隆随窗口
    // 销毁), 通道关闭 worker 才退出; 再 join 等它补 BYE + 注销
    // (500ms + ≤2s, 收尾有界)
    drop(cmd_tx);
    worker
        .join()
        .map_err(|e| anyhow::anyhow!("worker thread panicked: {e:?}"))?;
    Ok(())
}

/// 天气: 启动先拉一次, 之后每 30min 一次; 城市/key 从 kv 回显.
fn setup_weather(
    ui: &MainWindow,
    store: &Rc<crate::store::Store>,
    handle: bridge::UiHandle,
) -> slint::Timer {
    let timer = slint::Timer::default();
    weather::refresh_async(handle.clone());
    {
        let handle = handle.clone();
        timer.start(slint::TimerMode::Repeated, weather::REFRESH, move || {
            weather::refresh_async(handle.clone())
        });
    }
    // 城市输入框初始值 (kv 读不到就是空串 = IP 自动定位)
    if let Ok(city) = store.kv_get(weather::KV_CITY) {
        ui.set_weather_city(city.unwrap_or_default().into());
    }
    // 和风 key 初始值 (kv 读不到就是空串 = Open-Meteo)
    if let Ok(key) = store.kv_get(weather::KV_KEY) {
        ui.set_weather_key(key.unwrap_or_default().into());
    }
    timer
}

/// ICE 通话 worker + 设置页三项初始化; 返回 (控制器, 保活句柄).
fn setup_ice(
    ui: &MainWindow,
    store: &Rc<crate::store::Store>,
    cfg: &GuiSipConfig,
    handle: bridge::UiHandle,
    tap: ipcam_gst::VideoFrameSink,
) -> anyhow::Result<(ice::IceController, std::thread::JoinHandle<()>)> {
    // 媒体源从 GuiSipConfig 摘录 (cfg 随后 move 进 SIP worker).
    let ice_sources = ice::IceSources {
        video_src: cfg.video_src.as_video_source(),
        audio_src: cfg.audio_src.as_audio_source(),
        max_width: cfg.max_width,
    };
    let (ctl, worker) = ice::spawn(handle, ice_sources, tap).context("spawn ice worker")?;
    if let Ok(v) = store.kv_get(ice::KV_SIGSERVER) {
        ui.set_ice_sigserver(v.unwrap_or_else(|| ice::DEFAULT_SIGSERVER.into()).into());
    }
    if let Ok(v) = store.kv_get(ice::KV_ROOM) {
        ui.set_ice_room(v.unwrap_or_else(|| ice::DEFAULT_ROOM.into()).into());
    }
    if let Ok(v) = store.kv_get(ice::KV_STUN) {
        ui.set_ice_stun(v.unwrap_or_else(|| ice::DEFAULT_STUN.into()).into());
    }
    Ok((ctl, worker))
}

/// SIP 设置卡初始值: resolve 合成结果的回显字符串.
fn setup_sip_ui(ui: &MainWindow, cfg: &GuiSipConfig) {
    let sip_ui = sip_settings::ui_strings(cfg);
    ui.set_sip_server(sip_ui.server.as_str().into());
    ui.set_sip_username(sip_ui.username.as_str().into());
    ui.set_sip_password(sip_ui.password.as_str().into());
    ui.set_sip_expires(sip_ui.expires.as_str().into());
    ui.set_sip_stun(sip_ui.stun.as_str().into());
    ui.set_sip_local_ip(sip_ui.local_ip.as_str().into());
    ui.set_sip_video_src(sip_ui.video_src.as_str().into());
    ui.set_sip_audio_src(sip_ui.audio_src.as_str().into());
    ui.set_sip_width_limit(sip_ui.max_width.as_str().into());
    ui.set_sip_rtp_audio(sip_ui.rtp_audio.as_str().into());
    ui.set_sip_rtp_video(sip_ui.rtp_video.as_str().into());
    ui.set_sip_ice_enabled(cfg.ice.enabled);
}

/// 屏幕键盘回调 → 控制器 → 输出立即同步回写属性; 回调本身跑在事件循环
/// 线程, 直接 Weak::upgrade 设置即可, 无需 invoke_from_event_loop 再排队.
///
/// 注意: 必须在 `kb_flush` 派发原生按键之前释放 `RefCell` 借用. 原生
/// 编辑器处理按键时可能触发 focus 变化, 回到 `on_kb_any_field_focused`
/// 再次 borrow 控制器; 持有借用时派发会直接 panic.
fn wire_keyboard_callbacks(
    ui: &MainWindow,
    kb: &Rc<std::cell::RefCell<keyboard::KeyboardController>>,
) {
    {
        let (kb, weak) = (kb.clone(), ui.as_weak());
        ui.on_kb_key_tapped(move |k| {
            kb_apply(&kb, &weak, |c| c.key_tapped(k.as_str()));
        });
    }
    {
        let (kb, weak) = (kb.clone(), ui.as_weak());
        ui.on_kb_backspace(move || {
            kb_apply(&kb, &weak, |c| c.backspace_tapped());
        });
    }
    {
        let (kb, weak) = (kb.clone(), ui.as_weak());
        ui.on_kb_space(move || {
            kb_apply(&kb, &weak, |c| c.space_tapped());
        });
    }
    {
        let (kb, weak) = (kb.clone(), ui.as_weak());
        ui.on_kb_candidate(move |i| {
            kb_apply(&kb, &weak, |c| c.candidate_tapped(i));
        });
    }
    {
        let (kb, weak) = (kb.clone(), ui.as_weak());
        ui.on_kb_set_mode(move |m| {
            if let Some(ui) = weak.upgrade() {
                ui.set_kb_mode(m);
            }
            kb_apply(&kb, &weak, |c| c.mode_tapped(m));
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_kb_dismiss(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_kb_visible(false);
            }
        });
    }
}

/// 在短借用内执行控制器操作并取走输出, 借用释放后再派发按键事件.
fn kb_apply(
    kb: &Rc<std::cell::RefCell<keyboard::KeyboardController>>,
    weak: &slint::Weak<MainWindow>,
    f: impl FnOnce(&mut keyboard::KeyboardController),
) {
    let out = {
        let mut c = kb.borrow_mut();
        f(&mut c);
        c.take_output()
    };
    if let Some(out) = out {
        kb_flush(weak, out);
    }
}

/// 键盘输出回写: 刷新预编辑/候选, 并把提交文字和退格作为原生按键事件
/// 派发给当前聚焦的原生 TextInput. 输入框统一为 KitTextField, 由原生
/// 编辑器消费按键; 不再写 kb-commit-* 属性.
fn kb_flush(weak: &slint::Weak<MainWindow>, out: keyboard::EngineOutput) {
    let Some(ui) = weak.upgrade() else { return };
    let candidates: Vec<slint::SharedString> = out.candidates.iter().map(Into::into).collect();
    ui.set_kb_preedit(out.preedit.as_str().into());
    ui.set_kb_candidates(slint::ModelRc::new(slint::VecModel::from(candidates)));

    if out.delete_field {
        dispatch_key(&ui, Key::Backspace.into());
    }
    for commit in out.commits {
        if !commit.is_empty() {
            dispatch_key(&ui, commit.into());
        }
    }
}

/// 把一次文本/退格按键派发给窗口当前焦点. 与 Kit 的
/// `KitFieldService.edit-selection` 使用同一条原生编辑路径.
fn dispatch_key(ui: &MainWindow, text: slint::SharedString) {
    let window = ui.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// 临时冒烟入口: 开窗验证 slint 编译和显示, 不接 SIP (正式入口是 run).
///
/// returns: anyhow::Result<()>
///
/// # Examples
///
/// ```
///
/// ```
pub fn smoke() -> anyhow::Result<()> {
    let ui = MainWindow::new()?;
    slint_kit::install(&ui);
    let weak = ui.as_weak();
    ui.on_dial(move |number| {
        // 回调触发时窗口必然存活; 万一已销毁则忽略本次拨号
        if let Some(ui) = weak.upgrade() {
            ui.set_peer(number.as_str().into());
            ui.set_phase(app::Phase::Outgoing as i32);
        }
    });
    let weak = ui.as_weak();
    ui.on_dial_backspace(move || {
        // 冒烟入口没有 SIP 状态机, 只演示号码栏的退格.
        if let Some(ui) = weak.upgrade() {
            let mut number = ui.get_dial_number().to_string();
            if number.pop().is_some() {
                ui.set_dial_number(number.as_str().into());
            }
        }
    });
    ui.on_hangup(move || {});
    ui.on_accept_call(move || {});
    ui.on_reject_call(move || {});
    ui.run()?;
    Ok(())
}
