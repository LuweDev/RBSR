//! Game detection: a fullscreen foreground window whose process uses the GPU.

use std::collections::HashSet;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::util::{from_wide, wide};

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: HWND,
    pub pid: u32,
    pub exe_path: String,
    pub exe: String,
    pub title: String,
    pub covers_monitor: bool,
}
unsafe impl Send for WindowInfo {}

const SHELL: &[&str] = &[
    "explorer.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "lockapp.exe",
    "rbsr.exe",
    "systemsettings.exe",
    "taskmgr.exe",
    "dwm.exe",
    "windowsterminal.exe",
    "openconsole.exe",
    "conhost.exe",
    "msedge.exe",
    "chrome.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "librewolf.exe",
    "zen.exe",
    "arc.exe",
    "vlc.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "mpv.exe",
    "potplayermini64.exe",
    "plex.exe",
    "kodi.exe",
    "code.exe",
    "devenv.exe",
    "obs64.exe",
    "discord.exe",
    "steamwebhelper.exe",
    "nvidia overlay.exe",
    "nvidia app.exe",
    "gamebar.exe",
    "xboxgamebarwidgets.exe",
    "powerpnt.exe",
    "video.ui.exe",
    "photos.exe",
];

pub fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok();
        let _ = CloseHandle(h);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

pub fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

pub fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        let path = process_path(pid);
        let mut t = [0u16; 256];
        // Read the title directly: GetWindowTextW sends WM_GETTEXT to the other process and blocks if it's hung.
        let n = InternalGetWindowText(hwnd, &mut t);
        let title = String::from_utf16_lossy(&t[..(n.max(0) as usize).min(t.len())]);
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mr = crate::d3d::monitor_rect(mon);
        let covers =
            r.left <= mr.left && r.top <= mr.top && r.right >= mr.right && r.bottom >= mr.bottom;
        Some(WindowInfo {
            hwnd,
            pid,
            exe: exe_name(&path),
            exe_path: path,
            title,
            covers_monitor: covers,
        })
    }
}

/// Display name for clips and the overlay.
pub fn display_name(w: &WindowInfo) -> String {
    let t = w.title.trim();
    if !t.is_empty() && t.chars().count() <= 48 {
        return t.to_string();
    }
    let e = w.exe.trim_end_matches(".exe").trim_end_matches(".EXE");
    if e.is_empty() {
        "Game".into()
    } else {
        e.to_string()
    }
}

pub fn is_shell(exe: &str) -> bool {
    let e = exe.to_ascii_lowercase();
    SHELL.contains(&e.as_str())
}

fn list_has(list: &[String], exe: &str) -> bool {
    list.iter().any(|x| x.eq_ignore_ascii_case(exe))
}

/// Executables Windows itself knows to be games (Game Bar's GameConfigStore).
pub fn known_games() -> HashSet<String> {
    let mut set = HashSet::new();
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("System\\GameConfigStore\\Children"),
            None,
            KEY_READ,
            &mut root,
        )
        .is_err()
        {
            return set;
        }
        let mut i = 0;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                root,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            i += 1;
            let mut child = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(name.as_ptr()), None, KEY_READ, &mut child).is_ok() {
                let mut buf = [0u16; 1024];
                let mut sz = (buf.len() * 2) as u32;
                if RegQueryValueExW(
                    child,
                    w!("MatchedExeFullPath"),
                    None,
                    None,
                    Some(buf.as_mut_ptr() as *mut u8),
                    Some(&mut sz),
                )
                .is_ok()
                {
                    let p = from_wide(&buf);
                    if !p.is_empty() {
                        set.insert(exe_name(&p).to_ascii_lowercase());
                    }
                }
                let _ = RegCloseKey(child);
            }
        }
        let _ = RegCloseKey(root);
    }
    set
}

/// Per-process 3D engine utilisation, measured between `start` and `read` without blocking in between (the
/// engine thread keeps handling saves and commands while the sample period runs).
pub struct GpuProbe {
    q: PDH_HQUERY,
    c: PDH_HCOUNTER,
    pub pid: u32,
    pub started: std::time::Instant,
}
unsafe impl Send for GpuProbe {}

