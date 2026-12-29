use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use log::{debug, log_enabled, Level, LevelFilter, Log, Metadata, Record};
use windows::Win32::System::SystemInformation::GetLocalTime;

fn parse_level(level: &str) -> LevelFilter {
    level.parse().unwrap_or(LevelFilter::Off)
}

fn open_log_file(log_dir: &Path) -> Option<File> {
    let path = log_dir.join("latest.log");
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 1 << 20 {
        let _ = fs::remove_file(&path);
    }
    OpenOptions::new().create(true).append(true).open(&path).ok()
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();

/// 初始化全局日志器：启动即向 `log` crate 注册单一 `FileLogger`；
/// 实际文件句柄延迟到首次输出日志且级别非 `Off` 时创建/追加（超过 1MB 删掉重写）。
pub fn init(level: &str, log_dir: &Path) {
    let logger = LOGGER.get_or_init(|| FileLogger {
        log_dir: log_dir.to_path_buf(),
        file: Mutex::new(None),
    });
    let _ = log::set_logger(logger);
    set_level(level);
}

/// 运行期热切换日志级别
pub fn set_level(level: &str) {
    log::set_max_level(parse_level(level));
}

/// 单步调用超过该时长（ms）即视为阻塞候选，写入 debug 日志用于定位卡顿
const SLOW_STEP_MS: u128 = 50;

/// 慢步诊断日志（无附加字段）：开关闭合时不产生任何跨模块开销
pub fn log_slow(label: &str, since: Instant) {
    log_slow_detail(label, since, String::new);
}

/// 慢步诊断日志：`detail` 惰性求值，仅在超时且 debug 级别开启时才构造字符串
pub fn log_slow_detail(label: &str, since: Instant, detail: impl FnOnce() -> String) {
    if !log_enabled!(Level::Debug) {
        return;
    }
    let ms = since.elapsed().as_millis();
    if ms < SLOW_STEP_MS {
        return;
    }
    let detail = detail();
    if detail.is_empty() {
        debug!("[caret-slow] {label} 耗时={ms}ms");
    } else {
        debug!("[caret-slow] {label} 耗时={ms}ms {detail}");
    }
}

/// 采样需显式启用，且只在 debug/trace 级别写入。
pub fn caret_profile_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("IME_CARET_PROFILE").is_some_and(|v| v == "1"))
        && log_enabled!(Level::Debug)
}

/// exe 仅取已有快照中的文件名，十六进制编码以保证日志字段可解析。
pub fn log_caret_profile(phase: &str, elapsed_us: u128, exe: &str, source: &str, hit: bool, state: &str, valid: bool) {
    use std::fmt::Write as _;
    let mut exe_hex = String::new();
    for byte in exe.as_bytes() {
        let _ = write!(exe_hex, "{byte:02x}");
    }
    debug!("[caret-profile] phase={phase} us={elapsed_us} exe_hex={exe_hex} source={source} hit={hit} state={state} valid={valid}");
}

/// 按调用点分别记录最近一条 debug 日志，避免不同探测点交替输出时去重失效。
#[track_caller]
pub fn dlog(msg: String) {
    if !log_enabled!(Level::Debug) {
        return;
    }
    type CallSite = (&'static str, u32, u32);
    static LAST: OnceLock<Mutex<HashMap<CallSite, String>>> = OnceLock::new();
    let caller = std::panic::Location::caller();
    let key = (caller.file(), caller.line(), caller.column());
    let mut previous = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if previous.get(&key) != Some(&msg) {
        debug!("{msg}");
        previous.insert(key, msg);
    }
}

struct FileLogger {
    log_dir: PathBuf,
    file: Mutex<Option<File>>,
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // 本地时间只到秒（日志不要日期和毫秒），走 Win32 不引新依赖
        let st = unsafe { GetLocalTime() };
        if let Ok(mut guard) = self.file.lock() {
            if guard.is_none() {
                *guard = open_log_file(&self.log_dir);
            }
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(
                    f,
                    "{:02}:{:02}:{:02} {:<5} {}",
                    st.wHour, st.wMinute, st.wSecond, record.level(), record.args()
                );
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.file.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = f.flush();
            }
        }
    }
}
