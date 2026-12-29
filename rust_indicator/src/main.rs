#![windows_subsystem = "windows"]

mod autostart;
mod caret_detector;
mod config;
mod dpi;
mod gui;
mod i18n;
mod idle_wake;
mod ime_comp;
mod ime_detector;
mod ime_switcher;
mod ipc;
mod logger;
mod overlay;
mod popup_visual;
mod tray;
mod updater;
mod win_ctx;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use log::debug;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, LoadIconW, HICON, IDI_APPLICATION,
};

use caret_detector::{CaretDetector, CaretPos, DetectionSource};
use config::SwitchMethod;
use idle_wake::{ActivityMonitor, WaitOutcome};
use ime_detector::{ImeDetector, LangCode};
use ime_switcher::AutoSwitcher;
use logger::log_slow_detail;
use overlay::{GdiplusGuard, IndicatorOverlay};
use tray::{TrayActions, TrayManager};
use win_ctx::{caps_lock_on, exe_dir, ForegroundSnapshot};

const RESTART_ARG: &str = "restart";
/// 静默判定阈值（毫秒）：无键鼠输入及窗口/焦点切换超过该时长后进入事件驱动真休眠
const IDLE_THRESHOLD_MS: u64 = 1500;

fn main() {
    // 0. 设置子进程入口：独占设置窗口互斥锁，避免双开设置窗
    // （不初始化 logger，避免与宿主进程竞争写入 latest.log）
    if std::env::args().any(|a| a == ipc::SETTINGS_ARG) {
        run_settings_process();
        return;
    }

    // 1. 先抢单实例锁，避免双开或重启瞬间的日志文件竞争
    let restarting = std::env::args().nth(1).is_some_and(|a| a == RESTART_ARG);
    let _instance_mutex = match acquire_single_instance_lock(restarting) {
        Some(h) => h,
        // 已有宿主常驻后台时，置位命名事件请宿主唤出设置窗口后退出：
        // 托盘图标被隐藏后用户仍能靠再次运行 exe 唤回界面；且宿主（可能提权）拉起的
        // 设置子进程继承其权限，IPC 不被 UIPI 降级。重启等待进程不得发信号，
        // 否则旧宿主未退出就被拉起设置窗，重启就断了。
        None => {
            if !restarting {
                ipc::signal_show_settings();
            }
            return;
        }
    };
    updater::cleanup_old_exe();

    // 2. 加载配置，再显式初始化日志、语言、GDI+ 全局守护与高 DPI 感知
    let cfg = config::get();
    logger::init(&cfg.log.level, &exe_dir());
    i18n::set_lang(&cfg.tray.language);
    let _gdiplus = GdiplusGuard::init();
    set_dpi_awareness();
    // 3. 启动活动监听器与检测线程：保留 Raw Input 左键松开安全闸门用于自动切换
    let monitor = Arc::new(ActivityMonitor::new());
    let auto_switch = Arc::new(AtomicBool::new(cfg.autoswitch.enable));
    let shared = Arc::new(SharedState {
        running: AtomicBool::new(true),
        auto_switch: auto_switch.clone(),
        foreground_elevated: AtomicBool::new(false),
    });

    let detector_thread = {
        let s = shared.clone();
        let m = monitor.clone();
        thread::spawn(move || run_detector_loop(s, m))
    };
    // 双击唤醒监听：再次运行 exe 时由本线程唤出/切换设置窗口
    let show_settings_thread = {
        let s = shared.clone();
        thread::spawn(move || ipc::watch_show_settings(&s.running))
    };

    // 4. 主线程：始终创建隐藏消息窗口承载跨进程 IPC，按配置动态增删托盘图标
    let (icon, custom_owned) = load_tray_icon();
    let auto_switch_ipc = auto_switch.clone();
    let tray_enable = Arc::new(AtomicBool::new(cfg.tray.enable));
    let tray_enable_ipc = tray_enable.clone();
    let actions = TrayActions {
        auto_switch,
        tray_enable,
        config_path: config::get_config_path(),
        restart_arg: RESTART_ARG,
        autostart_enabled: autostart::is_enabled,
        autostart_elevated: autostart::is_elevated,
        toggle_autostart: toggle_autostart_ui,
        open_settings: ipc::toggle_or_spawn_settings,
        on_ipc_command: Box::new(move |cmd| match cmd {
            ipc::IpcCommand::PreviewToml(toml) => match config::apply_preview_toml(&toml) {
                Some(commit) => {
                    sync_runtime_on_commit(
                        commit,
                        &auto_switch_ipc,
                        &tray_enable_ipc,
                    );
                    true
                }
                None => false,
            },
            ipc::IpcCommand::ReloadDisk => {
                let commit = config::reload_from_disk();
                sync_runtime_on_commit(commit, &auto_switch_ipc, &tray_enable_ipc);
                true
            }
            ipc::IpcCommand::RestartHost => false,
            // 与 RestartHost 一样由托盘 WM_COPYDATA 分支直接处理，不会落到此处
            ipc::IpcCommand::RestartHostElevated => false,
        }),
    };
    let mut tray = TrayManager::new(icon, actions);
    tray.run_message_loop();
    shared.running.store(false, Ordering::SeqCst);
    tray.destroy();
    if custom_owned {
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }

    // 5. 通知休眠中的工作线程醒来并等待完成 Overlay 与 CaretDetector(ImeCompClient) 析构后，再关闭 GDI+
    shared.running.store(false, Ordering::SeqCst);
    monitor.shutdown();
    let _ = detector_thread.join();
    let _ = show_settings_thread.join();
}

