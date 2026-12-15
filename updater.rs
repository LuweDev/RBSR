//! Updates from GitHub Releases: check the latest release, download its .exe, swap it in and restart.

use std::sync::Mutex;

use windows::Win32::Networking::WinHttp::*;
use windows::core::*;

pub const REPO: &str = "LuweDev/RBSR";

/// The release's exe as the GitHub API lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub url: String,
    pub size: u64,
    /// SHA-256 of the file (GitHub's `digest` field), when the API gives one.
    pub sha256: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available { version: String, asset: Asset },
    Installing,
    Failed(String),
}

static STATE: Mutex<State> = Mutex::new(State::Idle);

pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

fn set(s: State) {
    *STATE.lock().unwrap() = s;
}

/// Checks in the background. With `install`, a newer version is installed straight away.
pub fn check(install: bool) {
    if matches!(state(), State::Checking | State::Installing) {
        return;
    }
    set(State::Checking);
    std::thread::spawn(move || match latest() {
        Ok(Some((version, asset))) => {
            crate::log!("update: {version} available");
            set(State::Available { version, asset });
            if install {
                self::install();
            }
        }
        Ok(None) => set(State::UpToDate),
        Err(e) => {
            crate::log!("update check failed: {e}");
            set(State::Failed("Couldn't check".into()));
        }
    });
}

/// Downloads the available version, replaces this exe and restarts into it.
pub fn install() {
    let State::Available { asset, .. } = state() else {
        return;
    };
    set(State::Installing);
    std::thread::spawn(move || match download_and_swap(&asset) {
        Ok(()) => {}
        Err(e) if e == SAME_EXE => {
            // A release whose exe is this one under a higher tag: installing it would restart into the
            // same check forever.
            crate::log!("update: the release exe is identical to this one, nothing to install");
            set(State::UpToDate);
        }
        Err(e) => {
            crate::log!("update failed: {e}");
            set(State::Failed("Update failed".into()));
        }
    });
}

/// Removes the previous exe left behind by an update.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
    }
}

/// `--check-update [owner/repo]`: logs what a check finds, installs nothing.
pub fn cli_check(repo: Option<&str>) -> bool {
    match latest_from(repo.unwrap_or(REPO)) {
        Ok(r) => {
            crate::log!("check-update: {:?}", r);
            true
        }
        Err(e) => {
            crate::log!("check-update failed: {e}");
            false
        }
    }
}

fn latest() -> std::result::Result<Option<(String, Asset)>, String> {
    latest_from(REPO)
}

fn latest_from(repo: &str) -> std::result::Result<Option<(String, Asset)>, String> {
    let body = get(&format!(
        "https://api.github.com/repos/{repo}/releases/latest"
    ))?;
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let tag = v["tag_name"]
        .as_str()
        .ok_or("no tag")?
        .trim_start_matches('v')
        .to_string();
    if !newer(&tag, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let asset = v["assets"]
        .as_array()
        .and_then(|a| {
            a.iter().find(|x| {
                x["name"]
                    .as_str()
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".exe"))
            })
        })
        .ok_or("no .exe in the release")?;
    let url = asset["browser_download_url"]
        .as_str()
        .ok_or("no download url")?;
    // Only ever download from this repository's own release files.
    if !url.starts_with(&format!("https://github.com/{repo}/releases/download/")) {
        return Err(format!("unexpected download url {url}"));
    }
    let size = asset["size"].as_u64().ok_or("no asset size")?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .and_then(parse_sha256);
    Ok(Some((
        tag,
        Asset {
            url: url.to_string(),
            size,
            sha256,
        },
    )))
}

fn parse_sha256(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn sha256(data: &[u8]) -> std::result::Result<[u8; 32], String> {
    use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let mut out = [0u8; 32];
    let st = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    if st.is_ok() {
        Ok(out)
    } else {
        Err(format!("SHA-256 failed ({:#x})", st.0))
    }
}

fn newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| {
        s.split(['.', '-'])
            .take(3)
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parse(a) > parse(b)
}

const SAME_EXE: &str = "same exe";

fn download_and_swap(asset: &Asset) -> std::result::Result<(), String> {
    let data = get(&asset.url)?;
    if data.len() < 100_000 || &data[..2] != b"MZ" {
        return Err("download is not an exe".into());
    }
    // A cut-off or altered download must never replace the working exe.
    if data.len() as u64 != asset.size {
        return Err(format!(
            "download is {} bytes, the release lists {}",
            data.len(),
            asset.size
        ));
    }
    match &asset.sha256 {
        Some(want) => {
            if sha256(&data)? != *want {
                return Err("download does not match the release's SHA-256".into());
            }
        }
        None => crate::log!("update: the release lists no SHA-256, checked the size only"),
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if std::fs::read(&exe).is_ok_and(|cur| cur == data) {
        return Err(SAME_EXE.into());
    }
    let new = exe.with_extension("new.exe");
    let old = exe.with_extension("old.exe");
    std::fs::write(&new, &data).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&old);
    // A running exe can be renamed, not overwritten.
    std::fs::rename(&exe, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e.to_string());
    }
    crate::log!("update installed, restarting");
    // Release the single-instance lock first so the new copy can start.
    crate::release_instance_lock();
    std::process::Command::new(&exe)
        .arg("--tray")
        .spawn()
        .map_err(|e| e.to_string())?;
    std::process::exit(0);
}

/// HTTPS GET with WinHTTP (follows redirects).
fn get(url: &str) -> std::result::Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("https only")?;
    let (host, path) = rest
        .split_once('/')
        .map(|(h, p)| (h, format!("/{p}")))
        .unwrap_or((rest, "/".into()));
    unsafe {
        let ses = WinHttpOpen(
            w!("RBSR-Updater"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if ses.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let h_host = HSTRING::from(host);
        let con = WinHttpConnect(ses, &h_host, INTERNET_DEFAULT_HTTPS_PORT as u16, 0);
        let h_path = HSTRING::from(path.as_str());
        let req = if con.is_null() {
            std::ptr::null_mut()
        } else {
            WinHttpOpenRequest(
                con,
                w!("GET"),
                &h_path,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        let close = || {
            if !req.is_null() {
                let _ = WinHttpCloseHandle(req);
            }
            if !con.is_null() {
                let _ = WinHttpCloseHandle(con);
            }
            let _ = WinHttpCloseHandle(ses);
        };
        if req.is_null() {
            close();
            return Err("WinHttpOpenRequest failed".into());
        }
        let hdr: Vec<u16> = "Accept: application/vnd.github+json\r\n"
            .encode_utf16()
            .collect();
        let ok = WinHttpSendRequest(req, Some(&hdr), None, 0, 0, 0).is_ok()
            && WinHttpReceiveResponse(req, std::ptr::null_mut()).is_ok();
        if !ok {
            close();
            return Err("no response".into());
        }
        let mut status = 0u32;
        let mut len = 4u32;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut _),
            &mut len,
            std::ptr::null_mut(),
        );
        if status != 200 {
            close();
            return Err(format!("HTTP {status}"));
        }
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0u32;
            if WinHttpReadData(req, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut n).is_err() {
                close();
                return Err("read failed".into());
            }
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        close();
        Ok(out)
    }
}
