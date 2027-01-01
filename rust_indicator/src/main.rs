#![windows_subsystem = "windows"]

mod async_caret;
mod autostart;
mod caret_detector;
mod config;
mod diagnostics;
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
use windows::Win32::Foundation::{CloseHandle, GetLastError, HWND, ERROR_ALREADY_EXISTS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, LoadIconW, HICON, IDI_APPLICATION,
};

use async_caret::{AsyncCaret, Request, ResultItem, SnapshotKey};
use caret_detector::{CaretPos, DetectionSource};
use config::SwitchMethod;
use idle_wake::{ActivityMonitor, WaitOutcome};
use ime_detector::{ImeDetector, LangCode, RawImeObservation};
use ime_switcher::{AutoSwitcher, SwitchOutcome};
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
struct PendingNovaRequest {
    target: bool,
    snapshot: ForegroundSnapshot,
    config_generation: u64,
    focus_generation: u64,
    activity_generation: u64,
    keyboard_layout: usize,
    /// Best-effort cue to avoid overriding a visible manual mode change; never treated as Nova truth.
    raw_before: Option<RawImeObservation>,
    due: Instant,
}

struct DetectorWorker {
    shared: Arc<SharedState>,
    monitor: Arc<ActivityMonitor>,
    watcher: ConfigWatcher,
    caret_detector: AsyncCaret,
    caret_result: Option<ResultItem>,
    caret_request_id: u64,
    caret_applied_id: u64,
    caret_last_request: Option<Instant>,
    caret_profile_visible_id: u64,
    caret_overlay: IndicatorOverlay,
    popup_overlay: IndicatorOverlay,
    diagnostics_overlay: diagnostics::DiagnosticOverlay,
    ime_detail: String,
    ime_state_unconfirmed: bool,
    popup_signature: Option<(isize, String)>,
    popup_deadline: Option<Instant>,
    popup_editable_focus: Option<isize>,
    popup_foreground: isize,
    ime_detector: ImeDetector,
    switcher: AutoSwitcher,
    color: u32,
    current_lang: LangCode,
    fresh_caret_pos: Option<CaretPos>,
    caret_focus_generation: u64,
    pending_nova: Option<PendingNovaRequest>,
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
        let caret_detector = AsyncCaret::new(exe_dir(), monitor.focus_generation_shared());
        Self {
            shared,
            monitor,
            watcher,
            caret_detector,
            caret_result: None,
            caret_request_id: 0,
            caret_applied_id: 0,
            caret_last_request: None,
            caret_profile_visible_id: 0,
            caret_overlay,
            popup_overlay,
            diagnostics_overlay: diagnostics::DiagnosticOverlay::new(),
            ime_detail: String::new(),
            ime_state_unconfirmed: true,
            popup_signature: None,
            popup_deadline: None,
            popup_editable_focus: None,
            popup_foreground: 0,
            ime_detector: ImeDetector::new(),
            switcher: AutoSwitcher::new(),
            color: 0,
            current_lang: LangCode::EN,
            fresh_caret_pos: None,
            caret_focus_generation: 0,
            pending_nova: None,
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
        let focus_generation = self.monitor.focus_generation();
        let snap = ForegroundSnapshot::capture();
        let foreground_id = snap.as_ref().map_or(0, |ctx| ctx.fore.0 as isize);
        let foreground_changed = foreground_id != self.popup_foreground;
        if foreground_changed {
            self.popup_foreground = foreground_id;
            if !cfg.text_popup.repeat_on_focus {
                self.popup_signature = None;
                self.popup_deadline = None;
                self.popup_overlay.set_visible(false);
            }
        }
        if focus_generation != self.caret_focus_generation {
            self.fresh_caret_pos = None;
            self.caret_result = None;
            if cfg.text_popup.repeat_on_focus || foreground_changed {
                self.popup_signature = None;
                self.popup_deadline = None;
                self.popup_editable_focus = None;
                self.popup_overlay.set_visible(false);
            }
            self.caret_overlay.set_visible(false);
        }
        let decision_generation = self.monitor.activity_generation();
        let auto = self.shared.auto_switch.load(Ordering::SeqCst);
        let lang = self.ime_detector.detect(snap.as_ref());
        if self.ime_state_unconfirmed && self.ime_detector.is_fresh() {
            self.ime_state_unconfirmed = false;
        }
        let raw = self.ime_detector.raw_observation();
        let mut due_nova_outcome = None;
        let pending_nova_processed = self.pending_nova.is_some();
        if let Some(mut pending) = self.pending_nova.take() {
            let context_valid = cfg.autoswitch.method == SwitchMethod::ImeMessage && auto
                && pending.config_generation == self.watcher.last_gen
                && ime_switcher::current_keyboard_layout(pending.snapshot.tid) == pending.keyboard_layout
                && snap.as_ref().is_some_and(|current| ime_switcher::same_foreground_context(&pending.snapshot, current));
            if !context_valid {
                debug!("[ime_switcher] Nova initial request cancelled outcome=CancelledBeforeSend sender_called=false reason=context-changed");
            } else if pending.focus_generation != focus_generation {
                // A child focus event means Nova is still switching its active session; restart the settle window.
                pending.focus_generation = focus_generation;
                pending.activity_generation = decision_generation;
                pending.raw_before = raw;
                pending.due = Instant::now() + Duration::from_millis(80);
                debug!("[ime_switcher] same-window focus changed; Nova settle window restarted delay_ms=80");
                self.pending_nova = Some(pending);
            } else {
                let input_activity_changed = pending.activity_generation != decision_generation;
                let manual_change_observed = pending_manual_change_observed(pending.raw_before, raw, input_activity_changed);
                if manual_change_observed {
                    let ime_window_changed = wm_ime_window_changed(pending.raw_before, raw);
                    let mode_changed = wm_mode_changed(pending.raw_before, raw);
                    let reason = if ime_window_changed { "ime-window-changed-after-stable-focus" }
                        else if mode_changed { "manual-wm-mode-change-after-stable-focus" }
                        else { "activity-without-fresh-wm-readback" };
                    debug!("[ime_switcher] Nova initial request cancelled outcome=CancelledBeforeSend sender_called=false reason={reason}");
                } else if Instant::now() >= pending.due {
                    due_nova_outcome = Some(ime_switcher::apply_ime_message(&pending.snapshot, pending.target,
                        pending.config_generation, &self.shared.auto_switch, pending.keyboard_layout));
                } else {
                    self.pending_nova = Some(pending);
                }
            }
        }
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

        // A fresh WM sample may drive the best-effort label, but diagnostics still mark it as a mirror.
        let diagnostic_key = snap.as_ref().map(|ctx| {
            SnapshotKey::new(ctx, focus_generation, self.watcher.last_gen)
        });
        let diagnostic_caret = self.caret_result.as_ref().and_then(|result| {
            let key = diagnostic_key.as_ref()?;
            result.valid(key, Instant::now(), Duration::from_millis(500))
                .then(|| result.probe.editable_pos())
                .flatten()
        });
        let diagnostic = snap.as_ref()
            .filter(|ctx| snapshot_current(Some(ctx)))
            .filter(|_| focus_generation == self.monitor.focus_generation())
            .filter(|_| self.watcher.last_gen == config::generation())
            .map(|ctx| diagnostics::DiagnosticSnapshot {
                foreground: ctx.fore,
                focus: Some(ctx.focus_hwnd),
                ime_hwnd: raw.map(|sample| sample.ime_hwnd).unwrap_or_default(),
                open: raw.and_then(|sample| sample.open),
                conversion: raw.and_then(|sample| sample.conv),
                caret: diagnostic_caret,
                detail: (!self.ime_detail.is_empty()).then_some(self.ime_detail.as_str()),
            });
        self.diagnostics_overlay.update(diagnostic.as_ref());
        self.current_lang = lang;
        let caps = caps_lock_on();
        let display_lang = if !self.ime_detector.is_known() {
            self.ime_detector.cached_lang().unwrap_or(lang)
        } else {
            lang
        };
        self.color = if self.ime_state_unconfirmed && !caps {
            0xFF808080
        } else {
            resolve_color(cfg, display_lang)
        };
        if let Some(outcome) = due_nova_outcome {
            self.ime_state_unconfirmed = true;
            self.color = if caps { resolve_color(cfg, display_lang) } else { 0xFF808080 };
            self.ime_detail = format!("Nova结果未确认/仅WM mirror：{}；Nova ascii_mode 无外部权威回读", switch_outcome_detail(outcome));
            debug!("[ime_switcher] Nova initial request completed outcome={outcome:?}; no retry/fallback");
        }
        let exe = snap.as_ref().and_then(|s| s.exe.as_deref()).unwrap_or("");
        let key_toggle: Option<fn()> = match cfg.autoswitch.method {
            SwitchMethod::ImeMessage => None,
            SwitchMethod::SimulateShift => Some(ime_switcher::simulate_shift),
            SwitchMethod::CtrlSpace => Some(ime_switcher::simulate_ctrl_space),
        };
        self.monitor.set_left_release_tracking(auto && key_toggle.is_some());

        let mut decided_before_probe = pending_nova_processed;
        if cfg.autoswitch.method == SwitchMethod::ImeMessage {
            if let Some((target, ctx)) = self.switcher.update(
                snap.as_ref(), auto,
                snap.as_ref().and_then(|s| s.exe.as_deref()).is_some_and(|e| cfg.autoswitch.allows(e)),
                cfg.autoswitch.default_is_zh(), autoswitch_signature(cfg), focus_generation, None,
                decision_generation,
            ) {
                decided_before_probe = true;
                if let Some(ctx) = snap.as_ref().filter(|ctx| snapshots_match(Some(ctx), snap.as_ref())) {
                    self.pending_nova = Some(PendingNovaRequest { target, snapshot: ctx.clone(),
                        config_generation: self.watcher.last_gen,
                        focus_generation,
                        activity_generation: decision_generation,
                        keyboard_layout: ime_switcher::current_keyboard_layout(ctx.tid),
                        raw_before: raw,
                        due: Instant::now() + Duration::from_millis(80) });
                    self.ime_state_unconfirmed = true;
                    self.color = if caps { resolve_color(cfg, display_lang) } else { 0xFF808080 };
                    self.ime_detail = "Nova命令等待焦点稳定；ascii_mode 无外部权威回读".into();
                    debug!("[ime_switcher] Nova initial request scheduled delay_ms=80 target={}", if target { "zh" } else { "en" });
                } else {
                    self.switcher.failed(ctx, decision_generation);
                }
            }
        }

        let key = snap.as_ref().map(|s| SnapshotKey::new(s, focus_generation, self.watcher.last_gen));
        if let Some(result) = self.caret_detector.poll() {
            if result.request.id > self.caret_applied_id
                && self.caret_result.as_ref().is_none_or(|current| result.request.id > current.request.id)
            {
                self.caret_result = Some(result);
            }
        }
        let snapshot_valid = snapshot_current(snap.as_ref())
            && focus_generation == self.monitor.focus_generation()
            && self.watcher.last_gen == config::generation();
        let now = Instant::now();
        if (cfg.caret.enable || cfg.text_popup.enable || auto) && snapshot_valid
            && self.caret_last_request.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(50))
        {
            if let Some(key) = key.clone() {
                let (methods, ime_comp_allowed) = caret_probe_args(cfg, snap.as_ref());
                let request_id = self.caret_request_id.wrapping_add(1);
                if self.caret_detector.submit(Request { key, id: request_id, requested: now,
                    methods: methods.to_vec(), ime_comp_allowed }) {
                    self.caret_request_id = request_id;
                    self.caret_last_request = Some(now);
                }
            }
        }
        let probe = self.caret_result.as_ref().filter(|result| {
            snapshot_valid && key.as_ref().is_some_and(|key| result.valid(key, now, Duration::from_millis(500)))
        }).map(|result| result.probe);
        if probe.is_none() {
            self.caret_result = None;
            self.caret_overlay.set_visible(false);
            self.popup_overlay.set_visible(false);
        }
        if !snapshot_valid {
            debug!("[ime_switcher] 耗时探测后前台、焦点或布局变化，丢弃本拍");
            self.ime_detector = ImeDetector::new();
            self.monitor.set_left_release_tracking(false);
            self.fresh_caret_pos = None;
            self.caret_overlay.set_visible(false);
            self.popup_overlay.set_visible(false);
            self.diagnostics_overlay.pump_messages();
            return;
        }

