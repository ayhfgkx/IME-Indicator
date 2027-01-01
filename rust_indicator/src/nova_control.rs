//! Bounded client for Nova's official named-pipe IPC.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const GET_ASCII_MODE: u32 = 0x8013;
const SET_ASCII_MODE: u32 = 0x8014;
const IO_TIMEOUT: Duration = Duration::from_millis(180);
const BUSY_WAIT_MS: u32 = 30;
const CANCEL_SETTLE_MS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NovaMode {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NovaIpcError {
    PipeUnavailable(u32),
    IoTimeout,
    IoError(u32),
    InvalidReply(u32),
}

pub fn get_ascii_mode(session_id: u32) -> Result<Option<NovaMode>, NovaIpcError> {
    decode_mode(transact(GET_ASCII_MODE, 0, session_id)?)
}

pub fn set_ascii_mode(
    session_id: u32,
    mode: NovaMode,
) -> Result<Option<NovaMode>, NovaIpcError> {
    let value = match mode {
        NovaMode::Chinese => 0,
        NovaMode::English => 1,
    };
    decode_mode(transact(SET_ASCII_MODE, value, session_id)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NovaOperation {
    Get,
    Set { target: NovaMode },
}

#[derive(Debug, Clone, Copy)]
pub struct NovaReply {
    pub id: u64,
    /// Window/layout generation captured when the request was submitted.
    pub generation: u64,
    /// Focus generation captured when the request was submitted.
    pub focus_generation: u64,
    pub operation: NovaOperation,
    pub result: Result<Option<NovaMode>, NovaIpcError>,
}

#[derive(Debug, Clone, Copy)]
struct NovaRequest {
    id: u64,
    generation: u64,
    focus_generation: u64,
    operation: NovaOperation,
}

/// Single-threaded, single-flight queue for bounded Nova pipe transactions.
pub struct AsyncNova {
    requests: SyncSender<NovaRequest>,
    replies: Receiver<NovaReply>,
}

impl AsyncNova {
    pub fn new() -> Self {
        let (request_tx, request_rx) = mpsc::sync_channel::<NovaRequest>(1);
        let (reply_tx, reply_rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let result = match request.operation {
                    NovaOperation::Get => get_ascii_mode(0),
                    NovaOperation::Set { target, .. } => set_ascii_mode(0, target),
                };
                if reply_tx.send(NovaReply {
                    id: request.id,
                    generation: request.generation,
                    focus_generation: request.focus_generation,
                    operation: request.operation,
                    result,
                }).is_err() {
                    break;
                }
            }
        });
        Self { requests: request_tx, replies: reply_rx }
    }

    pub fn submit(&self, id: u64, generation: u64, focus_generation: u64, operation: NovaOperation) -> bool {
        match self.requests.try_send(NovaRequest { id, generation, focus_generation, operation }) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }

    pub fn poll(&self) -> Option<NovaReply> {
        match self.replies.try_recv() {
            Ok(reply) => Some(reply),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }
}

fn decode_mode(reply: u32) -> Result<Option<NovaMode>, NovaIpcError> {
    match reply {
        0 => Ok(None),
        1 => Ok(Some(NovaMode::Chinese)),
        2 => Ok(Some(NovaMode::English)),
        value => Err(NovaIpcError::InvalidReply(value)),
    }
}

fn pipe_path() -> Result<Vec<u16>, NovaIpcError> {
    // Weasel GetPipeName() uses getUsername() between these exact components.
    let username = std::env::var_os("USERNAME").ok_or(NovaIpcError::PipeUnavailable(0))?;
    if username.is_empty() {
        return Err(NovaIpcError::PipeUnavailable(0));
    }
    let mut path: Vec<u16> = OsStr::new(&username).encode_wide().collect();
    if path.contains(&0) {
        return Err(NovaIpcError::PipeUnavailable(0));
    }
    let prefix: Vec<u16> = OsStr::new(r"\\.\pipe\").encode_wide().collect();
    let suffix: Vec<u16> = OsStr::new(r"\NovaNamedPipe").encode_wide().collect();
    let mut full = prefix;
    full.append(&mut path);
    full.extend(suffix);
    full.push(0);
    Ok(full)
}

fn transact(command: u32, wparam: u32, lparam: u32) -> Result<u32, NovaIpcError> {
    let path = pipe_path()?;
    let pipe = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            0x8000_0000 | 0x4000_0000,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            HANDLE::default(),
        )
    };
    let pipe = match pipe {
        Ok(handle) => handle,
        Err(error) => {
            let code = win32_code(&error);
            if code == 231 {
                let waited = unsafe { WaitNamedPipeW(PCWSTR(path.as_ptr()), BUSY_WAIT_MS) };
                if waited.0 == 0 {
                    return Err(NovaIpcError::PipeUnavailable(unsafe { GetLastError().0 }));
                }
                unsafe {
                    CreateFileW(
                        PCWSTR(path.as_ptr()),
                        0x8000_0000 | 0x4000_0000,
                        FILE_SHARE_MODE(0),
                        None,
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        HANDLE::default(),
                    )
                }
                .map_err(|e| NovaIpcError::PipeUnavailable(win32_code(&e)))?
            } else {
                return Err(NovaIpcError::PipeUnavailable(code));
            }
        }
    };
    let _pipe = Handle(pipe);
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut request = encode_packet(command, wparam, lparam);
    // Nova's PipeChannel::Transact replies with the configured Res type (DWORD),
    // not another PipeMessage. Reading 12 bytes here would wait for bytes that never arrive.
    let mut response = [0u8; 4];
    overlapped_exact(pipe, &mut request, true, deadline)?;
    overlapped_exact(pipe, &mut response, false, deadline)?;
    let reply = u32::from_le_bytes(response);
    Ok(reply)
}

fn overlapped_exact(
    pipe: HANDLE,
    bytes: &mut [u8],
    write: bool,
    deadline: Instant,
) -> Result<(), NovaIpcError> {
    let mut offset = 0;
    while offset < bytes.len() {
        if Instant::now() >= deadline {
            return Err(NovaIpcError::IoTimeout);
        }
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|error| NovaIpcError::IoError(win32_code(&error)))?;
        let mut operation = Box::new(PendingIo {
            overlapped: OVERLAPPED {
                hEvent: event,
                ..Default::default()
            },
            buffer: bytes[offset..].to_vec(),
        });
        let io_result = unsafe {
            if write {
                WriteFile(pipe, Some(operation.buffer.as_slice()), None, Some(&mut operation.overlapped))
            } else {
                ReadFile(pipe, Some(operation.buffer.as_mut_slice()), None, Some(&mut operation.overlapped))
            }
        };
        if io_result.is_err() {
            let code = unsafe { GetLastError().0 };
            if code != 997 {
                unsafe { CloseHandle(event) }.ok();
                return Err(NovaIpcError::IoError(code));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = remaining.as_millis().max(1).min(u32::MAX as u128) as u32;
        let wait = unsafe { WaitForSingleObject(event, wait_ms) };
        if wait == WAIT_TIMEOUT {
            unsafe { CancelIoEx(pipe, Some(&operation.overlapped)) };
            let settled = unsafe { WaitForSingleObject(event, CANCEL_SETTLE_MS) } == WAIT_OBJECT_0;
            if settled {
                unsafe { CloseHandle(event) }.ok();
            } else {
                // Keep the buffer and OVERLAPPED alive if cancellation completion is delayed.
                Box::leak(operation);
            }
            return Err(NovaIpcError::IoTimeout);
        }
        if wait != WAIT_OBJECT_0 {
            let code = unsafe { GetLastError().0 };
            unsafe { CancelIoEx(pipe, Some(&operation.overlapped)) };
            let settled = unsafe { WaitForSingleObject(event, CANCEL_SETTLE_MS) } == WAIT_OBJECT_0;
            if settled {
                unsafe { CloseHandle(event) }.ok();
            } else {
                Box::leak(operation);
            }
            return Err(NovaIpcError::IoError(code));
        }
        let mut transferred = 0;
        if let Err(error) = unsafe {
            GetOverlappedResult(pipe, &operation.overlapped, &mut transferred, false)
        } {
            unsafe { CloseHandle(event) }.ok();
            return Err(NovaIpcError::IoError(win32_code(&error)));
        }
        if transferred == 0 {
            unsafe { CloseHandle(event) }.ok();
            return Err(NovaIpcError::IoError(109));
        }
        if !write {
            bytes[offset..offset + transferred as usize]
                .copy_from_slice(&operation.buffer[..transferred as usize]);
        }
        offset += transferred as usize;
        unsafe { CloseHandle(event) }.ok();
    }
    Ok(())
}

struct PendingIo {
    overlapped: OVERLAPPED,
    buffer: Vec<u8>,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) }.ok();
    }
}

