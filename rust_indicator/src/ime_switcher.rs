//! IME 自动切换状态机与切换方式下发。
//!
//! 自动状态按前台程序、输入布局和规则配置变化触发。IME 消息方式直接设置目标；
//! Shift / Ctrl+Space 是翻转操作，因此执行前必须重新探测真实状态。

use log::debug;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING};
use windows::Win32::System::Pipes::{SetNamedPipeHandleState, WaitNamedPipeW, PIPE_NOWAIT, PIPE_READMODE_MESSAGE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYBDINPUT, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, RegisterWindowMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT};
use crate::idle_wake::ActivityMonitor;
use crate::ime_detector::LangCode;
use crate::win_ctx::{
    send_message_timeout, ForegroundSnapshot, IMC_GETCONVERSIONMODE, IMC_SETCONVERSIONMODE,
    IMC_SETOPENSTATUS, WM_IME_CONTROL,
};

const IME_SWITCH_TIMEOUT_MS: u32 = 80;
const CHINESE_PRIMARY_LANG: u16 = 0x004;

/// 每次前台程序、输入布局或规则配置变化时决策一次；同一程序内手动切换不会被轮询反复覆盖。
pub struct AutoSwitcher {
    last_key: Option<(String, usize, u32, usize, u16, u64)>,
    covered_focus: Option<usize>,
    retry_focus: Option<usize>,
    retry_generation: Option<u64>,
    attempts: u8,
    followup_attempted: bool,
}

const MAX_ATTEMPTS: u8 = 3;

impl AutoSwitcher {
    pub const fn new() -> Self {
        Self { last_key: None, covered_focus: None, retry_focus: None, retry_generation: None, attempts: 0, followup_attempted: false }
    }

    pub fn update<'a>(
        &mut self,
        snap: Option<&'a ForegroundSnapshot>,
        enabled: bool,
        matched: bool,
        default_is_zh: bool,
        rule_generation: u64,
        editable_focus: Option<HWND>,
        activity_generation: u64,
    ) -> Option<(bool, &'a ForegroundSnapshot)> {
        if !enabled {
            *self = Self::new();
            return None;
        }
        // 短暂丢失窗口/进程名不是一次新的前台进入，也不能据此应用默认规则。
        let ctx = snap?;
        let exe = ctx.exe.as_ref()?.to_lowercase();
        let key = (
            exe,
            ctx.fore.0 as usize,
            ctx.tid,
            ctx.ime_focus_hwnd.0 as usize,
            ctx.langid,
            rule_generation,
        );
        let editable = editable_focus.map(|hwnd| hwnd.0 as usize);
        let changed = self.last_key.as_ref() != Some(&key);
        let entered = editable.is_some() && editable != self.covered_focus;
        let focus = ctx.focus_hwnd.0 as usize;
        let retry = self.retry_focus == Some(focus)
            && self.retry_generation == Some(activity_generation)
            && self.attempts < MAX_ATTEMPTS;
        if changed || entered {
            self.attempts = 0;
            self.followup_attempted = false;
            self.retry_focus = None;
            self.retry_generation = None;
        } else if self.retry_focus.is_some() && !retry {
            self.retry_focus = None;
            self.retry_generation = None;
        }
        self.last_key = Some(key);
        // 前台决策覆盖当前 HWND，即使首拍漏探，恢复时也不能再覆盖手动切换。
        if changed || entered {
            self.covered_focus = editable.or(Some(focus));
        }
        if !changed && !entered && !retry {
            return None;
        }
        self.attempts += 1;
        self.retry_focus = None;
        self.retry_generation = None;
        debug!("[ime_switcher] 决策 前台=0x{:x} 可编辑焦点={editable:?} 前台或规则变化={changed} 进入编辑焦点={entered}", ctx.fore.0 as usize);

        // 在中文布局上，true 表示中文原生态，false 表示英文。
        let target_native = target_is_native(default_is_zh, matched);
        Some((target_native, ctx))
    }

    /// 记录唯一一次成功初始写入后的延迟跟进，和普通失败重试共享三次预算。
    pub fn followup_available(&self) -> bool {
        self.attempts == 1 && !self.followup_attempted
    }

    pub fn begin_followup(&mut self) -> bool {
        if self.followup_attempted || self.attempts >= MAX_ATTEMPTS {
            return false;
        }
        self.followup_attempted = true;
        self.attempts += 1;
        true
    }

    pub fn failed(&mut self, ctx: &ForegroundSnapshot, baseline_generation: u64) {
        if self.attempts < MAX_ATTEMPTS {
            self.retry_focus = Some(ctx.focus_hwnd.0 as usize);
            self.retry_generation = Some(baseline_generation);
            debug!("[ime_switcher] 失败，允许短暂重试 {}/{}", self.attempts, MAX_ATTEMPTS);
        } else {
            debug!("[ime_switcher] 已达重试上限 {MAX_ATTEMPTS}");
        }
    }
}