        let editable_pos = probe.as_ref().and_then(|p| {
            if p.held && focus_generation != self.caret_focus_generation {
                None
            } else {
                p.editable_pos()
            }
        });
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
                focus_generation,
                probe.as_ref().and_then(|p| p.editable_focus()).map(|h| HWND(h as *mut _)),
                post_decision_generation,
            )
        };
        if let Some((target, ctx)) = post_decision {
            let still_current = ForegroundSnapshot::capture().as_ref()
                .is_some_and(|current| ime_switcher::same_foreground_context(ctx, current));
            if !still_current {
                debug!("[ime_switcher] 前台或焦点已变化，取消过期决策");
                self.switcher.failed(ctx, post_decision_generation);
            } else if let Some(toggle) = key_toggle {
                self.monitor.post_on_left_release(
                    ime_switcher::make_toggle_task(target, ctx, self.watcher.last_gen, self.shared.auto_switch.clone(), toggle),
                );
            } else {
                self.pending_nova = Some(PendingNovaRequest { target, snapshot: ctx.clone(),
                    config_generation: self.watcher.last_gen,
                    focus_generation,
                    activity_generation: post_decision_generation,
                    keyboard_layout: ime_switcher::current_keyboard_layout(ctx.tid),
                    raw_before: raw,
                    due: Instant::now() + Duration::from_millis(80) });
                self.ime_state_unconfirmed = true;
                self.color = if caps { resolve_color(cfg, display_lang) } else { 0xFF808080 };
                self.ime_detail = "Nova命令等待焦点稳定；ascii_mode 无外部权威回读".into();
                debug!("[ime_switcher] Nova initial request scheduled delay_ms=80 target={}", if target { "zh" } else { "en" });
            }
        }

        if !snapshot_current(snap.as_ref()) || focus_generation != self.monitor.focus_generation()
            || self.watcher.last_gen != config::generation()
            || self.caret_result.as_ref().is_some_and(|r| Instant::now().duration_since(r.request.requested) > Duration::from_millis(500))
        {
            self.caret_result = None;
            self.caret_overlay.set_visible(false);
            self.popup_overlay.set_visible(false);
            self.diagnostics_overlay.pump_messages();
            return;
        }
        if let Some(result) = self.caret_result.as_ref() {
            self.caret_applied_id = self.caret_applied_id.max(result.request.id);
        }
        let should_caret = cfg.caret.enable && editable_pos.is_some() && self.color != 0;
        if should_caret {
            if let Some((x, y, h)) = editable_pos { self.caret_overlay.update(x, y, self.color, h); }
        }
        self.caret_overlay.set_visible(should_caret);
        self.fresh_caret_pos = if should_cache_caret_position(cfg.caret.enable, cfg.text_popup.enable) { editable_pos } else { None };
        self.caret_focus_generation = focus_generation;
        if !popup_state_known(self.ime_detector.is_known() && !self.ime_state_unconfirmed, self.ime_detector.is_pending_readback(), caps, editable_pos.is_some()) {
            self.popup_overlay.set_visible(false);
            self.diagnostics_overlay.pump_messages();
            return;
        }

        // Keep the window focus for the existing popup signature; separately track editable focus
        // so repeat mode can detect entering an edit control even when the window HWND is unchanged.
        let popup_focus = if cfg.text_popup.enable {
            let editable = probe.as_ref().and_then(|p| p.editable_focus()).map(|h| HWND(h as *mut _));
            let foreground = snap.as_ref().map_or(0, |ctx| ctx.fore.0 as isize);
            let editable_id = editable.map_or(foreground, |hwnd| hwnd.0 as isize);
            Some(HWND(popup_visual::popup_window_key(foreground, editable_id, cfg.text_popup.repeat_on_focus) as *mut _))
        } else {
            None
        };
        let popup_editable_focus = if cfg.text_popup.enable {
            probe.as_ref().and_then(|p| p.editable_focus()).map(|h| HWND(h as *mut _))
        } else {
            None
        };
        if cfg.text_popup.repeat_on_focus {
            let editable_focus_id = popup_editable_focus.map(|focus| focus.0 as isize);
            let entered_focus = popup_focus_entered(self.popup_editable_focus, editable_focus_id);
            self.popup_editable_focus = editable_focus_id;
            if entered_focus && let Some(edit_focus) = popup_editable_focus {
                let focus = popup_focus.unwrap_or(edit_focus);
                let label = popup_label(self.current_lang, caps, self.ime_state_unconfirmed);
                self.popup_signature = Some((focus.0 as isize, label.to_string()));
                self.popup_deadline = Some(Instant::now() + Duration::from_millis(cfg.text_popup.duration_ms));
            }
        } else {
            self.popup_editable_focus = None;
        }
        if let Some(focus) = popup_focus {
            let signature = (focus.0 as isize, popup_label(self.current_lang, caps, self.ime_state_unconfirmed).to_string());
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
                    self.popup_overlay.update_text(&signature.1, x, y, h, if self.ime_state_unconfirmed && !caps { 0xFF808080 } else { self.color }, cfg.text_popup.font_size, cfg.text_popup.padding_x, cfg.text_popup.padding_y, cfg.text_popup.opacity_percent);
                    self.popup_overlay.set_visible(true);
                    if logger::caret_profile_enabled() {
                        if let Some(result) = self.caret_result.as_ref() {
                            if result.request.id != self.caret_profile_visible_id {
                                self.caret_profile_visible_id = result.request.id;
                                debug!("[caret-profile] id={} request→ready={}us request→popup-visible={}us source={}",
                                    result.request.id,
                                    result.completed.duration_since(result.request.requested).as_micros(),
                                    Instant::now().duration_since(result.request.requested).as_micros(),
                                    result.probe.source.as_str());
                            }
                        }
                    }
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
        self.diagnostics_overlay.pump_messages();
    }

    /// B 段（50ms）：消费后台结果，并在任何焦点或配置变化时清除旧画面。
    fn tick_caret(&mut self) {
        let current = ForegroundSnapshot::capture();
        let valid = self.caret_result.as_ref().is_some_and(|result| {
            current.as_ref().is_some_and(|snap| {
                let key = SnapshotKey::new(snap, self.monitor.focus_generation(), config::generation());
                result.valid(&key, Instant::now(), Duration::from_millis(500))
                    && snapshot_current(Some(snap))
                    && key.focus_generation == self.monitor.focus_generation()
                    && key.config_generation == config::generation()
            })
        });
        if !valid {
            self.caret_result = None;
            self.fresh_caret_pos = None;
            self.caret_overlay.set_visible(false);
            self.popup_overlay.set_visible(false);
        } else if let Some((x, y, h)) = self.fresh_caret_pos {
            if self.caret_overlay.is_visible() { self.caret_overlay.update(x, y, self.color, h); }
        }
        if self.popup_deadline.is_some_and(|d| Instant::now() >= d) {
            self.popup_deadline = None;
            self.popup_overlay.set_visible(false);
        }
        self.caret_overlay.pump_messages();
        self.popup_overlay.pump_messages();
        self.diagnostics_overlay.pump_messages();
    }
}

