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

use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
use ime_switcher::nova_control::{AsyncNova, NovaMode, NovaOperation};
use idle_wake::{ActivityMonitor, WaitOutcome};
use ime_detector::{ImeDetector, LangCode};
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
        nova_broadcast_mode: AtomicU32::new(0),
        nova_broadcast_seq: AtomicU64::new(0),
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
    let nova_broadcast_shared = shared.clone();
    let nova_broadcast_monitor = monitor.clone();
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
        on_nova_mode_changed: Box::new(move |mode, _session_id| {
            nova_broadcast_shared.nova_broadcast_mode.store(mode, Ordering::Relaxed);
            nova_broadcast_shared.nova_broadcast_seq.fetch_add(1, Ordering::Release);
            nova_broadcast_monitor.wake_detector_loop();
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
    /// Latest global Nova mode broadcast and arrival sequence.
    nova_broadcast_mode: AtomicU32,
    nova_broadcast_seq: AtomicU64,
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
struct PendingSwitch {
    method: SwitchMethod,
    target: bool,
    snapshot: ForegroundSnapshot,
    config_generation: u64,
    keyboard_layout: usize,
    due: Instant,
    created: Instant,
    retry_count: u8,
    suppress_stale_nova: bool,
}

#[derive(Clone, Copy)]
struct NovaCache {
    generation: u64,
    timestamp: Instant,
    mode: NovaMode,
}

#[derive(Clone, Copy)]
struct PendingNovaBroadcast {
    seq: u64,
    generation: u64,
    focus_generation: u64,
    due: Instant,
    mode: NovaMode,
    automatic: bool,
    eligible_for_memory: bool,
}

#[derive(Clone, Copy)]
struct NovaAutoSetMarker {
    generation: u64,
    target: NovaMode,
    expires: Instant,
}

impl NovaAutoSetMarker {
    fn matches(&self, generation: u64, mode: NovaMode, now: Instant) -> bool {
        self.generation == generation && self.target == mode && now <= self.expires
    }
}

#[derive(Default)]
struct NovaCorrectionGate {
    generation: u64,
    target: Option<NovaMode>,
    attempts: u8,
    next_allowed: Option<Instant>,
    exhausted_logged: bool,
}

impl NovaCorrectionGate {
    fn allow(&mut self, generation: u64, target: NovaMode, now: Instant) -> bool {
        if self.generation != generation || self.target != Some(target) {
            *self = Self { generation, target: Some(target), ..Self::default() };
        }
        if self.attempts >= 3 {
            if !self.exhausted_logged {
                debug!("[nova] corrective SET limit reached for current app/layout/target");
                self.exhausted_logged = true;
            }
            return false;
        }
        if self.next_allowed.is_some_and(|due| now < due) {
            return false;
        }
        self.attempts += 1;
        self.next_allowed = Some(now + Duration::from_millis(250 * u64::from(self.attempts)));
        true
    }

    fn confirmed(&mut self, generation: u64, actual: NovaMode) {
        if self.generation == generation && self.target == Some(actual) {
            *self = Self::default();
        }
    }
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
    pending_switch: Option<PendingSwitch>,
    last_log: (DetectionSource, Option<(i32, i32)>, Option<CaretPos>, bool, LangCode, String, bool),
    nova: AsyncNova,
    nova_busy: bool,
    nova_request_id: u64,
    nova_cache: Option<NovaCache>,
    nova_last_get: Option<(u64, Instant)>,
    nova_set_context: Option<PendingSwitch>,
    nova_broadcast_seq_seen: u64,
    nova_broadcast_floor: u64,
    nova_broadcast_seen: bool,
    nova_broadcast_pending: Option<PendingNovaBroadcast>,
    nova_auto_broadcast: Option<NovaAutoSetMarker>,
    last_caps_app: Option<String>,
    caps_failed_generation: Option<(String, u64)>,
    caps_off_confirmed_until: Option<(String, Instant)>,
    nova_correction_gate: NovaCorrectionGate,
    app_states: HashMap<String, (bool, Instant)>,
    observed_app_states: HashMap<String, (bool, u64)>,
    auto_set_expected: Option<(String, bool)>,
    visited_apps: HashSet<String>,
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
            pending_switch: None,
            last_log: (
                DetectionSource::None,
                None,
                None,
                false,
                LangCode::EN,
                String::new(),
                false,
            ),
            nova: AsyncNova::new(),
            nova_busy: false,
            nova_request_id: 0,
            nova_cache: None,
            nova_last_get: None,
            nova_set_context: None,
            nova_broadcast_seq_seen: 0,
            nova_broadcast_floor: 0,
            nova_broadcast_seen: false,
            nova_broadcast_pending: None,
            nova_auto_broadcast: None,
            last_caps_app: None,
            caps_failed_generation: None,
            caps_off_confirmed_until: None,
            nova_correction_gate: NovaCorrectionGate::default(),
            app_states: HashMap::new(),
            observed_app_states: HashMap::new(),
            auto_set_expected: None,
            visited_apps: HashSet::new(),
        }
    }

    /// 检查配置版本号并在变更时热刷新 caret 悬浮窗样式
    fn sync_config(&mut self) {
        let old_repeat_on_focus = self.watcher.cfg.text_popup.repeat_on_focus;
        let old_method = self.watcher.cfg.autoswitch.method;
        let old_memory_match = self.watcher.cfg.autoswitch.memory_match.clone();
        let old_memory_minutes = self.watcher.cfg.autoswitch.memory_minutes;
        if !self.watcher.refresh() {
            return;
        }

        let cfg = &self.watcher.cfg;
        if old_memory_match != cfg.autoswitch.memory_match
            || old_memory_minutes != cfg.autoswitch.memory_minutes
        {
            self.app_states.clear();
            self.observed_app_states.clear();
            self.auto_set_expected = None;
        }
        if old_method != cfg.autoswitch.method {
            self.observed_app_states.clear();
            // Re-evaluate the foreground under the newly selected switch method.
            self.visited_apps.clear();
            self.switcher = AutoSwitcher::new();
            debug!("[ime_switcher] method changed; kept valid opt-in memory and reset switch context");
            self.nova_cache = None;
            self.nova_last_get = None;
            self.nova_set_context = None;
            self.nova_broadcast_seen = false;
            self.nova_broadcast_pending = None;
            self.nova_auto_broadcast = None;
            self.nova_correction_gate = NovaCorrectionGate::default();
            self.ime_detector = ImeDetector::new();
            self.pending_switch = None;
            self.ime_state_unconfirmed = true;
        }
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

    fn schedule_nova_retry_once(
        pending_switch: &mut Option<PendingSwitch>,
        mut pending: PendingSwitch,
        now: Instant,
        method: SwitchMethod,
        auto_enabled: bool,
        config_generation: u64,
    ) {
        if pending.retry_count != 0 || pending_switch.is_some()
            || method != SwitchMethod::Nova || !auto_enabled
            || pending.config_generation != config_generation
            || !ForegroundSnapshot::capture().as_ref()
                .is_some_and(|current| ime_switcher::same_app_context(&pending.snapshot, current)
                    && ime_switcher::current_keyboard_layout(current.tid) == pending.keyboard_layout)
        {
            return;
        }
        pending.retry_count = 1;
        pending.created = now;
        pending.due = now + Duration::from_millis(100);
        debug!("[nova] SET unknown; retrying once in 100ms app={}", pending.snapshot.exe.as_deref().unwrap_or("?"));
        *pending_switch = Some(pending);
    }

    /// A 段（100ms）：更新语言状态、自动切换与 caret 悬浮窗显隐
    fn tick_state(&mut self) {
        let cfg = &self.watcher.cfg;
        let memory_ttl = Duration::from_secs(u64::from(cfg.autoswitch.memory_minutes) * 60);
        self.app_states.retain(|exe, (_, expires)| *expires > Instant::now() && cfg.autoswitch.remembers(exe));
        let focus_generation = self.monitor.focus_generation();
        let snap = ForegroundSnapshot::capture();
        let app_key = snap.as_ref().and_then(|ctx| ctx.exe.as_deref()).map(str::to_lowercase);
        let caps_transition_changed = self.last_caps_app.as_ref() != app_key.as_ref();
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
        let auto = self.shared.auto_switch.load(Ordering::SeqCst);
        let is_nova = cfg.autoswitch.method == SwitchMethod::Nova;
        let wm_lang = if is_nova { self.ime_detector.cached_lang().unwrap_or(self.current_lang) } else { self.ime_detector.detect(snap.as_ref()) };
        let raw = self.ime_detector.raw_observation();
        // ID 0 and per-exe memory follow the application, not its individual top-level HWND/thread.
        let nova_generation = {
            let mut hasher = DefaultHasher::new();
            if let Some(context) = snap.as_ref() {
                context.exe.as_ref().map(|exe| exe.to_lowercase()).hash(&mut hasher);
                context.langid.hash(&mut hasher);
                context.primary_lang.hash(&mut hasher);
                ime_switcher::current_keyboard_layout(context.tid).hash(&mut hasher);
            }
            self.watcher.last_gen.hash(&mut hasher);
            hasher.finish()
        };
        // ID 0 is the global mode; its async reply is scoped to the foreground
        // exe/layout generation so a fast app switch cannot accept an old reply.
        let mut nova_set_reply = None;
        while let Some(reply) = self.nova.poll() {
            self.nova_busy = false;
            let generation_current = reply.generation == nova_generation && reply.id > self.nova_broadcast_floor;
            if is_nova && generation_current {
                match reply.operation {
                    NovaOperation::Get => match reply.result {
                        Ok(Some(mode)) => {
                            let changed = self.nova_cache.is_none_or(|cache| cache.mode != mode);
                            self.nova_cache = Some(NovaCache { generation: reply.generation, timestamp: Instant::now(), mode });
                            if let Some(key) = app_key.as_ref() {
                                record_observed_app_state(&mut self.observed_app_states, key, mode == NovaMode::Chinese, reply.generation);
                            }
                            self.ime_state_unconfirmed = false;
                            self.ime_detail = format!("Nova global ascii_mode：{mode:?}");
                            if changed { debug!("[nova] GET confirmed global mode={mode:?}"); }
                        }
                        Ok(None) => {
                            self.nova_cache = None;
                            self.ime_state_unconfirmed = true;
                            self.ime_detail = "Nova global mode unavailable; status unknown".into();
                            debug!("[nova] GET returned no global mode");
                        }
                        Err(error) => {
                            self.nova_cache = None;
                            self.ime_state_unconfirmed = true;
                            self.ime_detail = format!("Nova ascii_mode 读取失败：{error:?}；状态未知");
                            debug!("[nova] GET failed: {error:?}");
                        }
                    },
                    NovaOperation::Set { target } => nova_set_reply = Some((target, reply.result, self.nova_set_context.take())),
                }
            } else {
                if matches!(reply.operation, NovaOperation::Set { .. }) {
                    self.nova_set_context = None;
                }
                debug!("[nova] discarded stale reply id={} operation={:?} request_generation={} current_generation={} request_focus={} current_focus={} method_nova={is_nova}",
                    reply.id, reply.operation, reply.generation, nova_generation, reply.focus_generation, focus_generation);
            }
        }
        let broadcast_seq = self.shared.nova_broadcast_seq.load(Ordering::Acquire);
        if broadcast_seq != self.nova_broadcast_seq_seen {
            self.nova_broadcast_seq_seen = broadcast_seq;
            self.nova_broadcast_floor = self.nova_request_id;
            let broadcast_mode = self.shared.nova_broadcast_mode.load(Ordering::Relaxed);
            if is_nova {
                if !self.nova_broadcast_seen {
                    debug!("[nova] global mode broadcasts detected; polling fallback disabled");
                }
                self.nova_broadcast_seen = true;
                match broadcast_mode {
                    1 | 2 => {
                        let mode = if broadcast_mode == 1 { NovaMode::Chinese } else { NovaMode::English };
                        let received_at = Instant::now();
                        let automatic = self.nova_auto_broadcast
                            .is_some_and(|marker| marker.matches(nova_generation, mode, received_at));
                        if automatic {
                            self.nova_auto_broadcast = None;
                        }
                        let stable_at_receive = !foreground_changed
                            && !caps_transition_changed
                            && focus_generation == self.caret_focus_generation
                            && self.pending_switch.is_none()
                            && self.nova_set_context.is_none();
                        self.nova_broadcast_pending = Some(PendingNovaBroadcast {
                            seq: broadcast_seq,
                            generation: nova_generation,
                            focus_generation,
                            due: received_at + Duration::from_millis(100),
                            mode,
                            automatic,
                            eligible_for_memory: stable_at_receive,
                        });
                        debug!("[nova] global mode broadcast queued for stability mode={mode:?} delay_ms=100");
                    }
                    _ => {
                        self.nova_broadcast_pending = None;
                        self.nova_cache = None;
                        self.ime_state_unconfirmed = true;
                        self.ime_detail = "Nova broadcast reported unknown mode".into();
                        debug!("[nova] global mode broadcast reported unknown value");
                    }
                }
            }
        }
        let latest_broadcast_seq = self.shared.nova_broadcast_seq.load(Ordering::Acquire);
        if is_nova && let Some(pending) = self.nova_broadcast_pending {
            let attribution_stable = nova_broadcast_can_be_attributed(
                pending.eligible_for_memory,
                pending.generation == nova_generation,
                pending.focus_generation == focus_generation,
                self.pending_switch.is_none() && self.nova_set_context.is_none(),
            );
            if !attribution_stable && pending.eligible_for_memory
                || pending.generation != nova_generation
                || pending.focus_generation != focus_generation
                || self.pending_switch.is_some()
                || self.nova_set_context.is_some()
            {
                self.nova_broadcast_pending = None;
                debug!("[nova] discarded delayed global mode broadcast after app/layout/focus or pending operation change");
            } else if pending.seq == latest_broadcast_seq && Instant::now() >= pending.due {
                self.nova_broadcast_pending = None;
                let timestamp = Instant::now();
                let mode = pending.mode;
                let automatic = pending.automatic;
                self.nova_cache = Some(NovaCache { generation: nova_generation, timestamp, mode });
                self.nova_last_get = Some((nova_generation, timestamp));
                self.current_lang = nova_mode_lang(mode);
                self.ime_state_unconfirmed = false;
                self.ime_detail = format!("Nova global mode broadcast：{mode:?}");
                if pending.eligible_for_memory && let Some(key) = app_key.as_ref() {
                    if observe_nova_broadcast(
                        &mut self.observed_app_states, &mut self.app_states, key,
                        mode == NovaMode::Chinese, nova_generation, timestamp, memory_ttl,
                        cfg.autoswitch.remembers(key), automatic,
                    ) {
                        debug!("[nova] stable user mode change remembered app={key} ttl_minutes={}", cfg.autoswitch.memory_minutes);
                    }
                }
                debug!("[nova] stable global mode={mode:?} observed for current app/layout automatic={automatic}");
            }
        }
        if !is_nova {
            self.nova_cache = None;
            self.nova_last_get = None;
        }
        let defer_nova_get_for_switch = is_nova && auto
            && snap.as_ref().is_some_and(|context| ime_switcher::supports_chinese_layout(context.primary_lang))
            && (foreground_changed || focus_generation != self.caret_focus_generation
                || self.pending_switch.is_some()
                || app_key.as_ref().is_some_and(|key| !self.visited_apps.contains(key)));
        let (mut lang, mut state_known) = match cfg.autoswitch.method {
            SwitchMethod::Ime => {
                if self.ime_state_unconfirmed && self.ime_detector.is_fresh() {
                    self.ime_state_unconfirmed = false;
                }
                (wm_lang, self.ime_detector.is_known() && !self.ime_state_unconfirmed)
            }
            SwitchMethod::Nova => {
                let fresh = self.nova_cache.filter(|cache| cache.generation == nova_generation
                    && (self.nova_broadcast_seen || cache.timestamp.elapsed() <= Duration::from_millis(500)));
                let get_due = self.nova_last_get.is_none_or(|(generation, at)| generation != nova_generation || at.elapsed() >= Duration::from_millis(100));
                let cache_current = self.nova_cache.is_some_and(|cache| cache.generation == nova_generation);
                let polling_allowed = !self.nova_broadcast_seen
                    || (!cache_current && self.nova_broadcast_pending.is_none());
                if !self.nova_busy && get_due && nova_set_reply.is_none() && !defer_nova_get_for_switch && polling_allowed {
                    self.nova_request_id = self.nova_request_id.wrapping_add(1);
                    self.nova_busy = self.nova.submit(self.nova_request_id, nova_generation, focus_generation, NovaOperation::Get);
                    if self.nova_busy { self.nova_last_get = Some((nova_generation, Instant::now())); }
                }
                match fresh {
                    Some(cache) => {
                        self.ime_state_unconfirmed = false;
                        (nova_mode_lang(cache.mode), true)
                    }
                    None => {
                        self.ime_state_unconfirmed = true;
                        (wm_lang, false)
                    }
                }
            },
        };
        let mut caps = caps_lock_on();
        let mut caps_transition_failed = false;
        if caps_transition_changed {
            self.last_caps_app = app_key.clone();
            if app_key.is_some() && !ime_switcher::ensure_caps_lock_off() {
                self.caps_off_confirmed_until = None;
                caps_transition_failed = true;
                self.caps_failed_generation = app_key.clone().map(|key| (key, self.watcher.last_gen));
                caps = caps_lock_on();
                self.pending_switch = None;
                log::error!("[ime_switcher] Caps Lock clear failed on foreground executable change; mode SET cancelled");
            } else if let Some(key) = app_key.as_ref() {
                self.caps_failed_generation = None;
                self.caps_off_confirmed_until = Some((key.clone(), Instant::now() + Duration::from_millis(500)));
                caps = caps_lock_on();
            } else {
                self.caps_off_confirmed_until = None;
                self.caps_failed_generation = None;
            }
        }
        let caps_generation_blocked = app_key.as_ref().is_some_and(|key| {
            self.caps_failed_generation.as_ref()
                .is_some_and(|(failed_key, generation)| failed_key == key && *generation == self.watcher.last_gen)
        });
        let mut due_switch_outcome = None;
        if let Some(pending) = self.pending_switch.take() {
            let live_snap = ForegroundSnapshot::capture();
            let context_valid = !caps_generation_blocked && cfg.autoswitch.method == pending.method && auto
                && pending.config_generation == self.watcher.last_gen
                && live_snap.as_ref().is_some_and(|current| {
                    switch_context_matches(pending.method, &pending.snapshot, current)
                        && ime_switcher::current_keyboard_layout(current.tid) == pending.keyboard_layout
                });
            if !context_valid {
                debug!("[ime_switcher] pending switch cancelled before send reason=context-changed app={}", pending.snapshot.exe.as_deref().unwrap_or("?"));
            } else if Instant::now() >= pending.due {
                let still_current = ForegroundSnapshot::capture().as_ref()
                    .is_some_and(|current| switch_context_matches(pending.method, &pending.snapshot, current)
                        && ime_switcher::current_keyboard_layout(current.tid) == pending.keyboard_layout);
                if pending.method == SwitchMethod::Nova && still_current {
                    if pending.created.elapsed() > Duration::from_secs(2) {
                        self.ime_state_unconfirmed = true;
                        self.ime_detail = "Nova SET 请求队列不可用；状态未知".into();
                        debug!("[nova] SET abandoned after queue remained unavailable for 2s");
                    } else if self.nova_busy {
                        self.pending_switch = Some(pending);
                    } else if !ensure_caps_for_set(&mut self.caps_off_confirmed_until, pending.snapshot.exe.as_deref().unwrap_or(""), Instant::now()) {
                        caps = caps_lock_on();
                        due_switch_outcome = Some((pending.method, pending.target, SwitchOutcome::CapsLockStillOn));
                    } else {
                        caps = caps_lock_on();
                        self.nova_request_id = self.nova_request_id.wrapping_add(1);
                        if self.nova.submit(self.nova_request_id, nova_generation, self.monitor.focus_generation(),
                            NovaOperation::Set { target: if pending.target { NovaMode::Chinese } else { NovaMode::English } }) {
                            self.nova_busy = true;
                            self.nova_auto_broadcast = Some(NovaAutoSetMarker {
                                generation: nova_generation,
                                target: if pending.target { NovaMode::Chinese } else { NovaMode::English },
                                expires: Instant::now() + Duration::from_secs(2),
                            });
                            self.nova_cache = None;
                            self.nova_last_get = None;
                            self.ime_state_unconfirmed = true;
                            state_known = false;
                            self.ime_detail = "Nova global SET 等待读回".into();
                            debug!("[nova] SET queued target={} app={}", if pending.target { "zh" } else { "en" }, pending.snapshot.exe.as_deref().unwrap_or("?"));
                            self.nova_set_context = Some(pending);
                        } else {
                            self.pending_switch = Some(pending);
                        }
                    }
                } else {
                    let outcome = if !still_current || self.watcher.last_gen != config::generation() {
                        SwitchOutcome::CancelledBeforeSend
                    } else if pending.snapshot.default_ime_wnd() == HWND::default() {
                        SwitchOutcome::UnavailableBeforeSend
                    } else if ensure_caps_for_set(&mut self.caps_off_confirmed_until, pending.snapshot.exe.as_deref().unwrap_or(""), Instant::now()) {
                        caps = caps_lock_on();
                        ime_switcher::apply_generic_ime(&pending.snapshot, pending.target)
                    } else {
                        caps = caps_lock_on();
                        SwitchOutcome::CapsLockStillOn
                    };
                    due_switch_outcome = Some((pending.method, pending.target, outcome));
                }
            } else {
                self.pending_switch = Some(pending);
            }
        }
        if self.pending_switch.as_ref().is_some_and(|pending| {
            pending.method == SwitchMethod::Nova && pending.suppress_stale_nova
        }) {
            // A cached global mode may be from the previous app while a
            // first-seen app is waiting for its configured target to be applied.
            state_known = false;
            self.ime_state_unconfirmed = true;
            self.ime_detail = "Nova first-seen app waiting for configured mode".into();
        }
        let mut actual_set_readback = false;
        if let Some((target, result, set_context)) = nova_set_reply {
            let replied_at = Instant::now();
            self.nova_last_get = Some((nova_generation, replied_at));
            match result {
                Ok(Some(actual)) => {
                    actual_set_readback = true;
                    self.nova_cache = Some(NovaCache { generation: nova_generation, timestamp: replied_at, mode: actual });
                    if let Some(key) = app_key.as_ref() {
                        record_observed_app_state(&mut self.observed_app_states, key, actual == NovaMode::Chinese, nova_generation);
                    }
                    if actual == target {
                        self.nova_correction_gate.confirmed(nova_generation, actual);
                    }
                    lang = nova_mode_lang(actual);
                    state_known = true;
                    self.current_lang = lang;
                    self.ime_state_unconfirmed = false;
                    self.ime_detail = format!("Nova global IPC 实际读回：{actual:?}");
                    if actual != target {
                        debug!("[nova] actual mode mismatch target={} actual={actual:?}; state reflects actual reply", if target == NovaMode::Chinese { "zh" } else { "en" });
                    } else {
                        debug!("[nova] active ascii_mode confirmed actual={actual:?}");
                    }
                }
                Ok(None) => {
                    self.nova_cache = None;
                    state_known = false;
                    self.ime_state_unconfirmed = true;
                    self.ime_detail = "Nova global SET returned no mode".into();
                    debug!("[nova] SET returned no global mode");
                    if let Some(pending) = set_context {
                        let method = cfg.autoswitch.method;
                        let auto_enabled = self.shared.auto_switch.load(Ordering::SeqCst);
                        let config_generation = self.watcher.last_gen;
                        Self::schedule_nova_retry_once(&mut self.pending_switch, pending, replied_at, method, auto_enabled, config_generation);
                    }
                }
                Err(error) => {
                    self.nova_cache = None;
                    state_known = false;
                    self.ime_state_unconfirmed = true;
                    self.ime_detail = format!("Nova SET 失败：{error:?}；状态未知");
                    debug!("[nova] SET failed: {error:?}");
                    if let Some(pending) = set_context {
                        let method = cfg.autoswitch.method;
                        let auto_enabled = self.shared.auto_switch.load(Ordering::SeqCst);
                        let config_generation = self.watcher.last_gen;
                        Self::schedule_nova_retry_once(&mut self.pending_switch, pending, replied_at, method, auto_enabled, config_generation);
                    }
                }
            }
        }
        self.color = resolve_state_color(cfg, lang, state_known, caps);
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
        let display_lang = if cfg.autoswitch.method == SwitchMethod::Ime && !self.ime_detector.is_known() {
            self.ime_detector.cached_lang().unwrap_or(lang)
        } else { lang };
        self.color = resolve_state_color(cfg, display_lang, state_known, caps);
        if let Some((method, target, outcome)) = due_switch_outcome {
            match (method, outcome) {
                (SwitchMethod::Ime, SwitchOutcome::GenericSent) => {
                    if let Some(key) = app_key.as_ref() {
                        self.auto_set_expected = Some((key.clone(), target));
                    }
                    self.ime_state_unconfirmed = true;
                    self.ime_detector.log_next_readback(target);
                    state_known = false;
                    self.color = resolve_state_color(cfg, display_lang, false, caps);
                    self.ime_detail = "generic WM_IME_CONTROL 已发送，等待新鲜 WM readback".into();
                    debug!("[ime_switcher] generic request sent target={}; awaiting fresh WM readback", if target { "zh" } else { "en" });
                }
                (_, SwitchOutcome::CapsLockStillOn) => {
                    self.ime_detail = "Caps Lock 无法关闭，本次自动切换已取消".into();
                    debug!("[ime_switcher] Caps Lock is still on; input-mode switch was not sent");
                }
                (_, other) => {
                    self.ime_state_unconfirmed = true;
                    state_known = false;
                    self.ime_detail = format!("切换结果未知：{other:?}；不会重试或回退 WM");
                    debug!("[ime_switcher] request outcome={other:?}; no retry/fallback");
                }
            }
            self.color = resolve_state_color(cfg, lang, state_known, caps);
        }
        let exe = snap.as_ref().and_then(|s| s.exe.as_deref()).unwrap_or("");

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
        let popup_pos = probe.as_ref().and_then(|p| {
            if p.held && focus_generation != self.caret_focus_generation {
                None
            } else {
                p.popup_anchor.or_else(|| p.editable_pos())
            }
        });
        let source = probe.as_ref().map_or(DetectionSource::None, |p| p.source);
        let readonly = probe.as_ref().is_some_and(|p| p.readonly_doc);
        let raw_xy = probe.as_ref().and_then(|p| p.pos).map(|p| (p.0, p.1));
        let log_key = (source, raw_xy, popup_pos, readonly, lang, exe.to_string(), state_known);
        if log_key != self.last_log {
            self.last_log = log_key;
            let state = if state_known { lang.as_str() } else { "?" };
            debug!("[caret] 程序={exe} 来源={source:?} 位置={raw_xy:?} popup_anchor={popup_pos:?} 只读={readonly} method={:?} state={state} auto={auto}", cfg.autoswitch.method);
        }

        let app_matches = snap
            .as_ref()
            .and_then(|s| s.exe.as_deref())
            .is_some_and(|e| cfg.autoswitch.allows(e));
        let post_decision_generation = self.monitor.activity_generation();
        let configured_default = cfg.autoswitch.default_is_zh();
        let remembered_state = app_key.as_ref().and_then(|key| {
            cfg.autoswitch.remembers(key).then(|| remembered_app_state(&self.app_states, key, Instant::now())).flatten()
        });
        let post_decision = self.switcher.update(
            snap.as_ref(), auto, app_matches, configured_default,
            autoswitch_signature(cfg), focus_generation,
            probe.as_ref().and_then(|p| p.editable_focus()).map(|h| HWND(h as *mut _)),
            post_decision_generation,
        );
        let mut decision_scheduled = false;
        if let Some((rule_target, ctx)) = post_decision {
            let target = remembered_state.unwrap_or(rule_target);
            let still_current = !caps_transition_failed && !caps_generation_blocked && ForegroundSnapshot::capture().as_ref()
                .is_some_and(|current| switch_context_matches(cfg.autoswitch.method, ctx, current));
            if !still_current {
                debug!("[ime_switcher] foreground changed; decision cancelled");
                self.switcher.failed(ctx, post_decision_generation);
            } else {
                let method = cfg.autoswitch.method;
                decision_scheduled = true;
                if let Some(key) = app_key.as_ref() {
                    self.visited_apps.insert(key.clone());
                }
                self.pending_switch = Some(PendingSwitch { method, target, snapshot: ctx.clone(),
                    config_generation: self.watcher.last_gen,
                    keyboard_layout: ime_switcher::current_keyboard_layout(ctx.tid),
                    due: Instant::now() + Duration::from_millis(80), created: Instant::now(),
                    retry_count: 0, suppress_stale_nova: method == SwitchMethod::Nova && remembered_state.is_none() });
                if method == SwitchMethod::Ime {
                    self.ime_state_unconfirmed = true;
                    self.color = resolve_state_color(cfg, lang, false, caps);
                }
                self.ime_detail = match method {
                    SwitchMethod::Ime => "generic IME 请求等待 80ms 焦点稳定".into(),
                    SwitchMethod::Nova => "Nova session IPC 请求等待 80ms 焦点稳定".into(),
                };
                debug!("[ime_switcher] request scheduled delay_ms=80 method={method:?} target={} source={} app={}",
                    if target { "zh" } else { "en" },
                    if remembered_state.is_some() { "per-exe-memory" } else { "default/match" },
                    ctx.exe.as_deref().unwrap_or("?"));
            }
        }
        if cfg.autoswitch.method == SwitchMethod::Nova && auto && !caps_transition_failed && !caps_generation_blocked && !decision_scheduled
            && self.pending_switch.is_none() && !self.nova_busy
            && let Some(context) = snap.as_ref()
            && ime_switcher::supports_chinese_layout(context.primary_lang)
            && let Some(cache) = self.nova_cache.filter(|cache| cache.generation == nova_generation)
        {
            let key = context.exe.as_deref().unwrap_or("").to_lowercase();
            let rule_target = cfg.autoswitch.default_is_zh() ^ cfg.autoswitch.allows(&key);
            let target = remembered_state.unwrap_or(rule_target);
            let target_mode = if target { NovaMode::Chinese } else { NovaMode::English };
            if cache.mode == target_mode {
                self.nova_correction_gate.confirmed(nova_generation, cache.mode);
            } else if self.nova_correction_gate.allow(nova_generation, target_mode, Instant::now()) {
                self.pending_switch = Some(PendingSwitch {
                    method: SwitchMethod::Nova,
                    target,
                    snapshot: context.clone(),
                    config_generation: self.watcher.last_gen,
                    keyboard_layout: ime_switcher::current_keyboard_layout(context.tid),
                    due: Instant::now() + Duration::from_millis(80),
                    created: Instant::now(),
                    retry_count: 0,
                    suppress_stale_nova: false,
                });
                debug!("[nova] global mode conflicts with Indicator target; bounded corrective SET scheduled app={key}");
            }
        }
        if state_known && cfg.autoswitch.method == SwitchMethod::Ime && !decision_scheduled
            && !actual_set_readback && self.pending_switch.is_none()
            && let Some(key) = app_key.as_ref()
        {
            let state = lang == LangCode::ZH;
            let changed = record_observed_app_state(&mut self.observed_app_states, key, state, nova_generation);
            let auto_write = self.auto_set_expected.as_ref().is_some_and(|(exe, _)| exe.eq_ignore_ascii_case(key));
            if auto_write {
                self.auto_set_expected = None;
            } else if changed && cfg.autoswitch.remembers(key) {
                // A mode transition observed through this foreground app's WM IME state is attributable to it.
                self.app_states.insert(key.clone(), (state, Instant::now() + memory_ttl));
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
        if !popup_state_known(state_known, cfg.autoswitch.method == SwitchMethod::Ime && self.ime_detector.is_pending_readback(), caps, popup_pos.is_some()) {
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
            if let Some((x, y, h)) = popup_pos {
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

fn nova_mode_lang(mode: NovaMode) -> LangCode {
    match mode {
        NovaMode::Chinese => LangCode::ZH,
        NovaMode::English => LangCode::EN,
    }
}

fn popup_state_known(language_known: bool, pending_readback: bool, caps: bool, has_caret: bool) -> bool {
    caps || has_caret || (language_known && !pending_readback)
}

fn switch_context_matches(method: SwitchMethod, expected: &ForegroundSnapshot, current: &ForegroundSnapshot) -> bool {
    match method {
        SwitchMethod::Ime => ime_switcher::same_foreground_context(expected, current),
        SwitchMethod::Nova => ime_switcher::same_app_context(expected, current),
    }
}

fn caps_confirmation_reusable(
    cached_app: &str,
    expires: Instant,
    app: &str,
    now: Instant,
    caps_lock_on: bool,
) -> bool {
    cached_app == app && now <= expires && !caps_lock_on
}

fn ensure_caps_for_set(cache: &mut Option<(String, Instant)>, app: &str, now: Instant) -> bool {
    if cache.as_ref().is_some_and(|(cached_app, expires)| {
        caps_confirmation_reusable(cached_app, *expires, app, now, caps_lock_on())
    }) {
        return true;
    }
    let confirmed = ime_switcher::ensure_caps_lock_off();
    if confirmed {
        *cache = Some((app.to_string(), now + Duration::from_millis(500)));
    } else {
        *cache = None;
    }
    confirmed
}

fn nova_broadcast_can_be_attributed(
    stable_at_receive: bool,
    same_generation: bool,
    same_focus_generation: bool,
    no_pending_operation: bool,
) -> bool {
    stable_at_receive && same_generation && same_focus_generation && no_pending_operation
}

fn observe_nova_broadcast(
    observed: &mut HashMap<String, (bool, u64)>,
    app_states: &mut HashMap<String, (bool, Instant)>,
    key: &str,
    state: bool,
    generation: u64,
    now: Instant,
    ttl: Duration,
    selected: bool,
    automatic: bool,
) -> bool {
    let changed = record_observed_app_state(observed, key, state, generation);
    if changed && selected && !automatic {
        app_states.insert(key.to_string(), (state, now + ttl));
        return true;
    }
    false
}

fn record_observed_app_state(
    observed: &mut HashMap<String, (bool, u64)>,
    key: &str,
    state: bool,
    generation: u64,
) -> bool {
    let previous = observed.insert(key.to_string(), (state, generation));
    previous.is_some_and(|(old, old_generation)| old_generation == generation && old != state)
}

fn remembered_app_state(
    app_states: &HashMap<String, (bool, Instant)>,
    key: &str,
    now: Instant,
) -> Option<bool> {
    app_states.get(key).filter(|(_, expires)| *expires > now).map(|(state, _)| *state)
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
    cfg.autoswitch.memory_match.hash(&mut hasher);
    cfg.autoswitch.memory_minutes.hash(&mut hasher);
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
            && worker.pending_switch.is_none()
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
        let nova_due = worker.pending_switch.as_ref().is_some_and(|pending| now >= pending.due);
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
        if let Some(pending) = &worker.pending_switch { next_wake = next_wake.min(pending.due); }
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

fn resolve_state_color(cfg: &config::Config, lang: LangCode, state_known: bool, caps: bool) -> u32 {
    if state_known {
        resolve_color(cfg, lang)
    } else if caps {
        cfg.color_for_lang("caps").unwrap_or(0xFF808080)
    } else {
        0xFF808080
    }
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
    use super::{caps_confirmation_reusable, nova_broadcast_can_be_attributed, nova_mode_lang, observe_nova_broadcast, popup_focus_entered, popup_label, popup_signature_changed, popup_state_known, should_cache_caret_position, remembered_app_state, snapshots_match, NovaAutoSetMarker, NovaCorrectionGate};
    use crate::ime_detector::LangCode;
    use crate::ime_switcher::nova_control::NovaMode;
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
    fn caps_off_confirmation_is_reused_only_for_same_app_inside_short_window() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let expires = now + Duration::from_millis(500);
        assert!(caps_confirmation_reusable("editor.exe", expires, "editor.exe", now, false));
        assert!(!caps_confirmation_reusable("editor.exe", expires, "editor.exe", now, true));
        assert!(!caps_confirmation_reusable("editor.exe", expires, "other.exe", now, false));
        assert!(!caps_confirmation_reusable("editor.exe", expires, "editor.exe", expires + Duration::from_millis(1), false));
    }

    #[test]
    fn nova_auto_broadcast_marker_requires_matching_generation_target_and_window() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let marker = NovaAutoSetMarker {
            generation: 9,
            target: NovaMode::Chinese,
            expires: now + Duration::from_secs(2),
        };
        assert!(marker.matches(9, NovaMode::Chinese, now));
        assert!(!marker.matches(9, NovaMode::English, now));
        assert!(!marker.matches(10, NovaMode::Chinese, now));
        assert!(!marker.matches(9, NovaMode::Chinese, now + Duration::from_secs(3)));
    }

    #[test]
    fn nova_broadcast_memory_requires_stability_at_receive_and_confirmation() {
        assert!(nova_broadcast_can_be_attributed(true, true, true, true));
        assert!(!nova_broadcast_can_be_attributed(false, true, true, true));
        assert!(!nova_broadcast_can_be_attributed(true, false, true, true));
        assert!(!nova_broadcast_can_be_attributed(true, true, false, true));
        assert!(!nova_broadcast_can_be_attributed(true, true, true, false));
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
        assert_eq!(methods[4], crate::caret_detector::DetectionSource::UiaEmptyEdit);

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
    fn nova_mode_mapping_uses_only_real_ascii_mode_values() {
        assert_eq!(nova_mode_lang(NovaMode::Chinese), LangCode::ZH);
        assert_eq!(nova_mode_lang(NovaMode::English), LangCode::EN);
    }

    #[test]
    fn nova_broadcast_memory_requires_selected_changed_state_and_same_generation() {
        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut observed = HashMap::new();
        let mut memory = HashMap::new();
        assert!(!observe_nova_broadcast(&mut observed, &mut memory, "editor.exe", false, 7, now, Duration::from_secs(30), true, false));
        assert!(observe_nova_broadcast(&mut observed, &mut memory, "editor.exe", true, 7, now, Duration::from_secs(30), true, false));
        assert_eq!(remembered_app_state(&memory, "editor.exe", now), Some(true));
        assert_eq!(remembered_app_state(&memory, "editor.exe", now + Duration::from_secs(30)), None);

        assert!(!observe_nova_broadcast(&mut observed, &mut memory, "other.exe", false, 7, now, Duration::from_secs(30), false, false));
        assert!(!observe_nova_broadcast(&mut observed, &mut memory, "auto.exe", false, 7, now, Duration::from_secs(30), true, true));
        assert!(!observe_nova_broadcast(&mut observed, &mut memory, "editor.exe", false, 8, now, Duration::from_secs(30), true, false));
        assert_eq!(remembered_app_state(&memory, "other.exe", now), None);
        assert_eq!(remembered_app_state(&memory, "auto.exe", now), None);
    }

    #[test]
    fn nova_correction_has_three_attempts_with_increasing_backoff() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut gate = NovaCorrectionGate::default();
        assert!(gate.allow(4, NovaMode::English, now));
        assert!(!gate.allow(4, NovaMode::English, now + Duration::from_millis(100)));
        assert!(gate.allow(4, NovaMode::English, now + Duration::from_millis(250)));
        assert!(gate.allow(4, NovaMode::English, now + Duration::from_millis(750)));
        assert!(!gate.allow(4, NovaMode::English, now + Duration::from_secs(2)));
        gate.confirmed(4, NovaMode::English);
        assert!(gate.allow(4, NovaMode::English, now + Duration::from_secs(2)));
        assert!(gate.allow(5, NovaMode::Chinese, now));
    }

    #[test]
    fn per_exe_memory_is_opt_in_and_expires_at_ttl() {
        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut states = HashMap::new();
        states.insert("editor.exe".to_string(), (true, now + Duration::from_secs(60)));
        assert_eq!(remembered_app_state(&states, "editor.exe", now), Some(true));
        assert_eq!(remembered_app_state(&states, "editor.exe", now + Duration::from_secs(60)), None);
        assert_eq!(remembered_app_state(&states, "other.exe", now), None);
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