/// 以设置窗口身份运行：已有设置窗则置前它并退出，否则在当前进程拉起 GUI
/// （不初始化 logger，避免与宿主进程竞争写入 latest.log）
fn run_settings_process() {
    let Some(_settings_mutex) = ipc::acquire_settings_instance_lock() else {
        return;
    };
    gui::run_settings_window();
}

/// 抢占单实例命名互斥锁；已有实例在运行（含高权限实例拒访）时返回 `None`。
/// `restarting` 为真时是重启流程的新进程，会在旧宿主释放锁前最多等待 5 秒。
fn acquire_single_instance_lock(restarting: bool) -> Option<windows::Win32::Foundation::HANDLE> {
    let restart_deadline = Instant::now() + Duration::from_secs(5);
    unsafe {
        loop {
            let Ok(mutex) = CreateMutexW(None, false, ipc::HOST_INSTANCE_MUTEX) else {
                return None;
            };
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return Some(mutex);
            }
            let _ = CloseHandle(mutex);
            if !restarting || Instant::now() >= restart_deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 优先加载 exe 同目录 `icon.png`，找不到再回退内嵌资源图标或系统默认图标
fn load_tray_icon() -> (HICON, bool) {
    let external = exe_dir().join("icon.png");
    if let Some(h) = TrayManager::load_icon_from_file(&external) {
        return (h, true);
    }
    unsafe {
        let h_instance = GetModuleHandleW(None).unwrap_or_default();
        let icon = LoadIconW(h_instance, PCWSTR(1 as _))
            .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());
        (icon, false)
    }
}

/// 托盘切换开机自启并将底层错误映射为本地化文案
fn toggle_autostart_ui() -> Result<(), String> {
    autostart::toggle()
        .map(|_| ())
        .map_err(|err| i18n::autostart_error_message(&err))
}

/// 配置提交后联动刷新运行期日志级别、界面语言、托盘开关及自动切换开关
fn sync_runtime_on_commit(
    commit: config::ConfigCommit,
    auto_switch: &AtomicBool,
    tray_enable: &AtomicBool,
) {
    if !commit.changed {
        return;
    }
    logger::set_level(&commit.current.log.level);
    i18n::set_lang(&commit.current.tray.language);
    if commit.current.autoswitch.enable != commit.prev.autoswitch.enable {
        auto_switch.store(commit.current.autoswitch.enable, Ordering::SeqCst);
    }
    if commit.current.tray.enable != commit.prev.tray.enable {
        tray_enable.store(commit.current.tray.enable, Ordering::SeqCst);
    }
}

/// 线程间共享状态（主线程托盘 / 检测线程）
struct SharedState {
    running: AtomicBool,
    auto_switch: Arc<AtomicBool>,
    /// 前台是否为高权限/受保护窗口（UIPI 会拦截低权限全局钩子事件，此时暂停事件休眠保持活跃轮询）
    foreground_elevated: AtomicBool,
}

/// 线程内配置版本观察者：按 generation 变化拉取最新配置快照
struct ConfigWatcher {
    last_gen: u64,
    cfg: Arc<config::Config>,
}

impl ConfigWatcher {
    fn new() -> Self {
        Self {
            last_gen: config::generation(),
            cfg: config::get(),
        }
    }

    fn refresh(&mut self) -> bool {
        let cur_gen = config::generation();
        if cur_gen == self.last_gen {
            return false;
        }
        self.last_gen = cur_gen;
        self.cfg = config::get();
        true
    }
}

/// 检测线程状态容器：协调前台快照、语言探测、自动切换与文本 caret 悬浮窗
struct DetectorWorker {
    shared: Arc<SharedState>,
    monitor: Arc<ActivityMonitor>,
    watcher: ConfigWatcher,
    caret_detector: CaretDetector,
    caret_overlay: IndicatorOverlay,
    popup_overlay: IndicatorOverlay,
    popup_signature: Option<(isize, String)>,
    popup_deadline: Option<Instant>,
    popup_editable_focus: Option<isize>,
    ime_detector: ImeDetector,
    set_activity_generation: Option<u64>,
    ime_followup: Option<(Instant, isize, u32, u16, String, u64)>,
    switcher: AutoSwitcher,
    color: u32,
    current_lang: LangCode,
    fresh_caret_pos: Option<CaretPos>,
    fresh_caret_sampled: bool,
    caret_snapshot: Option<ForegroundSnapshot>,
    last_log: (DetectionSource, Option<(i32, i32)>, bool, LangCode, String),
}

impl DetectorWorker {
    fn new(shared: Arc<SharedState>, monitor: Arc<ActivityMonitor>) -> Self {
        let watcher = ConfigWatcher::new();
        let caret_overlay = IndicatorOverlay::new(
            "Caret",
            watcher.cfg.caret.size,
            watcher.cfg.caret.offset_x,
            watcher.cfg.caret.offset_y,
        );
        let popup_overlay = IndicatorOverlay::new(
            "TextPopup",
            1.0,
            watcher.cfg.text_popup.offset_x as f32,
            watcher.cfg.text_popup.offset_y as f32,
        );
        Self {
            shared,
            monitor,
            watcher,
            caret_detector: CaretDetector::new(exe_dir()),
            caret_overlay,
            popup_overlay,
            popup_signature: None,
            popup_deadline: None,
            popup_editable_focus: None,
            ime_detector: ImeDetector::new(),
            set_activity_generation: None,
            ime_followup: None,
            switcher: AutoSwitcher::new(),
            color: 0,
            current_lang: LangCode::EN,
            fresh_caret_pos: None,
            fresh_caret_sampled: false,
            caret_snapshot: None,
            last_log: (
                DetectionSource::None,
                None,
                false,
                LangCode::EN,
                String::new(),
            ),
        }
    }

    /// 检查配置版本号并在变更时热刷新 caret 悬浮窗样式
    fn sync_config(&mut self) {
        let old_repeat_on_focus = self.watcher.cfg.text_popup.repeat_on_focus;
        if !self.watcher.refresh() {
            return;
        }
        self.ime_detector.clear_set_readback();
        self.set_activity_generation = None;
        self.ime_followup = None;
        let cfg = &self.watcher.cfg;
        self.caret_overlay
            .update_style(cfg.caret.size, cfg.caret.offset_x, cfg.caret.offset_y);
        self.popup_overlay.update_style(
            1.0,
            cfg.text_popup.offset_x as f32,
            cfg.text_popup.offset_y as f32,
        );
        if !cfg.text_popup.enable {
            self.popup_signature = None;
            self.popup_deadline = None;
            self.popup_editable_focus = None;
            self.popup_overlay.set_visible(false);
        } else if !old_repeat_on_focus && cfg.text_popup.repeat_on_focus {
            // Enabling repeat mode treats the next detector tick as a fresh focus entry.
            self.popup_editable_focus = None;
            self.popup_signature = None;
            self.popup_deadline = None;
            self.popup_overlay.set_visible(false);
        } else if old_repeat_on_focus && !cfg.text_popup.repeat_on_focus {
            // Turning repeat mode off stops future re-entry reminders but leaves a current popup alone.
            self.popup_editable_focus = None;
        }
    }

    /// A 段（100ms）：更新语言状态、自动切换与 caret 悬浮窗显隐
    fn tick_state(&mut self) {
        let cfg = &self.watcher.cfg;
        let snap = ForegroundSnapshot::capture();
        let elevated = snap.as_ref().is_some_and(|s| s.elevated);
        let elevated_changed = self
            .shared
            .foreground_elevated
            .swap(elevated, Ordering::Relaxed)
            != elevated;
        if elevated_changed {
            if elevated {
                debug!("[idle] 前台为高权限窗口，暂停事件休眠");
            } else {
                debug!("[idle] 前台已切回普通窗口，恢复事件休眠");
            }
        }

        let due_followup = match self.ime_followup.take() {
            Some(pending) if Instant::now() >= pending.0 => Some(pending),
            Some(pending) => {
                self.ime_followup = Some(pending);
                None
            }
            None => None,
        };
        let mut running_followup = false;
        if let Some((_, fore, tid, langid, exe, generation)) = due_followup {
            let fresh = snap.as_ref();
            let identity_matches = fresh.is_some_and(|ctx| {
                ctx.fore.0 as isize == fore
                    && ctx.tid == tid
                    && ctx.langid == langid
                    && ctx.exe.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&exe))
            });
            let rule_current = generation == self.watcher.last_gen
                && config::generation() == generation
                && cfg.autoswitch.method == SwitchMethod::ImeMessage
                && self.shared.auto_switch.load(Ordering::SeqCst);
            if identity_matches && rule_current {
                let ctx = fresh.expect("identity_matches guarantees a snapshot");
                if ime_switcher::supports_chinese_layout(ctx.primary_lang) {
                    let matched = ctx.exe.as_deref().is_some_and(|name| cfg.autoswitch.allows(name));
                    let target = cfg.autoswitch.default_is_zh() ^ matched;
                    if self.switcher.begin_followup() {
                        running_followup = true;
                        debug!("[ime_switcher] 100ms 延迟第二次完整重解析：前台=0x{:x} tid={} LANGID=0x{:04x} 程序={}，重新解析规则并获取本次 IME HWND", ctx.fore.0 as usize, ctx.tid, ctx.langid, exe);
                        if ime_switcher::apply_followup_message(ctx, target, generation, &self.shared.auto_switch, &self.monitor) {
                            self.ime_detector.log_next_readback(target);
                            self.set_activity_generation = Some(self.monitor.activity_generation());
                            debug!("[ime_switcher] 延迟第二次完整重解析已送达，后续常规探测只读回读");
                        } else {
                            self.switcher.failed(ctx, self.monitor.activity_generation());
                            debug!("[ime_switcher] 延迟第二次完整重解析失败，pending 已消费；仅保留活动代数守卫的一次普通失败重试");
                        }
                    }
                } else {
                    debug!("[ime_switcher] 延迟第二次重解析跳过：当前不是中文布局");
                }
            } else {
                debug!("[ime_switcher] 延迟第二次重解析跳过：前台/tid/LANGID/程序、配置代数或自动切换状态已变化");
            }
        }
        let lang = self.ime_detector.detect(snap.as_ref());
        if let Some(mismatch) = self.ime_detector.take_set_readback_mismatch() {
            let set_generation = self.set_activity_generation.take();
            if mismatch {
                if let (Some(ctx), Some(set_generation)) = (snap.as_ref(), set_generation) {
                    if ime_switcher::retry_after_fresh_readback(
                        mismatch,
                        set_generation,
                        self.monitor.activity_generation(),
                    ) {
                        debug!("[ime_switcher] SET 后新鲜回读不符且无后续用户活动，安排有限重试");
                        self.switcher.failed(ctx, set_generation);
                    } else {
                        debug!("[ime_switcher] SET 后检测到新鲜回读不符，但后续用户活动已变化；尊重用户状态，不重试");
                    }
                }
            }
        } else if !self.ime_detector.is_pending_readback() {
            self.set_activity_generation = None;
        }
        self.current_lang = lang;
        let display_lang = if !self.ime_detector.is_known() {
            self.ime_detector.cached_lang().unwrap_or(lang)
        } else {
            lang
        };
        self.color = resolve_color(cfg, display_lang);
        let exe = snap.as_ref().and_then(|s| s.exe.as_deref()).unwrap_or("");
        let auto = self.shared.auto_switch.load(Ordering::SeqCst);
        let key_toggle: Option<fn()> = match cfg.autoswitch.method {
            SwitchMethod::ImeMessage => None,
            SwitchMethod::SimulateShift => Some(ime_switcher::simulate_shift),
            SwitchMethod::CtrlSpace => Some(ime_switcher::simulate_ctrl_space),
        };
        self.monitor.set_left_release_tracking(auto && key_toggle.is_some());

        // 确定性 IME 消息先于 UIA 下发；上方常规状态读取作为本轮 SET 前状态。
        let mut decided_before_probe = running_followup;
        let decision_generation = self.monitor.activity_generation();
        if cfg.autoswitch.method == SwitchMethod::ImeMessage && !running_followup && let Some((target, ctx)) = self.switcher.update(
            snap.as_ref(), auto,
            snap.as_ref().and_then(|s| s.exe.as_deref()).is_some_and(|e| cfg.autoswitch.allows(e)),
            cfg.autoswitch.default_is_zh(), autoswitch_signature(cfg), None,
            decision_generation,
        ) {
            decided_before_probe = true;
            if snapshot_current(Some(ctx)) && ime_switcher::supports_chinese_layout(ctx.primary_lang) {
                if ime_switcher::apply_ime_message(ctx, target, self.watcher.last_gen, &self.shared.auto_switch, &self.monitor, decision_generation) {
                    if self.switcher.followup_available() {
                        self.ime_followup = Some((Instant::now() + Duration::from_millis(100), ctx.fore.0 as isize, ctx.tid, ctx.langid, ctx.exe.clone().unwrap_or_default(), self.watcher.last_gen));
                        debug!("[ime_switcher] 初次 IME 消息成功，排定100ms后一次完整重解析");
                    }
                    self.ime_detector.log_next_readback(target);
                    self.set_activity_generation = Some(decision_generation);
                } else {
                    self.switcher.failed(ctx, decision_generation);
                }
            } else {
                self.switcher.failed(ctx, decision_generation);
            }
        }

        let mut profile_a = None;
        let probe = if cfg.caret.enable || cfg.text_popup.enable || auto {
            let (methods, ime_comp_allowed) = caret_probe_args(cfg, snap.as_ref());
            let profiling = logger::caret_profile_enabled();
            let started = Instant::now();
            let probe = self
                .caret_detector
                .probe(snap.as_ref(), methods, ime_comp_allowed);
            if profiling {
                profile_a = Some(started.elapsed().as_micros());
            }
            log_slow_detail(
                "A 段 probe",
                started,
                || format!("程序={exe} 来源={}", probe.source.as_str()),
            );
            Some(probe)
        } else {
            None
        };

        let snapshot_valid = snapshot_current(snap.as_ref());
        if let (Some(us), Some(p)) = (profile_a, probe.as_ref()) {
            logger::log_caret_profile("A", us, exe, p.source.as_str(), p.pos.is_some() && !p.held,
                if p.readonly_doc { "readonly" } else { "unknown" }, snapshot_valid);
        }
        if !snapshot_valid {
            debug!("[ime_switcher] 耗时探测后前台、焦点或布局变化，丢弃本拍");
            self.ime_detector = ImeDetector::new();
            self.monitor.set_left_release_tracking(false);
            self.fresh_caret_pos = None;
            self.fresh_caret_sampled = false;
            self.caret_snapshot = None;
            self.caret_overlay.set_visible(false);
            self.popup_overlay.set_visible(false);
            return;
        }

        self.fresh_caret_sampled = probe.is_some();
        let editable_pos = probe.as_ref().and_then(|p| p.editable_pos());
        let source = probe.as_ref().map_or(DetectionSource::None, |p| p.source);
        let readonly = probe.as_ref().is_some_and(|p| p.readonly_doc);
        let raw_xy = probe.as_ref().and_then(|p| p.pos).map(|p| (p.0, p.1));
        let log_key = (source, raw_xy, readonly, lang, exe.to_string());
        if log_key != self.last_log {
            self.last_log = log_key;
            debug!(
                "[caret] 程序={exe} 来源={source:?} 位置={raw_xy:?} 只读={readonly} 语言={} auto={auto}",
                lang.as_str(),
            );
        }

        let app_matches = snap
            .as_ref()
            .and_then(|s| s.exe.as_deref())
            .is_some_and(|e| cfg.autoswitch.allows(e));
        let post_decision_generation = self.monitor.activity_generation();
        let post_decision = if decided_before_probe {
            None
        } else {
            self.switcher.update(
                snap.as_ref(),
                auto,
                app_matches,
                cfg.autoswitch.default_is_zh(),
                autoswitch_signature(cfg),
                probe.as_ref().and_then(|p| p.editable_focus()),
                post_decision_generation,
            )
        };
        if let Some((target, ctx)) = post_decision {
            let still_current = snapshot_current(Some(ctx));
            if !still_current {
                debug!("[ime_switcher] 前台或焦点已变化，取消过期决策");
                self.switcher.failed(ctx, post_decision_generation);
            } else if !ime_switcher::supports_chinese_layout(ctx.primary_lang) {
                // 自动切换只处理中文布局下的中文/英文；英文布局保持英文，其他布局不改写。
            } else if let Some(toggle) = key_toggle {
                self.monitor.post_on_left_release(
                    ime_switcher::make_toggle_task(target, ctx, self.watcher.last_gen, self.shared.auto_switch.clone(), toggle),
                );
            } else {
                let current = self.ime_detector.is_fresh().then_some(lang);
                debug!("[ime_switcher] 前台=0x{:x} 焦点=0x{:x} 程序={:?} LANGID=0x{:04x} 本拍检测={current:?} 目标={}（后续常规探测为只读回读）", ctx.fore.0 as usize, ctx.focus_hwnd.0 as usize, ctx.exe, ctx.langid, if target { "zh" } else { "en" });
                if ime_switcher::apply_ime_message(ctx, target, self.watcher.last_gen, &self.shared.auto_switch, &self.monitor, post_decision_generation) {
                    self.ime_detector.log_next_readback(target);
                    self.set_activity_generation = Some(post_decision_generation);
                    if cfg.autoswitch.method == SwitchMethod::ImeMessage && !running_followup && self.switcher.followup_available() {
                        self.ime_followup = Some((Instant::now() + Duration::from_millis(100), ctx.fore.0 as isize, ctx.tid, ctx.langid, ctx.exe.clone().unwrap_or_default(), self.watcher.last_gen));
                        debug!("[ime_switcher] 初次 IME 消息成功，排定100ms后一次完整重解析");
                    }
                } else {
                    self.switcher.failed(ctx, post_decision_generation);
                }
            }
        }

        let should_caret = cfg.caret.enable && editable_pos.is_some() && self.color != 0;
        self.caret_overlay.set_visible(should_caret);
        self.fresh_caret_pos = if should_cache_caret_position(cfg.caret.enable, cfg.text_popup.enable) { editable_pos } else { None };
        let caps = caps_lock_on();
        self.caret_snapshot = snap;
        if !popup_state_known(self.ime_detector.is_known(), self.ime_detector.is_pending_readback(), caps) {
            self.popup_overlay.set_visible(false);
            return;
        }

        // Keep the window focus for the existing popup signature; separately track editable focus
        // so repeat mode can detect entering an edit control even when the window HWND is unchanged.
        let popup_focus = if cfg.text_popup.enable {
            probe.as_ref().and_then(|p| p.focus_hwnd)
        } else {
            None
        };
        let popup_editable_focus = if cfg.text_popup.enable {
            probe.as_ref().and_then(|p| p.editable_focus())
        } else {
            None
        };
        if cfg.text_popup.repeat_on_focus {
            let editable_focus_id = popup_editable_focus.map(|focus| focus.0 as isize);
            let entered_focus = popup_focus_entered(self.popup_editable_focus, editable_focus_id);
            self.popup_editable_focus = editable_focus_id;
            if entered_focus && let Some(edit_focus) = popup_editable_focus {
                let focus = popup_focus.unwrap_or(edit_focus);
                let label = popup_label(self.current_lang, caps);
                self.popup_signature = Some((focus.0 as isize, label.to_string()));
                self.popup_deadline = Some(Instant::now() + Duration::from_millis(cfg.text_popup.duration_ms));
            }
        } else {
            self.popup_editable_focus = None;
        }
        if let Some(focus) = popup_focus {
            let signature = (focus.0 as isize, popup_label(self.current_lang, caps).to_string());
            if self.popup_signature.as_ref().is_some_and(|(hwnd, _)| *hwnd != signature.0) {
                self.popup_overlay.set_visible(false);
                self.popup_deadline = None;
                self.popup_signature = None;
            }
            if let Some((x, y, h)) = editable_pos {
                if popup_signature_changed(self.popup_signature.as_ref(), signature.0, &signature.1) {
                    self.popup_signature = Some(signature.clone());
                    self.popup_deadline = Some(Instant::now() + Duration::from_millis(cfg.text_popup.duration_ms));
                }
                if self.popup_deadline.is_some_and(|deadline| Instant::now() < deadline) {
                    self.popup_overlay.update_text(&signature.1, x, y, h, self.color, cfg.text_popup.font_size, cfg.text_popup.padding_x, cfg.text_popup.padding_y, cfg.text_popup.opacity_percent);
                    self.popup_overlay.set_visible(true);
                } else {
                    self.popup_overlay.set_visible(false);
                }
            } else {
                self.popup_overlay.set_visible(false);
            }
        } else {
            self.popup_signature = None;
            self.popup_deadline = None;
            self.popup_overlay.set_visible(false);
        }

    }

    /// B 段（50ms）：复用 A 段同拍结果或按需补探光标位置，驱动悬浮窗渲染与消息排空
    fn tick_caret(&mut self) {
        let popup_active = self.popup_signature.is_some() && self.popup_deadline.is_some_and(|d| Instant::now() < d);
        if self.caret_overlay.is_visible() || popup_active {
            let snap = ForegroundSnapshot::capture();
            let valid = snapshots_match(self.caret_snapshot.as_ref(), snap.as_ref());
            let sampled_by_a = std::mem::replace(&mut self.fresh_caret_sampled, false);
            let mut profile_b = None;
            let pos = if valid && sampled_by_a {
                self.fresh_caret_pos.take()
            } else if valid {
                let (methods, ime_comp_allowed) = caret_probe_args(&self.watcher.cfg, snap.as_ref());
                let profiling = logger::caret_profile_enabled();
                let started = Instant::now();
                let pos = self.caret_detector.detect_pos(snap.as_ref(), methods, ime_comp_allowed);
                if profiling {
                    profile_b = Some(started.elapsed().as_micros());
                }
                let exe = snap.as_ref().and_then(|s| s.exe.as_deref()).unwrap_or("");
                log_slow_detail("B 段 detect_pos", started, || format!("程序={exe} 命中={}", pos.is_some()));
                pos
            } else {
                None
            };
            let snapshot_valid = valid && snapshot_current(self.caret_snapshot.as_ref());
            if let Some(us) = profile_b {
                let exe = snap.as_ref().and_then(|s| s.exe.as_deref()).unwrap_or("");
                logger::log_caret_profile("B", us, exe, "unknown", pos.is_some(), "unknown", snapshot_valid);
            }
            let pos = if snapshot_valid {
                pos
            } else {
                debug!("[caret] B 段上下文变化，丢弃位置和旧显示");
                self.fresh_caret_pos = None;
                self.caret_snapshot = None;
                self.caret_overlay.set_visible(false);
                self.popup_overlay.set_visible(false);
                None
            };
            if let Some((x, y, h)) = pos {
                if self.caret_overlay.is_visible() { self.caret_overlay.update(x, y, self.color, h); }
                if let Some((_, label)) = self.popup_signature.as_ref()
                    && (self.ime_detector.is_known() || (label == "A" && caps_lock_on()))
                    && self.popup_deadline.is_some_and(|d| Instant::now() < d)
                {
                    self.popup_overlay.update_text(label, x, y, h, self.color, self.watcher.cfg.text_popup.font_size, self.watcher.cfg.text_popup.padding_x, self.watcher.cfg.text_popup.padding_y, self.watcher.cfg.text_popup.opacity_percent);
                    self.popup_overlay.set_visible(true);
                }
            } else if self.popup_signature.is_some() {
                // A short position miss hides the popup but keeps the same-input signature.
                self.popup_overlay.set_visible(false);
            }
        }
        if self.popup_deadline.is_some_and(|d| Instant::now() >= d) {
            self.popup_deadline = None;
            self.popup_overlay.set_visible(false);
        }
        self.caret_overlay.pump_messages();
        self.popup_overlay.pump_messages();
    }
}