fn snapshots_match(expected: Option<&ForegroundSnapshot>, current: Option<&ForegroundSnapshot>) -> bool {
    match (expected, current) {
        (Some(old), Some(now)) => old.fore == now.fore && old.focus_hwnd == now.focus_hwnd
            && old.gui_info_ok == now.gui_info_ok && old.raw_focus_hwnd == now.raw_focus_hwnd
            && old.caret_hwnd == now.caret_hwnd && old.active_hwnd == now.active_hwnd
            && old.ime_focus_hwnd == now.ime_focus_hwnd && old.langid == now.langid
            && old.primary_lang == now.primary_lang && old.tid == now.tid
            && old.exe == now.exe && old.elevated == now.elevated,
        _ => false,
    }
}

fn snapshot_current(expected: Option<&ForegroundSnapshot>) -> bool {
    snapshots_match(expected, ForegroundSnapshot::capture().as_ref())
}

fn should_cache_caret_position(caret_enabled: bool, popup_enabled: bool) -> bool {
    caret_enabled || popup_enabled
}

fn raw_observation_fresh(sample: Option<RawImeObservation>) -> bool {
    sample.is_some_and(|value| value.open.is_some() && value.conv.is_some())
}

fn wm_ime_window_changed(before: Option<RawImeObservation>, after: Option<RawImeObservation>) -> bool {
    matches!((before, after), (Some(before), Some(after)) if before.ime_hwnd != after.ime_hwnd)
}

