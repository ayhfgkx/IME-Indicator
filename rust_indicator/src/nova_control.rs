//! Nova 服务端命令适配器；调用方按用户的 Nova 使用配置选择，并验证前台上下文。
//! 本模块不查询当前 TSF profile，也不保证 session 0 对应当前焦点控件。
//!
//! session_id 为 0 时由服务端选择当前或上次会话；Nova 的 global_ascii 配置
//! 可能使更改影响所有会话。消息送达不代表会话存在或模式已改变。

use windows::core::w;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, WM_COMMAND,
};

use crate::win_ctx::{process_exe, send_message_timeout};

const TIMEOUT_MS: u32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NovaControlResult {
    /// 上下文失效；若发送后失效，命令仍可能已生效。
    Cancelled,
    /// 找不到服务窗口或无法验证其进程名。
    Unavailable,
    /// 消息已送达，但不能确认目标会话或输入模式。
    DeliveredUnconfirmed,
    /// 发送超时或失败；超时后命令仍可能执行。
    TimedOutOrFailed,
}

/// 同步发送一次 Nova 模式命令，不保存调用方闭包或上下文。
///
/// `native=true` 请求中文，`false` 请求英文。`valid` 必须检查调用方的
/// 前台焦点、输入法及用户操作等约束，在窗口查找后、发送前和发送后调用。
/// 即使返回 `Cancelled` 或 `TimedOutOrFailed`，发送后的效果也可能未知。
pub fn set_native(native: bool, session_id: u32, valid: impl Fn() -> bool) -> NovaControlResult {
    apply(
        native,
        session_id,
        valid,
        find_server,
        |hwnd, command, session| {
            send_message_timeout(hwnd, WM_COMMAND, command, session as isize, TIMEOUT_MS)
        },
    )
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
    session_id: u32,
    valid: impl Fn() -> bool,
    find: impl FnOnce() -> Option<T>,
    send: impl FnOnce(T, usize, u32) -> Option<usize>,
) -> NovaControlResult {
    let server = find();
    if !valid() {
        return NovaControlResult::Cancelled;
    }
    let Some(server) = server else {
        return NovaControlResult::Unavailable;
    };
    if !valid() {
        return NovaControlResult::Cancelled;
    }
    let result = send(server, if native { 40014 } else { 40013 }, session_id);
    if !valid() {
        return NovaControlResult::Cancelled;
    }
    if result.is_some() {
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
    fn maps_modes_and_preserves_session_and_zero_result() {
        for (native, command) in [(true, 40014), (false, 40013)] {
            let result = apply(native, 42, || true, || Some(()), |(), cmd, session| {
                assert_eq!((cmd, session), (command, 42));
                Some(0)
            });
            assert_eq!(result, DeliveredUnconfirmed);
        }
        assert_eq!(apply(true, 0, || true, || Some(()), |(), _, session| {
            assert_eq!(session, 0);
            None
        }), TimedOutOrFailed);
    }

    #[test]
    fn sends_only_with_server_and_valid_context() {
        let calls = Cell::new(0);
        let sent = Cell::new(false);
        for invalid_at in [1, 2, 3] {
            calls.set(0);
            sent.set(false);
            let result = apply(
                true,
                0,
                || {
                    calls.set(calls.get() + 1);
                    calls.get() != invalid_at
                },
                || Some(()),
                |(), _, _| {
                    sent.set(true);
                    Some(0)
                },
            );
            assert_eq!(result, Cancelled);
            assert_eq!(sent.get(), invalid_at == 3);
        }
        assert_eq!(apply(true, 0, || true, || None::<()>, |(), _, _| {
            panic!("unavailable server must not receive a command")
        }), Unavailable);
        assert_eq!(apply(true, 0, || false, || None::<()>, |(), _, _| {
            panic!("cancelled request must not send")
        }), Cancelled);
    }
}