fn snapshots_match(expected: Option<&ForegroundSnapshot>, current: Option<&ForegroundSnapshot>) -> bool {
    match (expected, current) {
        (Some(old), Some(now)) => old.fore == now.fore && old.focus_hwnd == now.focus_hwnd && old.gui_info_ok == now.gui_info_ok && old.raw_focus_hwnd == now.raw_focus_hwnd && old.caret_hwnd == now.caret_hwnd && old.active_hwnd == now.active_hwnd && old.ime_focus_hwnd == now.ime_focus_hwnd && old.langid == now.langid && old.tid == now.tid,
        _ => false,
    }
}

fn snapshot_current(expected: Option<&ForegroundSnapshot>) -> bool {
    snapshots_match(expected, ForegroundSnapshot::capture().as_ref())
}

fn should_cache_caret_position(caret_enabled: bool, popup_enabled: bool) -> bool {
    caret_enabled || popup_enabled
}

fn popup_state_known(language_known: bool, pending_readback: bool, caps: bool) -> bool {
    caps || (language_known && !pending_readback)
}

fn popup_label(lang: LangCode, caps_lock: bool) -> &'static str {
    if caps_lock {
        "A"
    } else {
        match lang.as_str() {
            "zh" => "中",
            "ja" => "日",
            "ko" => "한",
            _ => "英",
        }
    }
}