fn wm_mode_changed(before: Option<RawImeObservation>, after: Option<RawImeObservation>) -> bool {
    matches!((before, after), (Some(before), Some(after))
        if before.ime_hwnd == after.ime_hwnd
            && before.open.is_some() && before.conv.is_some()
            && after.open.is_some() && after.conv.is_some()
            && (before.open != after.open || before.conv != after.conv))
}

fn pending_manual_change_observed(
    before: Option<RawImeObservation>,
    after: Option<RawImeObservation>,
    activity_changed_since_focus_stable: bool,
) -> bool {
    activity_changed_since_focus_stable
        && (wm_ime_window_changed(before, after)
            || wm_mode_changed(before, after)
            || !raw_observation_fresh(before)
            || !raw_observation_fresh(after))
}

fn switch_outcome_detail(outcome: SwitchOutcome) -> &'static str {
    match outcome {
        SwitchOutcome::NovaDeliveredUnconfirmed => "Nova消息已发送但未确认",
        SwitchOutcome::UnavailableBeforeSend => "Nova不可用，发送前终止",
        SwitchOutcome::CancelledBeforeSend => "发送前因上下文变化取消",
        SwitchOutcome::DeliveryUnknown => "Nova投递结果未知",
    }
}

fn popup_state_known(language_known: bool, pending_readback: bool, caps: bool, has_caret: bool) -> bool {
    caps || has_caret || (language_known && !pending_readback)
}