fn win32_code(error: &windows::core::Error) -> u32 {
    let hresult = error.code().0 as u32;
    if hresult & 0xffff_0000 == 0x8007_0000 {
        hresult & 0xffff
    } else {
        hresult
    }
}

fn encode_packet(command: u32, wparam: u32, lparam: u32) -> [u8; 12] {
    let mut packet = [0; 12];
    packet[0..4].copy_from_slice(&command.to_le_bytes());
    packet[4..8].copy_from_slice(&wparam.to_le_bytes());
    packet[8..12].copy_from_slice(&lparam.to_le_bytes());
    packet
}

#[cfg(test)]
mod tests {
    use super::{
        decode_mode, encode_packet, NovaIpcError, NovaMode, GET_ASCII_MODE, SET_ASCII_MODE,
    };

    #[test]
    fn command_ids_match_nova_protocol() {
        assert_eq!(GET_ASCII_MODE, 0x8013);
        assert_eq!(SET_ASCII_MODE, 0x8014);
    }

    #[test]
    fn encodes_official_commands_and_little_endian_fields() {
        assert_eq!(encode_packet(GET_ASCII_MODE, 0, 0x1234), [0x13, 0x80, 0, 0, 0, 0, 0, 0, 0x34, 0x12, 0, 0]);
        assert_eq!(encode_packet(SET_ASCII_MODE, 1, 7), [0x14, 0x80, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0]);
    }

    #[test]
    fn maps_reply_values() {
        assert_eq!(decode_mode(0), Ok(None));
        assert_eq!(decode_mode(1), Ok(Some(NovaMode::Chinese)));
        assert_eq!(decode_mode(2), Ok(Some(NovaMode::English)));
        assert_eq!(decode_mode(3), Err(NovaIpcError::InvalidReply(3)));
    }
}