pub(super) fn retry_after_fresh_readback(
    mismatch: bool,
    set_generation: u64,
    current_generation: u64,
) -> bool {
    mismatch && set_generation == current_generation
}

fn target_is_native(default_is_zh: bool, matched: bool) -> bool {
    // 命中名单后反转默认状态：中文默认 + 命中 => 英文，英文默认 + 命中 => 中文。
    default_is_zh ^ matched
}

/// 自动切换只改写中文输入布局；英文已是英文状态，日/韩等其他布局保持原样。
pub fn supports_chinese_layout(primary_lang: u16) -> bool {
    primary_lang == CHINESE_PRIMARY_LANG
}

const NOVA_SYNC_CLASS: PCWSTR = w!("NovaSyncHostWnd");
const NOVA_SYNC_MESSAGE_NAME: PCWSTR = w!("NovaServerSyncUI");

fn nova_mode_id(native: bool) -> u32 {
    if native { 40014 } else { 40013 }
}

fn nova_command(native: bool) -> [u8; 12] {
    let mut command = [0u8; 12];
    command[..4].copy_from_slice(&0x800Du32.to_le_bytes());
    command[4..8].copy_from_slice(&nova_mode_id(native).to_le_bytes());
    command
}

fn nova_reply(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

fn nova_host_for_ime(ime_wnd: HWND) -> Option<HWND> {
    let tid = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(ime_wnd, None) };
    if tid == 0 { return None; }
    let message_only = HWND(-3isize as *mut _);
    let mut after = HWND::default();
    loop {
        let host = unsafe { FindWindowExW(message_only, after, NOVA_SYNC_CLASS, PCWSTR::null()) };
        if host.0.is_null() { return None; }
        let host_tid = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(host, None) };
        if host_tid == tid { return Some(host); }
        after = host;
    }
}

fn nova_pipe_set(native: bool, valid: &dyn Fn() -> bool) -> bool {
    let Ok(username) = std::env::var("USERNAME") else { return false; };
    let path = format!("\\\\.\\pipe\\{}\\NovaNamedPipe", username);
    let path_w = crate::win_ctx::to_wide(&path);
    unsafe {
        if WaitNamedPipeW(PCWSTR(path_w.as_ptr()), 40).is_err() { return false; }
        let Ok(pipe) = CreateFileW(PCWSTR(path_w.as_ptr()), FILE_GENERIC_READ | FILE_GENERIC_WRITE, FILE_SHARE_NONE, None, OPEN_EXISTING, Default::default(), HANDLE::default()) else { return false; };
        let mut mode = PIPE_READMODE_MESSAGE | PIPE_NOWAIT;
        let ok = SetNamedPipeHandleState(pipe, Some(&mode as *const u32), None, None).is_ok();
        let command = nova_command(native);
        let mut written = 0u32;
        let wrote = ok && valid() && WriteFile(pipe, Some(&command), Some(&mut written), None).is_ok() && written == command.len() as u32;
        let mut reply = [0u8; 4];
        let mut read = 0u32;
        let acknowledged = wrote && valid() && ReadFile(pipe, Some(&mut reply), Some(&mut read), None).is_ok() && read == 4 && nova_reply(&reply) == 1;
        let _ = CloseHandle(pipe);
        acknowledged
    }
}

