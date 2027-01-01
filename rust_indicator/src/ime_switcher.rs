//! IME 自动切换状态机与切换方式下发。
//!
//! 自动状态按前台程序、输入布局和规则配置变化触发。IME 消息方式直接设置目标；
//! Shift / Ctrl+Space 是翻转操作，因此执行前必须重新探测真实状态。

#[path = "nova_control.rs"]
pub(crate) mod nova_control;
use log::debug;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, KEYBD_EVENT_FLAGS, KEYBDINPUT, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_SHIFT, VK_SPACE,
};
use crate::ime_detector::LangCode;
use crate::win_ctx::ForegroundSnapshot;

const CHINESE_PRIMARY_LANG: u16 = 0x004;

/// 每次前台程序、输入布局或规则配置变化时只决策一次。
pub struct AutoSwitcher {
    last_key: Option<(String, usize, u32, u16, u64)>,
    covered_focus: bool,
}

impl AutoSwitcher {
    pub const fn new() -> Self { Self { last_key: None, covered_focus: false } }

    pub fn update<'a>(&mut self, snap: Option<&'a ForegroundSnapshot>, enabled: bool, matched: bool, default_is_zh: bool, rule_generation: u64, _focus_generation: u64, editable_focus: Option<HWND>, _activity_generation: u64) -> Option<(bool, &'a ForegroundSnapshot)> {
        if !enabled { *self = Self::new(); return None; }
        let ctx = snap?;
        let exe = ctx.exe.as_ref()?.to_lowercase();
        let key = (exe, ctx.fore.0 as usize, ctx.tid, ctx.langid, rule_generation);
        let entered = editable_focus.is_some() && !self.covered_focus;
        let changed = self.last_key.as_ref() != Some(&key);
        self.last_key = Some(key);
        if changed {
            self.covered_focus = editable_focus.is_some() || ctx.focus_hwnd != HWND::default();
        } else {
            self.covered_focus |= editable_focus.is_some();
        }
        if !changed && !entered { return None; }
        debug!("[ime_switcher] 决策 前台=0x{:x} 可编辑焦点={editable_focus:?} 前台或规则变化={changed} 初次进入编辑焦点={entered}", ctx.fore.0 as usize);
        Some((target_is_native(default_is_zh, matched), ctx))
    }

    /// 保留调用点兼容；失败不触发自动重发。
    pub fn failed(&mut self, _ctx: &ForegroundSnapshot, _baseline_generation: u64) {}
}

fn target_is_native(default_is_zh: bool, matched: bool) -> bool { default_is_zh ^ matched }

pub fn supports_chinese_layout(primary_lang: u16) -> bool { primary_lang == CHINESE_PRIMARY_LANG }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome { NovaDeliveredUnconfirmed, UnavailableBeforeSend, CancelledBeforeSend, DeliveryUnknown }

fn nova_outcome(result: nova_control::NovaControlResult) -> SwitchOutcome {
    use nova_control::NovaControlResult::*;
    match result {
        DeliveredUnconfirmed => SwitchOutcome::NovaDeliveredUnconfirmed,
        CancelledBeforeSend => SwitchOutcome::CancelledBeforeSend,
        UnavailableBeforeSend => SwitchOutcome::UnavailableBeforeSend,
        ContextChangedAfterSend | TimedOutOrFailed => SwitchOutcome::DeliveryUnknown,
    }
}

fn dispatch_if_valid(valid: impl FnOnce() -> bool, send: impl FnOnce() -> SwitchOutcome) -> SwitchOutcome {
    if valid() { send() } else { SwitchOutcome::CancelledBeforeSend }
}

/// `ime` 按用户配置假设当前输入法为 Nova；这里不查询活动 TSF profile。
pub fn current_keyboard_layout(tid: u32) -> usize {
    unsafe { GetKeyboardLayout(tid) }.0 as usize
}