/// 仅跟踪自动切换规则本身，避免保存无关设置时覆盖用户手动状态。
fn autoswitch_signature(cfg: &config::Config) -> u64 {
    let mut hasher = DefaultHasher::new();
    cfg.autoswitch.enable.hash(&mut hasher);
    cfg.autoswitch.default_state.hash(&mut hasher);
    cfg.autoswitch.method.as_str().hash(&mut hasher);
    cfg.autoswitch.match_list.hash(&mut hasher);
    hasher.finish()
}

/// 从当前前台快照解析光标探测管线与 `ime_comp` 准入标志。
fn caret_probe_args<'a>(
    cfg: &'a config::Config,
    snap: Option<&ForegroundSnapshot>,
) -> (&'a [DetectionSource], bool) {
    const DEFAULT: [DetectionSource; 5] = [
        DetectionSource::GuiInfo,
        DetectionSource::MsaaCaret,
        DetectionSource::UiaSelection,
        DetectionSource::ImeComp,
        DetectionSource::UiaEmptyEdit,
    ];
    const ALMA_FAST: [DetectionSource; 5] = [
        DetectionSource::GuiInfo,
        DetectionSource::MsaaCaret,
        DetectionSource::ImeComp,
        DetectionSource::UiaSelection,
        DetectionSource::UiaEmptyEdit,
    ];
    const CHROME_FAST: [DetectionSource; 2] = [
        DetectionSource::GuiInfo,
        DetectionSource::MsaaCaret,
    ];

    let exe = snap.and_then(|s| s.exe.as_deref()).unwrap_or("");
    let allowed = cfg.ime_comp.allows(exe);
    let explicit_alma_rule = cfg.caret_methods.keys().any(|key| key.eq_ignore_ascii_case("alma.exe"));
    let default = cfg.caret_methods.get("default").map(Vec::as_slice).unwrap_or(&[]);
    let has_exe_override = cfg.caret_methods.keys().any(|key| key.eq_ignore_ascii_case(exe));
    let methods = if exe.eq_ignore_ascii_case("chrome.exe")
        && !has_exe_override
        && default == &DEFAULT[..]
    {
        &CHROME_FAST
    } else if exe.eq_ignore_ascii_case("alma.exe")
        && allowed
        && !explicit_alma_rule
        && default == &DEFAULT[..]
    {
        &ALMA_FAST
    } else {
        cfg.caret_methods_for(exe)
    };
    (methods, allowed)
}