fn nova_refresh(host: HWND) -> bool {
    let message = unsafe { RegisterWindowMessageW(NOVA_SYNC_MESSAGE_NAME) };
    if message == 0 { return false; }
    let mut result = 0usize;
    unsafe { SendMessageTimeoutW(host, message, Default::default(), Default::default(), SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT, 120, Some(&mut result)).0 != 0 }
}

fn ime_ctl(ime_wnd: HWND, imc: usize, value: usize) -> Option<usize> {
    let result = send_message_timeout(ime_wnd, WM_IME_CONTROL, imc, value as isize, IME_SWITCH_TIMEOUT_MS);
    debug!("[ime_switcher] IME hwnd=0x{:x} 命令=0x{imc:x} 参数=0x{value:x} {} 返回={result:?}", ime_wnd.0 as usize, if result.is_some() { "已送达" } else { "超时或错误" });
    result
}

fn generic_wm_set(ime_wnd: HWND, native: bool, valid: &dyn Fn() -> bool) -> bool {
    if !native {
        return valid() && ime_ctl(ime_wnd, IMC_SETOPENSTATUS, 0).is_some();
    }
    let Some(conv) = ime_ctl(ime_wnd, IMC_GETCONVERSIONMODE, 0) else { return false; };
    let desired_conv = (conv & !1usize) | 1;
    valid()
        && ime_ctl(ime_wnd, IMC_SETOPENSTATUS, 1).is_some()
        && valid()
        && ime_ctl(ime_wnd, IMC_SETCONVERSIONMODE, desired_conv).is_some()
}

fn nova_wm_fallback(ime_wnd: HWND, native: bool, valid: &dyn Fn() -> bool) -> bool {
    let Some(conv) = ime_ctl(ime_wnd, IMC_GETCONVERSIONMODE, 0) else { return false; };
    let desired_conv = (conv & !1usize) | usize::from(native);
    valid()
        && ime_ctl(ime_wnd, IMC_SETCONVERSIONMODE, desired_conv).is_some()
        && valid()
        && ime_ctl(ime_wnd, IMC_SETOPENSTATUS, usize::from(native)).is_some()
}

/// Generic IME writes follow TypePilot ordering; only Nova fallback uses KBL ordering.
pub fn apply_ime_message(ctx: &ForegroundSnapshot, native: bool, generation: u64, enabled: &std::sync::atomic::AtomicBool, monitor: &ActivityMonitor, expected_generation: u64) -> bool {
    apply_ime_message_inner(ctx, native, generation, enabled, monitor, Some(expected_generation))
}

pub fn apply_followup_message(ctx: &ForegroundSnapshot, native: bool, generation: u64, enabled: &std::sync::atomic::AtomicBool, monitor: &ActivityMonitor) -> bool {
    let Some(fresh) = ForegroundSnapshot::capture() else { return false; };
    let same_context = fresh.fore == ctx.fore
        && fresh.tid == ctx.tid
        && fresh.langid == ctx.langid
        && fresh.exe.as_deref().zip(ctx.exe.as_deref()).is_some_and(|(now, expected)| now.eq_ignore_ascii_case(expected));
    if !same_context { return false; }
    apply_ime_message_inner(&fresh, native, generation, enabled, monitor, None)
}

