//! IME 自动切换状态机与切换方式下发。
//!
//! 自动状态按前台程序、输入布局和规则配置变化触发。IME 消息方式直接设置目标；
//! Shift / Ctrl+Space 是翻转操作，因此执行前必须重新探测真实状态。

use log::debug;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYBDINPUT, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_SHIFT, VK_SPACE,
};

use crate::ime_detector::LangCode;
use crate::win_ctx::{
    send_message_timeout, ForegroundSnapshot, IMC_GETCONVERSIONMODE, IMC_SETCONVERSIONMODE,
    IMC_SETOPENSTATUS, WM_IME_CONTROL,
};

const IME_SWITCH_TIMEOUT_MS: u32 = 600;
const CHINESE_PRIMARY_LANG: u16 = 0x004;

/// 每次前台程序、输入布局或规则配置变化时决策一次；同一程序内手动切换不会被轮询反复覆盖。
pub struct AutoSwitcher {
    last_key: Option<(String, u16, u64)>,
}

impl AutoSwitcher {
    pub const fn new() -> Self {
        Self { last_key: None }
    }

    pub fn update<'a>(
        &mut self,
        snap: Option<&'a ForegroundSnapshot>,
        enabled: bool,
        matched: bool,
        default_is_zh: bool,
        rule_generation: u64,
    ) -> Option<(bool, &'a ForegroundSnapshot)> {
        if !enabled {
            self.last_key = None;
            return None;
        }

        let Some(ctx) = snap else {
            // 锁屏或桌面切换时复位；回到应用后重新应用一次目标状态。
            self.last_key = None;
            return None;
        };

        let exe = ctx.exe.as_deref().unwrap_or("").to_lowercase();
        let key = (exe, ctx.primary_lang, rule_generation);
        if self.last_key.as_ref() == Some(&key) {
            return None;
        }
        self.last_key = Some(key);

        // 在中文布局上，true 表示中文原生态，false 表示英文。
        let target_native = target_is_native(default_is_zh, matched);
        Some((target_native, ctx))
    }
}

fn target_is_native(default_is_zh: bool, matched: bool) -> bool {
    // 命中名单后反转默认状态：中文默认 + 命中 => 英文，英文默认 + 命中 => 中文。
    default_is_zh ^ matched
}

/// 自动切换只改写中文输入布局；英文已是英文状态，日/韩等其他布局保持原样。
pub fn supports_chinese_layout(primary_lang: u16) -> bool {
    primary_lang == CHINESE_PRIMARY_LANG
}

fn ime_ctl(ime_wnd: HWND, imc: usize, value: usize) -> Option<usize> {
    send_message_timeout(ime_wnd, WM_IME_CONTROL, imc, value as isize, IME_SWITCH_TIMEOUT_MS)
}

/// 下发中文原生态或英文目标。新版微软拼音要求 `open=1` 与 `conv=NATIVE` 一起设置；
/// 英文态只压 `open=0`，避免依赖微信英文态下不可靠的 conversion mode 镜像。
pub fn apply_ime_message(ctx: &ForegroundSnapshot, native: bool) {
    let ime_wnd = ctx.default_ime_wnd();
    if ime_wnd.0.is_null() {
        return;
    }

    if native {
        if ime_ctl(ime_wnd, IMC_SETOPENSTATUS, 1).is_none() {
            return;
        }
        if let Some(conv) = ime_ctl(ime_wnd, IMC_GETCONVERSIONMODE, 0) {
            ime_ctl(ime_wnd, IMC_SETCONVERSIONMODE, (conv & !3) | 1);
        }
    } else {
        ime_ctl(ime_wnd, IMC_SETOPENSTATUS, 0);
    }
}

/// 按键翻转方式只在实测语言尚未达到目标时发送按键。
pub fn toggle_needed(target_native: bool, current: LangCode) -> bool {
    if target_native {
        current == LangCode::EN
    } else {
        current != LangCode::EN
    }
}

fn key_input(vk: VIRTUAL_KEY, keyup: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if keyup {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    }
}

fn send_keys(inputs: &[INPUT]) {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        // UIPI can silently block input sent to an elevated foreground application.
        debug!(
            "[ime_switcher] 按键注入仅 {sent}/{} 个事件，可能被 UIPI 拦截",
            inputs.len()
        );
    }
}

/// 模拟一次 Shift 按下+抬起，用于只响应 Shift 翻转的输入法。
pub fn simulate_shift() {
    send_keys(&[key_input(VK_SHIFT, false), key_input(VK_SHIFT, true)]);
}

/// 模拟一次 Ctrl+空格按下+抬起，用于只响应该组合键翻转的输入法。
pub fn simulate_ctrl_space() {
    send_keys(&[
        key_input(VK_CONTROL, false),
        key_input(VK_SPACE, false),
        key_input(VK_SPACE, true),
        key_input(VK_CONTROL, true),
    ]);
}

/// 构造左键松开后执行的翻转任务。松开时重新确认前台焦点并探测语言，
/// 避免鼠标点击换焦时把 Shift/Ctrl+Click 发给应用，或在排队期间翻错方向。
pub fn make_toggle_task(
    target_native: bool,
    expected_focus: HWND,
    toggle: fn(),
) -> Box<dyn FnOnce() + Send> {
    let expected_focus = expected_focus.0 as isize;
    Box::new(move || {
        let Some(snap) = ForegroundSnapshot::capture() else {
            return;
        };
        if snap.focus_hwnd.0 as isize != expected_focus {
            return;
        }
        if let Some(current) = crate::ime_detector::probe_lang(&snap)
            && toggle_needed(target_native, current)
        {
            toggle();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        supports_chinese_layout, target_is_native, toggle_needed, AutoSwitcher,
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
    fn foreground_and_rule_changes_trigger_once() {
        let mut state = AutoSwitcher::new();
        let default_app = snapshot("default.exe", 0x004);
        let matched_app = snapshot("editor.exe", 0x004);
        let other_layout = snapshot("editor.exe", 0x011);

        assert_eq!(
            state
                .update(Some(&default_app), true, false, true, 1)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&default_app), true, false, true, 1)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, true, 1)
                .map(|v| v.0),
            Some(false)
        );
        assert!(state
            .update(Some(&matched_app), true, true, true, 1)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2)
                .map(|v| v.0),
            Some(true)
        );
        assert_eq!(
            state
                .update(Some(&other_layout), true, true, false, 2)
                .map(|v| v.0),
            Some(true)
        );
        assert!(state
            .update(Some(&matched_app), false, true, false, 2)
            .is_none());
        assert_eq!(
            state
                .update(Some(&matched_app), true, true, false, 2)
                .map(|v| v.0),
            Some(true)
        );
    }
}