fn run_detector_loop(shared: Arc<SharedState>, monitor: Arc<ActivityMonitor>) {
    let mut worker = DetectorWorker::new(shared.clone(), monitor.clone());
    let mut next_state = Instant::now();
    let mut next_caret = Instant::now();

    while shared.running.load(Ordering::SeqCst) {
        worker.sync_config();
        let state_interval = Duration::from_millis(worker.watcher.cfg.poll.state_interval_ms);
        let caret_track_interval =
            Duration::from_millis(worker.watcher.cfg.poll.caret_track_interval_ms);

        if !shared.foreground_elevated.load(Ordering::Relaxed)
            && monitor.is_idle(IDLE_THRESHOLD_MS)
        {
            let mut timeout = worker.caret_overlay.idle_wait_timeout_ms();
            for deadline in [worker.popup_deadline, worker.ime_followup.as_ref().map(|pending| pending.0)].into_iter().flatten() {
                let remaining = deadline.saturating_duration_since(Instant::now()).as_millis();
                timeout = timeout.min(u32::try_from(remaining).unwrap_or(u32::MAX).max(1));
            }
            match monitor.wait_detector(IDLE_THRESHOLD_MS, timeout) {
                WaitOutcome::Shutdown => break,
                WaitOutcome::Woken => {
                    let now = Instant::now();
                    next_state = now;
                    next_caret = now;
                }
                WaitOutcome::TimedOut => {
                    worker.caret_overlay.refresh_if_needed();
                    let now = Instant::now();
                    let popup_due = worker.popup_deadline.is_some_and(|deadline| now >= deadline);
                    let followup_due = worker.ime_followup.as_ref().is_some_and(|pending| now >= pending.0);
                    if popup_due {
                        worker.popup_deadline = None;
                        worker.popup_overlay.set_visible(false);
                    }
                    worker.popup_overlay.pump_messages();
                    if popup_due || followup_due {
                        worker.tick_state();
                        next_state = Instant::now() + state_interval;
                    }
                    continue;
                }
            }
        }

        let mut now = Instant::now();
        if now >= next_state {
            worker.tick_state();
            now = Instant::now();
            if worker.ime_followup.as_ref().is_some_and(|pending| now >= pending.0) {
                next_state = now;
            } else {
                next_state += state_interval;
                if next_state <= now {
                    next_state = now + state_interval;
                }
            }
        }
        if now >= next_caret {
            worker.tick_caret();
            now = Instant::now();
            next_caret += caret_track_interval;
            if next_caret <= now {
                next_caret = now + caret_track_interval;
            }
        }
        let next_wake = next_state.min(next_caret);
        if next_wake > now {
            thread::sleep(next_wake - now);
        }
    }
}