/// 自动切换按顶层窗口决策；子控件焦点变化不改变这个目标身份。
pub fn same_foreground_context(expected: &ForegroundSnapshot, current: &ForegroundSnapshot) -> bool {
    expected.fore == current.fore
        && expected.tid == current.tid
        && expected.exe == current.exe
        && expected.langid == current.langid
        && expected.primary_lang == current.primary_lang
        && expected.elevated == current.elevated
}

pub fn apply_ime_message(ctx: &ForegroundSnapshot, native: bool, generation: u64, enabled: &std::sync::atomic::AtomicBool, expected_hkl: usize) -> SwitchOutcome {
    let hkl = current_keyboard_layout(ctx.tid);
    if hkl == 0 || hkl != expected_hkl {
        debug!("[nova] stage=precheck reason=invalid-or-changed-hkl sender_called=false");
        return SwitchOutcome::CancelledBeforeSend;
    }
    // Same top-level app focus may move between child edit controls while the 80ms request waits.
    // Preserve the app-level decision and cancel only when its foreground identity/layout changes.
    let valid = || crate::config::generation() == generation
        && enabled.load(std::sync::atomic::Ordering::SeqCst)
        && ForegroundSnapshot::capture().is_some_and(|current| same_foreground_context(ctx, &current))
        && unsafe { GetKeyboardLayout(ctx.tid) }.0 as usize == hkl;
    if !valid() {
        debug!("[nova] stage=precheck context_current=false sender_called=false");
        return SwitchOutcome::CancelledBeforeSend;
    }
    let result = nova_control::set_native(native, &valid);
    let outcome = nova_outcome(result);
    debug!("[ime_switcher] Nova WM_COMMAND target={} outcome={outcome:?}（已送达未确认；超时或上下文变化为状态未知）", if native { "zh" } else { "en" });
    outcome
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
    let expected_fore = expected.fore.0 as isize;
    let expected_tid = expected.tid;
    let expected_exe = expected.exe.clone();
    let expected_langid = expected.langid;
    let expected_primary_lang = expected.primary_lang;
    let expected_elevated = expected.elevated;
    let expected_hkl = current_keyboard_layout(expected.tid);
    Box::new(move || {
        let Some(snap) = ForegroundSnapshot::capture() else { return; };
        // Switch rules are per app/window: after mouse release, probe the live child control in that same top-level.
        // Capture scalar identity fields so this delayed task remains Send (HWND contains a raw pointer).
        let valid = |s: &ForegroundSnapshot| expected_hkl != 0
            && s.fore.0 as isize == expected_fore
            && s.tid == expected_tid
            && s.exe == expected_exe
            && s.langid == expected_langid
            && s.primary_lang == expected_primary_lang
            && s.elevated == expected_elevated
            && current_keyboard_layout(s.tid) == expected_hkl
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

#[cfg(test)]
mod tests {
    use super::{same_foreground_context, supports_chinese_layout, target_is_native, toggle_needed, AutoSwitcher};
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
    fn nova_pending_context_ignores_child_focus_but_tracks_top_window() {
        let mut expected = snapshot("qq.exe", 0x004);
        expected.fore = HWND(10usize as *mut _);
        expected.tid = 11;
        let mut current = expected.clone();
        current.focus_hwnd = HWND(21usize as *mut _);
        current.ime_focus_hwnd = HWND(22usize as *mut _);
        current.caret_hwnd = HWND(23usize as *mut _);
        assert!(same_foreground_context(&expected, &current));
        current.fore = HWND(12usize as *mut _);
        assert!(!same_foreground_context(&expected, &current));
    }

    #[test]
    fn nova_results_are_unconfirmed_or_unknown_and_never_fallback() {
        use super::{nova_outcome, nova_control::NovaControlResult as Result, SwitchOutcome};
        assert_eq!(nova_outcome(Result::DeliveredUnconfirmed), SwitchOutcome::NovaDeliveredUnconfirmed);
        assert_eq!(nova_outcome(Result::TimedOutOrFailed), SwitchOutcome::DeliveryUnknown);
        assert_eq!(nova_outcome(Result::CancelledBeforeSend), SwitchOutcome::CancelledBeforeSend);
        assert_eq!(nova_outcome(Result::UnavailableBeforeSend), SwitchOutcome::UnavailableBeforeSend);
        assert_eq!(nova_outcome(Result::ContextChangedAfterSend), SwitchOutcome::DeliveryUnknown);
    }

    #[test]
    fn stale_activity_prevents_send_and_sender_runs_once() {
        use super::{dispatch_if_valid, SwitchOutcome};
        use std::cell::Cell;
        let calls = Cell::new(0);
        assert_eq!(dispatch_if_valid(|| false, || { calls.set(calls.get() + 1); SwitchOutcome::NovaDeliveredUnconfirmed }), SwitchOutcome::CancelledBeforeSend);
        assert_eq!(calls.get(), 0);
        assert_eq!(dispatch_if_valid(|| true, || { calls.set(calls.get() + 1); SwitchOutcome::NovaDeliveredUnconfirmed }), SwitchOutcome::NovaDeliveredUnconfirmed);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn toggle_only_when_target_differs() {
        assert!(toggle_needed(true, LangCode::EN));
        assert!(!toggle_needed(true, LangCode::ZH));
        assert!(!toggle_needed(false, LangCode::EN));
        assert!(toggle_needed(false, LangCode::ZH));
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
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(first), 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(first), 0).is_none());
        // 一次探测失败不应把同一输入框误当成新焦点。
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(first), 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(second), 0).is_none());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(second), 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, 0, Some(second), 0).is_some());
    }

    #[test]
    fn foreground_covers_late_hit_but_not_another_edit_control() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        app.focus_hwnd = HWND(1usize as *mut _);
        let first = Some(app.focus_hwnd);
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_some());
        assert!(state.update(None, true, false, true, 1, 0, None, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, first, 0).is_none());
        app.focus_hwnd = HWND(2usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_none());
        let second = Some(app.focus_hwnd);
        assert!(state.update(Some(&app), true, false, true, 1, 0, second, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 2, 0, None, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, 0, second, 0).is_none());
    }

    #[test]
    fn focus_generation_does_not_repeat_decision_but_foreground_change_does() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        app.fore = HWND(10usize as *mut _);
        app.focus_hwnd = HWND(20usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 10, None, 0).is_some());
        app.ime_focus_hwnd = HWND(22usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 11, Some(HWND(21usize as *mut _)), 0).is_none());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 12, Some(HWND(22usize as *mut _)), 0).is_some());
    }

    #[test]
    fn successful_decision_does_not_override_manual_changes() {
        let mut state = AutoSwitcher::new();
        let app = snapshot("editor.exe", 4);
        let focus = Some(HWND(2usize as *mut _));
        assert!(state.update(Some(&app), true, false, true, 1, 0, focus, 0).is_some());
        // The observed language can change manually; it is not a decision key.
        assert!(toggle_needed(true, LangCode::EN));
        assert!(state.update(Some(&app), true, false, true, 1, 0, focus, 0).is_none());
        assert!(state.update(Some(&app), false, false, true, 1, 0, focus, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, focus, 0).is_some());
    }

    #[test]
    fn foreground_and_rule_changes_trigger_once() {
        let mut state = AutoSwitcher::new();
        let default_app = snapshot("default.exe", 0x004);
        let matched_app = snapshot("editor.exe", 0x004);
        let other_layout = snapshot("editor.exe", 0x011);

        assert_eq!(
            state
                .update(Some(&default_app), true, false, true, 1, 0, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&default_app), true, false, true, 1, 0, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, true, 1, 0, None, 0)
                .map(|v| v.0),
            Some(false)
        );
        assert!(state
            .update(Some(&matched_app), true, true, true, 1, 0, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2, 0, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert_eq!(
            state
                .update(Some(&other_layout), true, true, false, 2, 0, None, 0)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&matched_app), false, true, false, 2, 0, None, 0)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2, 0, None, 0)
                .map(|v| v.0),
            Some(true)
        );
    }
}
