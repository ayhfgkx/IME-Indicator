//! Nova 服务端命令适配器；调用方按用户的 Nova 使用配置选择，并验证前台上下文。
//! 本模块不查询当前 TSF profile，也不保证 session 0 对应当前焦点控件。
//!
//! session_id 为 0 时由服务端选择当前或上次会话；Nova 的 global_ascii 配置
//! 可能使更改影响所有会话。消息送达不代表会话存在或模式已改变。

use windows::core::w;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, WM_COMMAND};

use crate::win_ctx::{process_exe, send_message_timeout};

const TIMEOUT_MS: u32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NovaControlResult {
    /// 发送前任一上下文校验失败，sender 未调用。
    CancelledBeforeSend,
    /// 找不到服务窗口或无法验证其进程名；sender 未调用。
    UnavailableBeforeSend,
    /// 消息已送达，但不能确认目标会话或输入模式。
    DeliveredUnconfirmed,
    /// SendMessageTimeout 已返回，但调用后上下文 generation 已变化。
    ContextChangedAfterSend,
    /// 已尝试发送但无消息回执；超时后命令仍可能执行。
    TimedOutOrFailed,
}

/// 同步发送一次 Nova 模式命令，不保存调用方闭包或上下文。
/// `valid` 在查找后、发送前和发送后调用；发送前失败保证 sender 未调用。
pub fn set_native(native: bool, valid: impl Fn() -> bool) -> NovaControlResult {
    apply(native, valid, find_server, |hwnd, command| {
        send_message_timeout(hwnd, WM_COMMAND, command, 0, TIMEOUT_MS)
    })
}

fn find_server() -> Option<HWND> {
    unsafe {
        let hwnd = FindWindowW(w!("NovaIPCWindow_1.0"), None).ok()?;
        let mut pid = 0;
        if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 {
            return None;
        }
        process_exe(pid)
            .filter(|name| name.eq_ignore_ascii_case("novaserver.exe"))
            .map(|_| hwnd)
    }
}

fn apply<T>(
    native: bool,
    valid: impl Fn() -> bool,
    find: impl FnOnce() -> Option<T>,
    send: impl FnOnce(T, usize) -> Option<usize>,
) -> NovaControlResult {
    let command = if native { 40014 } else { 40013 };
    log::debug!("[nova] stage=find target={} session=0 command={} lparam=0", if native { "zh" } else { "en" }, command);
    let server = find();
    log::debug!("[nova] stage=find result=present:{}", server.is_some());
    if !valid() {
        log::debug!("[nova] stage=precheck cancelled sender_called=false");
        return NovaControlResult::CancelledBeforeSend;
    }
    let Some(server) = server else {
        log::debug!("[nova] stage=precheck unavailable sender_called=false");
        return NovaControlResult::UnavailableBeforeSend;
    };
    log::debug!("[nova] stage=precheck context_current=true sender_called=false");
    log::debug!("[nova] stage=pre-send checking server_present=true command={command} wparam={command} lparam=0");
    if !valid() {
        log::debug!("[nova] stage=pre-send cancelled sender_called=false");
        return NovaControlResult::CancelledBeforeSend;
    }
    log::debug!("[nova] stage=pre-send sender_called=true command={command} wparam={command} lparam=0");
    let result = send(server, command);
    log::debug!("[nova] stage=SendMessageTimeout result={result:?}");
    let current = valid();
    log::debug!("[nova] stage=postcheck context_current={current} send_returned={}", result.is_some());
    if result.is_some() && !current {
        NovaControlResult::ContextChangedAfterSend
    } else if result.is_some() {
        NovaControlResult::DeliveredUnconfirmed
    } else {
        NovaControlResult::TimedOutOrFailed
    }
}

#[cfg(test)]
mod tests {
    use super::{apply, NovaControlResult::*};
    use std::cell::Cell;

    #[test]
    fn maps_modes_with_zero_lparam_and_zero_lresult_is_success() {
        for (native, command) in [(true, 40014), (false, 40013)] {
            let result = apply(native, || true, || Some(()), |(), cmd| {
                assert_eq!(cmd, command);
                Some(0)
            });
            assert_eq!(result, DeliveredUnconfirmed);
        }
        assert_eq!(apply(true, || true, || Some(()), |(), command| {
            assert_eq!(command, 40014); None
        }), TimedOutOrFailed);
    }

    #[test]
    fn pre_send_cancellation_never_calls_sender() {
        let checks = Cell::new(0);
        let sent = Cell::new(false);
        let result = apply(true, || { checks.set(checks.get() + 1); checks.get() == 1 },
            || Some(()), |(), _| { sent.set(true); Some(1) });
        assert_eq!(result, CancelledBeforeSend);
        assert!(!sent.get());
    }

    #[test]
    fn classifies_post_send_context_change() {
        let checks = Cell::new(0);
        let result = apply(false, || { checks.set(checks.get() + 1); checks.get() < 3 },
            || Some(()), |(), command| { assert_eq!(command, 40013); Some(1) });
        assert_eq!(result, ContextChangedAfterSend);
    }

    #[test]
    fn unavailable_and_timeout_are_distinct() {
        assert_eq!(apply(true, || true, || None::<()>, |(), _| panic!()), UnavailableBeforeSend);
        assert_eq!(apply(true, || true, || Some(()), |(), _| None), TimedOutOrFailed);
    }
}
