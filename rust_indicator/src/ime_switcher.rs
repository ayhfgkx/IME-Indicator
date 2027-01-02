//! IME 自动切换状态机与切换方式下发。
//!
//! 自动状态按前台程序、输入布局和规则配置变化触发；generic IME 与 Nova session IPC
//! 使用同一决策状态机，并分别报告发送与真实回读结果。

#[path = "nova_control.rs"]
pub(crate) mod nova_control;
use log::debug;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, VK_CAPITAL,
};
use crate::win_ctx::{send_message_timeout, IMC_SETCONVERSIONMODE, IMC_SETOPENSTATUS, IME_CMODE_NATIVE, WM_IME_CONTROL};
use crate::win_ctx::ForegroundSnapshot;

const CHINESE_PRIMARY_LANG: u16 = 0x004;

/// 每次前台程序、输入布局或规则配置变化时只决策一次。
/// 编辑控件焦点、caret 探测和键盘快捷键不触发 SET。
pub struct AutoSwitcher {
    last_key: Option<(String, usize, u16, u64)>,
}

impl AutoSwitcher {
    pub const fn new() -> Self { Self { last_key: None } }

    pub fn update<'a>(&mut self, snap: Option<&'a ForegroundSnapshot>, enabled: bool, matched: bool, default_is_zh: bool, rule_generation: u64, _focus_generation: u64, _editable_focus: Option<HWND>, _activity_generation: u64) -> Option<(bool, &'a ForegroundSnapshot)> {
        if !enabled { *self = Self::new(); return None; }
        let ctx = snap?;
        if !supports_chinese_layout(ctx.primary_lang) {
            *self = Self::new();
            return None;
        }
        let key = switch_key(ctx, current_keyboard_layout(ctx.tid), rule_generation)?;
        let changed = self.last_key.as_ref() != Some(&key);
        self.last_key = Some(key);
        if !changed { return None; }
        debug!("[ime_switcher] 决策 前台=0x{:x} 前台/布局/规则变化=true", ctx.fore.0 as usize);
        Some((target_is_native(default_is_zh, matched), ctx))
    }

    /// 保留调用点兼容；失败不触发自动重发。
    pub fn failed(&mut self, _ctx: &ForegroundSnapshot, _baseline_generation: u64) {}
}

fn target_is_native(default_is_zh: bool, matched: bool) -> bool { default_is_zh ^ matched }

fn switch_key(ctx: &ForegroundSnapshot, hkl: usize, rule_generation: u64) -> Option<(String, usize, u16, u64)> {
    Some((ctx.exe.as_ref()?.to_lowercase(), hkl, ctx.langid, rule_generation))
}

pub fn supports_chinese_layout(primary_lang: u16) -> bool { primary_lang == CHINESE_PRIMARY_LANG }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome { GenericSent, CapsLockStillOn, UnavailableBeforeSend, CancelledBeforeSend, DeliveryUnknown }

/// Return the foreground thread's input layout for pending-switch validation.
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

/// Nova mode is per executable; another top-level window or thread in that app keeps the same target.
pub fn same_app_context(expected: &ForegroundSnapshot, current: &ForegroundSnapshot) -> bool {
    expected.exe.as_deref().zip(current.exe.as_deref()).is_some_and(|(left, right)| {
        left.eq_ignore_ascii_case(right)
            && expected.langid == current.langid
            && expected.primary_lang == current.primary_lang
    })
}

/// Turn Caps Lock off before an automatic Chinese/English switch. No other key is injected.
pub fn ensure_caps_lock_off() -> bool {
    if !crate::win_ctx::caps_lock_on() {
        return true;
    }
    let key = |keyup| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_CAPITAL,
                dwFlags: if keyup { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                ..Default::default()
            },
        },
    };
    let inputs = [key(false), key(true)];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 1 {
        // Release a partially accepted synthetic key-down so we do not leave Caps held.
        let release = [key(true)];
        unsafe { SendInput(&release, std::mem::size_of::<INPUT>() as i32) };
    }
    if sent != inputs.len() as u32 {
        log::error!("[ime_switcher] Caps Lock key event was only partially accepted; mode SET cancelled");
        return false;
    }
    let confirmed = confirm_caps_lock_off(crate::win_ctx::caps_lock_on, || {
        std::thread::sleep(std::time::Duration::from_millis(10));
    });
    if !confirmed {
        log::error!("[ime_switcher] Caps Lock remained on after 200ms confirmation; mode SET cancelled");
    }
    confirmed
}

fn confirm_caps_lock_off(mut is_on: impl FnMut() -> bool, mut wait: impl FnMut()) -> bool {
    for attempt in 0..20 {
        if !is_on() {
            return true;
        }
        if attempt < 19 {
            wait();
        }
    }
    false
}

/// Return the native conversion mode while preserving unrelated IME bits.
fn native_conversion_mode(current: usize) -> usize { current | IME_CMODE_NATIVE as usize }

