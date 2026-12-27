//! Small shared helpers: QPC clock, logging, paths, wide strings.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::PCWSTR;

pub fn qpc_now() -> i64 {
    let mut v = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut v);
    }
    v
}

pub fn qpc_freq() -> i64 {
    static F: OnceLock<i64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

/// 100 ns units (as used by WinRT SystemRelativeTime and WASAPI QPC positions) to QPC ticks.
pub fn hns_to_qpc(hns: i64) -> i64 {
    ((hns as i128) * (qpc_freq() as i128) / 10_000_000) as i64
}

pub fn qpc_to_secs(q: i64) -> f64 {
    q as f64 / qpc_freq() as f64
}

pub fn secs_to_qpc(s: f64) -> i64 {
    (s * qpc_freq() as f64) as i64
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Keeps a NUL-terminated UTF-16 copy alive for the duration of a call.
pub struct WStr(pub Vec<u16>);
impl WStr {
    pub fn new(s: &str) -> Self {
        WStr(wide(s))
    }
    pub fn pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

pub fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join("InstantReplay");
    let _ = std::fs::create_dir_all(&d);
    d
}

static LOG: OnceLock<Mutex<Option<File>>> = OnceLock::new();

/// Starts the log `<name>.log`, keeping the previous one as `<name>.prev.log`.
pub fn init_log(name: &str) {
    let dir = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.log"));
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 0 {
            let _ = std::fs::rename(&path, dir.join(format!("{name}.prev.log")));
        }
    }
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .ok();
    let _ = LOG.set(Mutex::new(f));
    // A windowed app has no console: without this a crash leaves no trace.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        log_line(&format!(
            "PANIC in thread {}: {info}",
            thread.name().unwrap_or("?")
        ));
    }));
}

pub fn log_line(msg: &str) {
    let t = qpc_to_secs(qpc_now());
    let line = format!("[{t:12.3}] {msg}\n");
    if let Some(m) = LOG.get() {
        if let Ok(mut g) = m.lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
        }
    }
    #[cfg(debug_assertions)]
    eprint!("{line}");
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::util::log_line(&format!($($arg)*)) };
}

/// "1:05", "12:00", "1:02:03"
pub fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Compact human form for the duration selector: "15s", "1m 30s", "5m", "1h 2m".
pub fn fmt_short(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        let (m, r) = (s / 60, s % 60);
        if r == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {r}s")
        }
    } else {
        let (h, m) = (s / 3600, (s / 60) % 60);
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    }
}

pub fn fmt_bytes(b: u64) -> String {
    let gb = b as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", b as f64 / (1024.0 * 1024.0))
    }
}

/// Developer test mode (IR_TEST=1): no autostart entry, overlay visible to screenshots, injected input accepted.
pub fn test_mode() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("IR_TEST").map(|v| v == "1").unwrap_or(false))
}