fn apply_ime_message_inner(ctx: &ForegroundSnapshot, native: bool, generation: u64, enabled: &std::sync::atomic::AtomicBool, monitor: &ActivityMonitor, expected_generation: Option<u64>) -> bool {
    let valid = || {
        let context_current = if expected_generation.is_some() {
            crate::snapshot_current(Some(ctx))
        } else {
            ForegroundSnapshot::capture().is_some_and(|now| {
                now.fore == ctx.fore
                    && now.tid == ctx.tid
                    && now.langid == ctx.langid
                    && now.exe.as_deref().is_some_and(|name| {
                        ctx.exe.as_deref().is_some_and(|expected| name.eq_ignore_ascii_case(expected))
                    })
            })
        };
        expected_generation.is_none_or(|expected| monitor.activity_generation() == expected)
            && crate::config::generation() == generation
            && enabled.load(std::sync::atomic::Ordering::SeqCst)
            && context_current
    };
    let ime_wnd = ctx.default_ime_wnd();
    if ime_wnd.0.is_null() {
        debug!("[ime_switcher] 无默认 IME 窗口，未发送");
        return false;
    }
    let delivered = if !valid() {
        debug!("[ime_switcher] 下发前上下文、活动或配置变化，取消");
        false
    } else {
        let host = nova_host_for_ime(ime_wnd);
        match direct_channel(host.is_some()) {
            DirectChannel::Nova => {
                let host = host.expect("Nova direct channel requires a same-thread host");
                if !valid() {
                    debug!("[ime_switcher] Nova 下发前上下文、活动或配置变化，取消");
                    false
                } else if nova_pipe_set(native, &valid) {
                    debug!("[ime_switcher] Nova direct pipe ACK mode_id={}（服务已处理；实际状态仍需新鲜 readback）", nova_mode_id(native));
                    if valid() && nova_refresh(host) {
                        debug!("[ime_switcher] Nova registered refresh sent host=0x{:x}；实际状态仍需新鲜 readback", host.0 as usize);
                    } else {
                        debug!("[ime_switcher] Nova registered refresh 未送达或上下文变化；实际状态需新鲜 readback");
                    }
                    true
                } else {
                    debug!("[ime_switcher] Nova pipe 失败，按 KBL conversion-before-open WM fallback");
                    nova_wm_fallback(ime_wnd, native, &valid)
                }
            }
            DirectChannel::WmFallback => generic_wm_set(ime_wnd, native, &valid),
        }
    };
    debug!("[ime_switcher] IME hwnd=0x{:x} SET target={} {}（需新鲜 readback 确认）", ime_wnd.0 as usize, if native { "zh" } else { "en" }, if delivered { "命令已送达" } else { "未完成（上下文变化或消息超时/错误）" });
    delivered
}

/// 按键翻转方式只在实测语言尚未达到目标时发送按键。
pub fn toggle_needed(target_native: bool, current: LangCode) -> bool {
    if target_native { current == LangCode::EN } else { current != LangCode::EN }
}

fn key_input(vk: VIRTUAL_KEY, keyup: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if keyup { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                ..Default::default()
            },
        },
    }
}

fn send_keys(inputs: &[INPUT]) {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        debug!("[ime_switcher] 按键注入仅 {sent}/{} 个事件，可能被 UIPI 拦截", inputs.len());
    }
}

pub fn simulate_shift() {
    send_keys(&[key_input(VK_SHIFT, false), key_input(VK_SHIFT, true)]);
}

pub fn simulate_ctrl_space() {
    send_keys(&[
        key_input(VK_CONTROL, false), key_input(VK_SPACE, false),
        key_input(VK_SPACE, true), key_input(VK_CONTROL, true),
    ]);
}