/// Generic upstream IME path. English only closes the IME; Chinese opens it and
/// sets only IME_CMODE_NATIVE, preserving every other conversion-mode bit.
pub fn apply_generic_ime(ctx: &ForegroundSnapshot, native: bool) -> SwitchOutcome {
    let ime = ctx.default_ime_wnd();
    if ime == HWND::default() { return SwitchOutcome::UnavailableBeforeSend; }
    let opened = send_message_timeout(ime, WM_IME_CONTROL, IMC_SETOPENSTATUS, if native { 1 } else { 0 }, 80);
    if opened.is_none() { return SwitchOutcome::DeliveryUnknown; }
    if native {
        let Some(mode) = send_message_timeout(ime, WM_IME_CONTROL, crate::win_ctx::IMC_GETCONVERSIONMODE, 0, 80) else {
            return SwitchOutcome::DeliveryUnknown;
        };
        let target = native_conversion_mode(mode);
        if send_message_timeout(ime, WM_IME_CONTROL, IMC_SETCONVERSIONMODE, target as isize, 80).is_none() {
            return SwitchOutcome::DeliveryUnknown;
        }
    }
    SwitchOutcome::GenericSent
}

#[cfg(test)]
mod tests {
    use super::{confirm_caps_lock_off, native_conversion_mode, same_app_context, same_foreground_context, supports_chinese_layout, switch_key, target_is_native, AutoSwitcher};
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
    fn caps_lock_confirmation_waits_boundedly_without_sending_another_toggle() {
        let mut reads = 0;
        let mut waits = 0;
        assert!(confirm_caps_lock_off(|| {
            reads += 1;
            reads < 4
        }, || waits += 1));
        assert_eq!(reads, 4);
        assert_eq!(waits, 3);

        reads = 0;
        waits = 0;
        assert!(!confirm_caps_lock_off(|| {
            reads += 1;
            true
        }, || waits += 1));
        assert_eq!(reads, 20);
        assert_eq!(waits, 19);
    }

    #[test]
    fn native_mode_sets_only_native_bit() {
        assert_eq!(native_conversion_mode(0b1010), 0b1011);
        assert_eq!(native_conversion_mode(0b1111), 0b1111);
    }

    #[test]
    fn generic_context_ignores_child_focus_but_tracks_top_window() {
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
    fn nova_context_is_scoped_to_exe_and_input_language() {
        let mut expected = snapshot("Alma.exe", 0x004);
        expected.fore = HWND(10usize as *mut _);
        expected.tid = 11;
        let mut current = snapshot("alma.EXE", 0x004);
        current.fore = HWND(12usize as *mut _);
        current.tid = 13;
        assert!(same_app_context(&expected, &current));
        current.exe = Some("editor.exe".into());
        assert!(!same_app_context(&expected, &current));
        current.exe = Some("alma.exe".into());
        current.langid = 0x0804;
        assert!(!same_app_context(&expected, &current));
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
    fn switch_key_distinguishes_hkls_with_the_same_language_id() {
        let app = snapshot("editor.exe", 0x004);
        let first = switch_key(&app, 0x0000_0404, 1).unwrap();
        let second = switch_key(&app, 0x0000_0804, 1).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn same_exe_windows_do_not_repeat_decisions_but_new_exes_do() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("chrome.exe", 0x004);
        let first = HWND(1usize as *mut _);
        let second = HWND(2usize as *mut _);
        app.fore = HWND(10usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(first), 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(first), 0).is_none());
        // A missed caret sample and a different input control stay within the same exe.
        assert!(state.update(Some(&app), true, false, true, 1, 0, None, 0).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(second), 0).is_none());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(second), 0).is_none());
        app.exe = Some("editor.exe".into());
        assert!(state.update(Some(&app), true, false, true, 1, 0, Some(second), 0).is_some());
        assert!(state.update(Some(&app), true, false, true, 2, 0, Some(second), 0).is_some());
    }

    #[test]
    fn editable_focus_changes_never_repeat_switches() {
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
    fn focus_and_window_changes_in_same_exe_do_not_repeat_decision() {
        let mut state = AutoSwitcher::new();
        let mut app = snapshot("editor.exe", 4);
        app.fore = HWND(10usize as *mut _);
        app.focus_hwnd = HWND(20usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 10, None, 0).is_some());
        app.ime_focus_hwnd = HWND(22usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 11, Some(HWND(21usize as *mut _)), 0).is_none());
        app.fore = HWND(11usize as *mut _);
        assert!(state.update(Some(&app), true, false, true, 1, 12, Some(HWND(22usize as *mut _)), 0).is_none());
        app.exe = Some("other.exe".into());
        assert!(state.update(Some(&app), true, false, true, 1, 13, Some(HWND(22usize as *mut _)), 0).is_some());
    }

    #[test]
    fn keyboard_activity_and_focus_generation_never_trigger_set() {
        let mut state = AutoSwitcher::new();
        let app = snapshot("editor.exe", 0x004);
        assert!(state.update(Some(&app), true, false, true, 1, 10, None, 1).is_some());
        assert!(state.update(Some(&app), true, false, true, 1, 11, None, 2).is_none());
        assert!(state.update(Some(&app), true, false, true, 1, 12, Some(HWND(99usize as *mut _)), 999).is_none());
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
        assert!(state
            .update(Some(&other_layout), true, true, false, 2, 0, None, 0)
            .is_none());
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
