//! 按需显示调用方提供的只读 IME 诊断快照。

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};

use crate::overlay::IndicatorOverlay;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

pub fn toggle() {
    ENABLED.fetch_xor(true, Ordering::SeqCst);
}

/// 所有数据由调用方提供，必须属于同一次前台/焦点上下文。
pub struct DiagnosticSnapshot<'a> {
    pub foreground: HWND,
    pub focus: Option<HWND>,
    pub ime_hwnd: HWND,
    pub open: Option<usize>,
    pub conversion: Option<usize>,
    /// 有效光标的屏幕坐标和高度；无有效坐标时传 None。
    pub caret: Option<(i32, i32, i32)>,
    /// 简短的非输入文本诊断信息，例如 profile 或发送结果。
    pub detail: Option<&'a str>,
}

pub struct DiagnosticOverlay {
    overlay: IndicatorOverlay,
}

impl DiagnosticOverlay {
    /// 与其他 IndicatorOverlay 一样，创建前需初始化 GDI+。
    pub fn new() -> Self {
        Self { overlay: IndicatorOverlay::new("Diagnostics", 16.0, 0.0, 8.0) }
    }

    /// 上下文丢失时传 None；不发起 IME 查询。
    pub fn update(&mut self, snapshot: Option<&DiagnosticSnapshot<'_>>) {
        let Some(snapshot) = snapshot.filter(|s| {
            enabled() && !s.foreground.0.is_null() && unsafe { GetForegroundWindow() } == s.foreground
        }) else {
            self.hide();
            return;
        };

        let (x, y, height) = match snapshot.caret {
            Some(caret) => caret,
            None => {
                let mut rect = RECT::default();
                if unsafe { GetWindowRect(snapshot.foreground, &mut rect) }.is_err()
                    || rect.right <= rect.left || rect.bottom <= rect.top
                {
                    self.hide();
                    return;
                }
                (rect.left.saturating_add(8).min(rect.right - 1),
                 rect.top.saturating_add(8).min(rect.bottom - 1), 0)
            }
        };
        let text = format_snapshot(snapshot);
        self.overlay.update_text(&text, x, y, height, 0xff202020, 12, 8, 5, 95);
        self.overlay.set_visible(true);
    }

    pub fn hide(&mut self) {
        self.overlay.set_visible(false);
    }

    pub fn pump_messages(&self) {
        self.overlay.pump_messages();
    }
}

fn raw(value: Option<usize>) -> String {
    value.map_or_else(|| "未知/timeout".to_owned(), |v| format!("0x{v:X}"))
}

fn format_snapshot(s: &DiagnosticSnapshot<'_>) -> String {
    let focus = s.focus.filter(|hwnd| !hwnd.0.is_null())
        .map_or_else(|| "未知".to_owned(), |hwnd| format!("0x{:X}", hwnd.0 as usize));
    let ime = if s.ime_hwnd.0.is_null() {
        "未知".to_owned()
    } else {
        format!("0x{:X}", s.ime_hwnd.0 as usize)
    };
    let detail = s.detail.filter(|v| !v.is_empty()).map_or_else(String::new, |v| format!(" | {v}"));
    format!("前台:0x{:X} 焦点:{} IME:{} | open:{} conversion:{} | WM原始值仅为镜像，非Nova实际状态{}",
        s.foreground.0 as usize, focus, ime, raw(s.open), raw(s.conversion), detail)
}

#[cfg(test)]
mod tests {
    use super::raw;

    #[test]
    fn unknown_is_distinct_from_zero() {
        assert_eq!(raw(None), "未知/timeout");
        assert_eq!(raw(Some(0)), "0x0");
        assert_eq!(raw(Some(16)), "0x10");
    }
}