pub fn make_toggle_task(
    target_native: bool,
    expected: &ForegroundSnapshot,
    generation: u64,
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    toggle: fn(),
) -> Box<dyn FnOnce() + Send> {
    let expected_focus = expected.focus_hwnd.0 as isize;
    let expected_fore = expected.fore.0 as isize;
    let expected_langid = expected.langid;
    let expected_tid = expected.tid;
    let expected_ime_focus = expected.ime_focus_hwnd.0 as isize;
    Box::new(move || {
        let Some(snap) = ForegroundSnapshot::capture() else { return; };
        let valid = |s: &ForegroundSnapshot| s.fore.0 as isize == expected_fore
            && s.focus_hwnd.0 as isize == expected_focus && s.langid == expected_langid
            && s.tid == expected_tid && s.ime_focus_hwnd.0 as isize == expected_ime_focus
            && crate::config::generation() == generation
            && enabled.load(std::sync::atomic::Ordering::SeqCst);
        if valid(&snap)
            && let Some(current) = crate::ime_detector::probe_lang(&snap)
            && toggle_needed(target_native, current)
            && ForegroundSnapshot::capture().is_some_and(|now| valid(&now))
        {
            toggle();
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
enum DirectChannel { Nova, WmFallback }

fn direct_channel(has_same_thread_host: bool) -> DirectChannel {
    if has_same_thread_host { DirectChannel::Nova } else { DirectChannel::WmFallback }
}

#[cfg(test)]
mod tests {
    use super::{
        direct_channel, nova_command, nova_mode_id, nova_reply, retry_after_fresh_readback,
        supports_chinese_layout, target_is_native, toggle_needed, AutoSwitcher, DirectChannel,
    };
    use crate::ime_detector::LangCode;
    use crate::win_ctx::ForegroundSnapshot;
    use windows::Win32::Foundation::HWND;

    fn snapshot(exe: &str, primary_lang: u16) -> ForegroundSnapshot {
        ForegroundSnapshot {
            fore: HWND::default(),
            tid: 0,
            exe: Some(exe.to_string()),
            elevated: false,
            focus_hwnd: HWND::default(),
            gui_info_ok: false,
            raw_focus_hwnd: HWND::default(),
            caret_hwnd: HWND::default(),
            active_hwnd: HWND::default(),
            ime_focus_hwnd: HWND::default(),
            langid: primary_lang,
            primary_lang,
        }
    }

    #[test]
    fn toggle_only_when_target_differs() {
        assert!(toggle_needed(true, LangCode::EN));
        assert!(!toggle_needed(true, LangCode::ZH));
        assert!(!toggle_needed(false, LangCode::EN));
        assert!(toggle_needed(false, LangCode::ZH));
    }

    #[test]
    fn nova_protocol_encodes_mode_ids_and_twelve_byte_command() {
        assert_eq!(nova_mode_id(true), 40014);
        assert_eq!(nova_mode_id(false), 40013);
        assert_eq!(nova_command(true), [0x0D, 0x80, 0, 0, 0x4E, 0x9C, 0, 0, 0, 0, 0, 0]);
        assert_eq!(nova_command(false), [0x0D, 0x80, 0, 0, 0x4D, 0x9C, 0, 0, 0, 0, 0, 0]);
        assert_eq!(nova_reply(&1u32.to_le_bytes()), 1);
        assert_eq!(nova_reply(&0u32.to_le_bytes()), 0);
    }

    #[test]
    fn nova_requires_same_thread_host_and_missing_host_uses_wm() {
        assert_eq!(direct_channel(true), DirectChannel::Nova);
        assert_eq!(direct_channel(false), DirectChannel::WmFallback);
    }

    #[test]
    fn matched_apps_use_the_opposite_state() {
        assert!(target_is_native(true, false));
        assert!(!target_is_native(true, true));
        assert!(!target_is_native(false, false));
        assert!(target_is_native(false, true));
    }

    #[test]
    fn auto_switch_ignores_non_chinese_layouts() {
        assert!(supports_chinese_layout(0x004));
        assert!(!supports_chinese_layout(0x009));
        assert!(!supports_chinese_layout(0x011));
        assert!(!supports_chinese_layout(0x012));
    }

    #[test]
    fn window_and_editable_entry_trigger_without_polling_override() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("chrome.exe", 0x004);
        let first = HWND(1usize as *mut _);
        let second = HWND(2usize as *mut _);
        app.fore = HWND(10usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, Some(first), 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, Some(first), 0).is_none());
        // 一次探测失败不应把同一输入框误当成新焦点。
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, Some(first), 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, Some(second), 0).is_some());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, Some(second), 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, Some(second), 0).is_some());
    }

    #[test]
    fn foreground_covers_late_hit_but_not_another_edit_control() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        app.focus_hwnd = HWND(1usize as *mut _);
        let first = Some(app.focus_hwnd);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        assert!(state.update(None, true, false, true, 1, None, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, first, 0).is_none());
        app.focus_hwnd = HWND(2usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
        let second = Some(app.focus_hwnd);
        assert!(state.update(Some(&app), true, false, true, 1, second, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, None, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, second, 0).is_none());
    }

    #[test]
    fn failed_decisions_retry_only_within_limit_and_same_focus() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("chrome.exe", 4);
        app.fore = HWND(10usize as *mut _);
        app.focus_hwnd = HWND(20usize as *mut _);
        for _ in 0..3 {
            assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
            state.failed(&app, 0);
        }
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        app.focus_hwnd = HWND(21usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
        app.focus_hwnd = HWND(20usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
    }

    #[test]
    fn activity_change_cancels_pending_retry_but_new_context_can_decide() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        app.fore = HWND(10usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 7).is_some());
        state.failed(&app, 7);
        assert!(state.update(Some(&app), true, false, true, 1, None, 8).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, None, 8).is_none());

        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 8).is_some());
    }

    #[test]
    fn successful_decision_does_not_override_manual_changes() {
        let mut state = AutoSwitcher::new();
        let app = snapshot("editor.exe", 4);
        let focus = Some(HWND(2usize as *mut _));
        assert!(state.update(Some(&app), true, false, true, 1, focus, 0).is_some());
        // The observed language can change manually; it is not a decision key.
        assert!(toggle_needed(true, LangCode::EN));
        assert!(state.update(Some(&app), true, false, true, 1, focus, 0).is_none());
        assert!(state.update(Some(&app), false, false, true, 1, focus, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, focus, 0).is_some());
    }

    #[test]
    fn only_fresh_mismatch_without_activity_allows_retry() {
        assert!(retry_after_fresh_readback(true, 7, 7));
        assert!(!retry_after_fresh_readback(true, 7, 8));
        assert!(!retry_after_fresh_readback(false, 7, 7));
    }

    #[test]
    fn successful_readback_and_attempt_limit_do_not_retry() {
        let mut state = AutoSwitcher::new();
        let app = snapshot("editor.exe", 4);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
        state.failed(&app, 0);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_none());
    }

    #[test]
    fn ime_focus_change_clears_retry_context() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        app.ime_focus_hwnd = HWND(9usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, None, 0).is_some());
        state.failed(&app, 0);
        assert!(state.update(Some(&app), true, false, true, 2, None, 0).is_some());
        assert!(state.update(Some(&app), false, false, true, 2, None, 0).is_none());
    }

    #[test]
    fn foreground_and_rule_changes_trigger_once() {
        let mut state = AutoSwitcher::new();
        let default_app = snapshot("default.exe", 0x004);
        let matched_app = snapshot("editor.exe", 0x004);
        let other_layout = snapshot("editor.exe", 0x011);

        assert_eq!(
            state
                .update(Some(&default_app), true, false, true, 1, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&default_app), true, false, true, 1, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, true, 1, None, 0)
                .map(|v| v.0),
            Some(false)
        );
        assert!(state
            .update(Some(&matched_app), true, true, true, 1, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert_eq!(
            state
                .update(Some(&other_layout), true, true, false, 2, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&matched_app), false, true, false, 2, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2, None, 0)
                .map(|v| v.0),
            Some(true)
        );
    }
}