/// 解析最终显示颜色：大写锁定开启且 [colors] 配置了 `caps` 时高优覆盖，否则按语言查表（0 = 不显示）
fn resolve_color(cfg: &config::Config, lang: LangCode) -> u32 {
    caps_lock_on()
        .then(|| cfg.color_for_lang("caps"))
        .flatten()
        .or_else(|| cfg.color_for_lang(lang.as_str()))
        .unwrap_or(0)
}

/// Popup focus retriggers only when a real editable caret focus becomes active or changes.
fn popup_focus_entered(previous: Option<isize>, current: Option<isize>) -> bool {
    current.is_some() && current != previous
}

/// Popup signature intentionally excludes caret coordinates: caret movement repositions, not retriggers.
fn popup_signature_changed(
    current: Option<&(isize, String)>,
    focus_hwnd: isize,
    label: &str,
) -> bool {
    !current.is_some_and(|(current_hwnd, current_label)| {
        *current_hwnd == focus_hwnd && current_label == label
    })
}

/// 设置高 DPI 感知（Per-Monitor V2，Win10 1703+）
fn set_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(test)]
mod popup_signature_tests {
    use super::{popup_focus_entered, popup_signature_changed, popup_state_known, should_cache_caret_position, snapshots_match};
    use crate::win_ctx::ForegroundSnapshot;
    use windows::Win32::Foundation::HWND;