impl GpuProbe {
    pub fn start(pid: u32) -> Option<GpuProbe> {
        unsafe {
            let mut q = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut q) != 0 {
                return None;
            }
            let path = wide(&format!(
                "\\GPU Engine(pid_{pid}_*engtype_3D)\\Utilization Percentage"
            ));
            let mut c = PDH_HCOUNTER::default();
            if PdhAddEnglishCounterW(q, PCWSTR(path.as_ptr()), 0, &mut c) != 0 {
                let _ = PdhCloseQuery(q);
                return None;
            }
            let _ = PdhCollectQueryData(q);
            Some(GpuProbe {
                q,
                c,
                pid,
                started: std::time::Instant::now(),
            })
        }
    }

    /// Percent, summed over the process's 3D engines, since `start`.
    pub fn read(&self) -> f64 {
        let mut total = 0.0;
        unsafe {
            let _ = PdhCollectQueryData(self.q);
            let mut size = 0u32;
            let mut count = 0u32;
            let _ =
                PdhGetFormattedCounterArrayW(self.c, PDH_FMT_DOUBLE, &mut size, &mut count, None);
            if size > 0 {
                // u64 storage: the items hold f64s and pointers, so the buffer must be 8-byte aligned.
                let mut buf = vec![0u64; (size as usize).div_ceil(8)];
                if PdhGetFormattedCounterArrayW(
                    self.c,
                    PDH_FMT_DOUBLE,
                    &mut size,
                    &mut count,
                    Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W),
                ) == 0
                {
                    let items = std::slice::from_raw_parts(
                        buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                        count as usize,
                    );
                    for it in items {
                        total += it.FmtValue.Anonymous.doubleValue;
                    }
                }
            }
        }
        total
    }
}

impl Drop for GpuProbe {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.q);
        }
    }
}

pub enum Verdict {
    Game,
    NotGame,
    /// Could become a game (e.g. still starting up, not yet fullscreen): look again later.
    Maybe,
    /// Fullscreen and unknown: decided by its GPU use, which needs a sample over a second or so.
    NeedGpu,
}

/// `gpu` is the window's measured 3D use, once there is a sample.
pub fn judge(
    w: &WindowInfo,
    include: &[String],
    exclude: &[String],
    known: &HashSet<String>,
    gpu: Option<f64>,
) -> Verdict {
    if w.exe.is_empty() || list_has(exclude, &w.exe) {
        return Verdict::NotGame;
    }
    if list_has(include, &w.exe) {
        return Verdict::Game;
    }
    if is_shell(&w.exe) {
        return Verdict::NotGame;
    }
    if in_windows_dir(&w.exe_path) {
        return Verdict::NotGame;
    }
    if !w.covers_monitor {
        return Verdict::Maybe;
    }
    if known.contains(&w.exe.to_ascii_lowercase()) {
        return Verdict::Game;
    }
    match gpu {
        None => Verdict::NeedGpu,
        Some(g) if g >= 3.0 => Verdict::Game,
        Some(_) => Verdict::Maybe,
    }
}

/// Programs that ship with Windows (wherever it is installed) are never games.
fn in_windows_dir(path: &str) -> bool {
    use std::sync::OnceLock;
    static WIN: OnceLock<String> = OnceLock::new();
    let win = WIN.get_or_init(|| {
        let d = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| "C:\\Windows".into());
        format!("{}\\", d.trim_end_matches('\\').to_ascii_lowercase())
    });
    path.to_ascii_lowercase().starts_with(win.as_str())
}

/// First matching PID per requested audio app, in settings order. One process
/// snapshot per refresh even when several independent tracks are enabled.
pub fn audio_app_pids(apps: &[String]) -> Vec<Option<u32>> {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    if apps.is_empty() {
        return Vec::new();
    }
    let mut wanted: std::collections::HashMap<_, _> = apps
        .iter()
        .map(|exe| (exe.to_ascii_lowercase(), None))
        .collect();
    let mut missing = wanted.len();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return vec![None; apps.len()];
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let mut name = from_wide(&e.szExeFile);
                name.make_ascii_lowercase();
                if let Some(pid) = wanted.get_mut(&name)
                    && pid.is_none()
                {
                    *pid = Some(e.th32ProcessID);
                    missing -= 1;
                    if missing == 0 {
                        break;
                    }
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    apps.iter()
        .map(|name| wanted[&name.to_ascii_lowercase()])
        .collect()
}

/// Running apps that have a visible window: (exe, title) for the "add an app" picker.
pub fn audio_app_candidates() -> Vec<(String, String)> {
    unsafe extern "system" fn cb(h: HWND, p: LPARAM) -> BOOL {
        unsafe {
            let v = &mut *(p.0 as *mut Vec<(String, String)>);
            if IsWindowVisible(h).as_bool()
                && GetWindow(h, GW_OWNER)
                    .map(|o| o.0.is_null())
                    .unwrap_or(true)
            {
                if let Some(w) = window_info(h) {
                    if !w.title.is_empty() && !v.iter().any(|(e, _)| e.eq_ignore_ascii_case(&w.exe))
                    {
                        let lower = w.exe.to_ascii_lowercase();
                        if ![
                            "explorer.exe",
                            "textinputhost.exe",
                            "applicationframehost.exe",
                            "searchhost.exe",
                        ]
                        .contains(&lower.as_str())
                        {
                            v.push((w.exe.clone(), w.title.clone()));
                        }
                    }
                }
            }
        }
        TRUE
    }
    let mut v: Vec<(String, String)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort_by_cached_key(|e| e.0.to_lowercase());
    v
}