fn popup_label(lang: LangCode, caps_lock: bool, unconfirmed: bool) -> &'static str {
    if caps_lock {
        "A"
    } else if unconfirmed {
        "?"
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
    let explicit_exe_rule = cfg.caret_methods.keys().any(|key| key.eq_ignore_ascii_case(exe));
    let methods = if exe.eq_ignore_ascii_case("alma.exe")
        && allowed && !explicit_alma_rule && default == &DEFAULT[..]
    {
        &ALMA_FAST
    } else if exe.eq_ignore_ascii_case("chrome.exe")
        && !explicit_exe_rule && default == &DEFAULT[..]
    {
        &CHROME_FAST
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
            && !worker.watcher.cfg.caret.enable
            && !worker.watcher.cfg.text_popup.enable
            && !shared.auto_switch.load(Ordering::SeqCst)
            && worker.pending_nova.is_none()
            && monitor.is_idle(IDLE_THRESHOLD_MS)
        {
            let mut timeout = worker.caret_overlay.idle_wait_timeout_ms().min(80);
            for deadline in [worker.popup_deadline].into_iter().flatten() {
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
                    if popup_due {
                        worker.popup_deadline = None;
                        worker.popup_overlay.set_visible(false);
                    }
                    worker.popup_overlay.pump_messages();
                    if popup_due {
                        worker.tick_state();
                        next_state = Instant::now() + state_interval;
                    }
                    continue;
                }
            }
        }

        let mut now = Instant::now();
        let nova_due = worker.pending_nova.as_ref().is_some_and(|pending| now >= pending.due);
        if now >= next_state || nova_due {
            worker.tick_state();
            now = Instant::now();
            next_state += state_interval;
            if next_state <= now {
                next_state = now + state_interval;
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
        let mut next_wake = next_state.min(next_caret).min(now + Duration::from_millis(80));
        if let Some(pending) = &worker.pending_nova { next_wake = next_wake.min(pending.due); }
        if next_wake > now {
            let timeout = u32::try_from(next_wake.duration_since(now).as_millis()).unwrap_or(u32::MAX).max(1);
            if monitor.wait_focus(timeout) == WaitOutcome::Woken {
                let woke = Instant::now();
                next_state = woke;
                next_caret = woke;
            }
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
    use super::{pending_manual_change_observed, popup_focus_entered, popup_label, popup_signature_changed, popup_state_known, should_cache_caret_position, snapshots_match, wm_ime_window_changed, wm_mode_changed};
    use crate::ime_detector::{LangCode, RawImeObservation};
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
    fn chrome_preserves_configured_fallback_and_override() {
        use crate::caret_detector::DetectionSource::{GuiInfo, MsaaCaret, UiaSelection};
        let mut cfg = crate::config::Config::default();
        let snap = ForegroundSnapshot { exe: Some("chrome.exe".into()), ..snapshot() };
        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap));
        assert_eq!(methods[0], GuiInfo);
        assert_eq!(methods[1], MsaaCaret);
        assert_eq!(methods, &[GuiInfo, MsaaCaret]);
        assert!(!methods.contains(&UiaSelection));
        cfg.caret_methods.insert("chrome.exe".into(), vec![MsaaCaret, GuiInfo]);
        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap));
        assert_eq!(methods, &[MsaaCaret, GuiInfo]);
        cfg.caret_methods.remove("chrome.exe");
        cfg.caret_methods.insert("default".into(), vec![UiaSelection, GuiInfo]);
        let (methods, _) = super::caret_probe_args(&cfg, Some(&snap));
        assert_eq!(methods, &[UiaSelection, GuiInfo]);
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
        assert!(popup_state_known(false, true, true, false));
        assert!(!popup_state_known(false, true, false, false));
        assert!(!popup_state_known(true, true, false, false));
        assert!(popup_state_known(true, false, false, false));
        assert!(popup_state_known(false, false, true, false));
        assert!(popup_state_known(false, true, false, true));
    }

    #[test]
    fn fresh_wm_change_cancels_pending_nova_write() {
        let before = RawImeObservation { ime_hwnd: HWND(20usize as *mut _), open: Some(1), conv: Some(0) };
        assert!(!wm_mode_changed(Some(before), Some(before)));
        assert!(wm_mode_changed(Some(before), Some(RawImeObservation { conv: Some(1), ..before })));
        assert!(wm_ime_window_changed(Some(before), Some(RawImeObservation { ime_hwnd: HWND(21usize as *mut _), ..before })));
        assert!(!wm_mode_changed(Some(before), Some(RawImeObservation { open: None, conv: None, ..before })));
        assert!(!wm_ime_window_changed(Some(before), None));
    }

    #[test]
    fn pending_nova_ignores_typing_but_respects_observed_manual_change() {
        let before = RawImeObservation { ime_hwnd: HWND(20usize as *mut _), open: Some(1), conv: Some(0) };
        let changed = RawImeObservation { conv: Some(1), ..before };
        assert!(!pending_manual_change_observed(Some(before), Some(before), true));
        assert!(pending_manual_change_observed(Some(before), Some(changed), true));
        assert!(!pending_manual_change_observed(Some(before), Some(changed), false));
        assert!(pending_manual_change_observed(Some(before), None, true));
        assert!(!pending_manual_change_observed(Some(before), None, false));
    }

    #[test]
    fn unconfirmed_nova_popup_shows_unknown_and_caps_remains_a() {
        assert_eq!(popup_label(LangCode::EN, false, true), "?");
        assert_eq!(popup_label(LangCode::ZH, false, true), "?");
        assert_eq!(popup_label(LangCode::EN, true, true), "A");
        assert_eq!(popup_label(LangCode::EN, false, false), "英");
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