    fn snapshot() -> ForegroundSnapshot {
        ForegroundSnapshot {
            fore: HWND(1usize as *mut _), tid: 2, exe: None, elevated: false,
            focus_hwnd: HWND(3usize as *mut _), gui_info_ok: false, raw_focus_hwnd: HWND::default(), caret_hwnd: HWND::default(), active_hwnd: HWND::default(), ime_focus_hwnd: HWND(3usize as *mut _),
            langid: 4, primary_lang: 4,
        }
    }

    #[test]
    fn alma_fast_order_requires_allowlist_and_original_default() {
        let mut cfg = crate::config::Config::default();
        cfg.ime_comp.r#match.push("AlMa.ExE".into());
        let snap = |exe: &str| ForegroundSnapshot {
            exe: Some(exe.into()), ..snapshot()
        };
        let (methods, allowed) = super::caret_probe_args(&cfg, Some(&snap("ALMA.EXE")));
        assert!(allowed);
        assert_eq!(methods[2], crate::caret_detector::DetectionSource::ImeComp);
        assert_eq!(methods[3], crate::caret_detector::DetectionSource::UiaSelection);

        cfg.ime_comp.exclude.push("alma.exe".into());
        let (methods, allowed) = super::caret_probe_args(&cfg, Some(&snap("alma.exe")));
        assert!(!allowed);
        assert_eq!(methods[2], crate::caret_detector::DetectionSource::UiaSelection);
        let explicit = methods.to_vec();

        cfg.ime_comp.exclude.clear();
        cfg.caret_methods.insert("alma.exe".into(), explicit);
        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap("alma.exe")));
        assert_eq!(methods[2], crate::caret_detector::DetectionSource::UiaSelection);

        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap("other.exe")));
        assert_eq!(methods[2], crate::caret_detector::DetectionSource::UiaSelection);
    }

    #[test]
    fn alma_fast_order_preserves_custom_default_and_uia_fallback() {
        let mut cfg = crate::config::Config::default();
        cfg.ime_comp.r#match.push("alma.exe".into());
        cfg.caret_methods.insert("default".into(), vec![
            crate::caret_detector::DetectionSource::GuiInfo,
            crate::caret_detector::DetectionSource::MsaaCaret,
            crate::caret_detector::DetectionSource::UiaSelection,
            crate::caret_detector::DetectionSource::UiaEmptyEdit,
        ]);
        let snap = ForegroundSnapshot { exe: Some("alma.exe".into()), ..snapshot() };
        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap));
        assert_eq!(methods[2], crate::caret_detector::DetectionSource::UiaSelection);
        assert_eq!(methods[3], crate::caret_detector::DetectionSource::UiaEmptyEdit);
    }

    #[test]
    fn position_requires_same_foreground_focus_layout_and_thread() {
        let old = snapshot();
        let mut now = old.clone();
        assert!(snapshots_match(Some(&old), Some(&now)));
        now.fore = HWND(5usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.focus_hwnd = HWND(6usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.caret_hwnd = HWND(7usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.gui_info_ok = true;
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.raw_focus_hwnd = HWND(8usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.active_hwnd = HWND(9usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.ime_focus_hwnd = HWND(8usize as *mut _);
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.langid += 1;
        assert!(!snapshots_match(Some(&old), Some(&now)));
        now = old.clone(); now.tid += 1;
        assert!(!snapshots_match(Some(&old), Some(&now)));
        assert!(!snapshots_match(Some(&old), None));
    }

    #[test]
    fn caret_position_is_cached_when_either_overlay_is_enabled() {
        assert!(should_cache_caret_position(false, true));
        assert!(should_cache_caret_position(true, false));
        assert!(!should_cache_caret_position(false, false));
    }

    #[test]
    fn caps_popup_is_independent_and_pending_hides_language() {
        assert!(popup_state_known(false, true, true));
        assert!(!popup_state_known(false, true, false));
        assert!(!popup_state_known(true, true, false));
        assert!(popup_state_known(true, false, false));
        assert!(popup_state_known(false, false, true));
    }

    #[test]
    fn repeat_mode_requires_a_new_editable_focus_entry() {
        assert!(popup_focus_entered(None, Some(100)));
        assert!(!popup_focus_entered(Some(100), None));
        assert!(!popup_focus_entered(Some(100), Some(100)));
        assert!(popup_focus_entered(Some(100), Some(101)));
    }

    #[test]
    fn popup_retriggers_only_for_focus_or_status_change() {
        let current = (100isize, "中".to_string());
        assert!(!popup_signature_changed(Some(&current), 100, "中"));
        assert!(popup_signature_changed(Some(&current), 100, "英"));
        assert!(popup_signature_changed(Some(&current), 101, "中"));
        assert!(popup_signature_changed(None, 100, "中"));
    }
}
