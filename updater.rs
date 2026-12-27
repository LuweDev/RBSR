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

static WINDOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub fn set_window(hwnd: windows::Win32::Foundation::HWND) {
    WINDOW.store(hwnd.0 as usize, std::sync::atomic::Ordering::Release);
}

static STATE: Mutex<State> = Mutex::new(State::Idle);

pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

fn set(s: State) {
    *STATE.lock().unwrap() = s;
}

/// The check made when the app starts. At sign-in the network is often not up yet, so a failure is tried again
/// twice within the first minute and a half (no later: installing restarts the recorder and drops the buffer).
pub fn check_at_start(install: bool) {
    let _ = std::thread::Builder::new()
        .name("ir-update-start".into())
        .spawn(move || {
            for wait in [0, 20, 60] {
                std::thread::sleep(std::time::Duration::from_secs(wait));
                {
                    // Someone pressed "Check now" in the meantime: theirs counts.
                    let mut state = STATE.lock().unwrap();
                    if *state != State::Idle {
                        return;
                    }
                    *state = State::Checking;
                }
                if run_check(install) {
                    return;
                }
                if wait < 60 {
                    set(State::Idle);
                }
            }
        });
}

/// Checks in the background. With `install`, a newer version is installed straight away.
pub fn check(install: bool) {
    {
        let mut state = STATE.lock().unwrap();
        if matches!(*state, State::Checking | State::Installing) {
            return;
        }
        *state = State::Checking;
    }
    if std::thread::Builder::new()
        .name("ir-update-check".into())
        .spawn(move || run_check(install))
        .is_err()
    {
        set(State::Failed("Could not start check".into()));
    }
}

/// False if GitHub could not be asked.
fn run_check(install: bool) -> bool {
    match latest_from(REPO) {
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
            return false;
        }
    }
    true
}

/// Downloads the available version, replaces this exe and restarts into it.
pub fn install() {
    let asset = {
        let mut state = STATE.lock().unwrap();
        let State::Available { asset, .. } = &*state else {
            return;
        };
        let asset = asset.clone();
        *state = State::Installing;
        asset
    };
    if std::thread::Builder::new()
        .name("ir-update".into())
        .spawn(move || match download_and_swap(&asset) {
            Ok(()) => {}
            Err(e) if e == NOT_NEWER => {
                // An older or identical exe uploaded under a higher tag: installing it would downgrade, or
                // restart into the same check forever.
                crate::log!(
                    "update: the release exe is not newer than this one, nothing to install"
                );
                set(State::UpToDate);
            }
            Err(e) => {
                crate::log!("update failed: {e}");
                set(State::Failed("Update failed".into()));
            }
        })
        .is_err()
    {
        set(State::Failed("Could not start update".into()));
    }
}

/// Removes what an update left behind: the previous exe, or a download that never got installed.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("rbsr-backup.exe"));
        let _ = std::fs::remove_file(exe.with_extension("rbsr-download.tmp"));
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

type Release = Option<(String, Asset)>;

fn latest_from(repo: &str) -> std::result::Result<Release, String> {
    let body = get(
        &format!("https://api.github.com/repos/{repo}/releases/latest"),
        4 * 1024 * 1024,
    )?;
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    parse_release(&v, repo, env!("CARGO_PKG_VERSION"))
}

/// `None`: the release is not newer than `current`.
fn parse_release(
    v: &serde_json::Value,
    repo: &str,
    current: &str,
) -> std::result::Result<Release, String> {
    let tag = v["tag_name"]
        .as_str()
        .ok_or("no tag")?
        .trim_start_matches(['v', 'V'])
        .to_string();
    if version(&tag) <= version(current) {
        return Ok(None);
    }
    let assets = v["assets"].as_array().ok_or("no assets")?;
    // A versioned file name is an easy slip when uploading by hand, so take that too.
    let asset = [
        "RBSR.exe".to_string(),
        format!("RBSR-{tag}.exe"),
        format!("RBSR-v{tag}.exe"),
    ]
    .iter()
    .find_map(|want| {
        assets.iter().find(|x| {
            x["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(want))
        })
    })
    .ok_or("no RBSR.exe in the release")?;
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
    if !asset["digest"].is_null() && sha256.is_none() {
        return Err("invalid release digest".into());
    }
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

/// Major, minor and patch. Missing or odd parts count as 0.
fn version(s: &str) -> [u64; 3] {
    let mut parts = s.split(['.', '-']).map(|p| p.parse().unwrap_or(0));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

/// The file version in an exe's resources.
fn exe_version(path: &std::path::Path) -> Option<[u64; 3]> {
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    let path = HSTRING::from(path.as_os_str());
    unsafe {
        let len = GetFileVersionInfoSizeW(&path, None);
        if len == 0 {
            return None;
        }
        let mut data = vec![0u8; len as usize];
        GetFileVersionInfoW(&path, None, len, data.as_mut_ptr().cast()).ok()?;
        let (mut info, mut size) = (std::ptr::null_mut(), 0u32);
        if !VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut info, &mut size).as_bool()
            || info.is_null()
            || (size as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = info.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        let (ms, ls) = (info.dwFileVersionMS as u64, info.dwFileVersionLS as u64);
        Some([ms >> 16, ms & 0xffff, ls >> 16])
    }
}

const NOT_NEWER: &str = "not newer";

fn download_and_swap(asset: &Asset) -> std::result::Result<(), String> {
    let limit = asset.size.min(128 * 1024 * 1024) as usize;
    let data = get(&asset.url, limit)?;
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
    let new = exe.with_extension("rbsr-download.tmp");
    if let Err(e) = swap(&exe, &new, &data) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    crate::log!("update installed, restarting");
    // Let the main thread drain outstanding clip writes and release its own mutex before restarting.
    let hwnd = WINDOW.load(std::sync::atomic::Ordering::Acquire);
    unsafe {
        use windows::Win32::Foundation::*;
        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            Some(HWND(hwnd as *mut _)),
            crate::WM_UPDATED,
            WPARAM(0),
            LPARAM(0),
        )
        .map_err(|e| e.to_string())
    }
}

fn swap(
    exe: &std::path::Path,
    new: &std::path::Path,
    data: &[u8],
) -> std::result::Result<(), String> {
    use std::io::Write;
    std::fs::File::create(new)
        .and_then(|mut f| {
            f.write_all(data)?;
            f.sync_all()
        })
        .map_err(|e| e.to_string())?;
    // Trust the file, not the tag it was uploaded under.
    let found = exe_version(new).ok_or("the release exe has no version")?;
    if found <= version(env!("CARGO_PKG_VERSION")) {
        return Err(NOT_NEWER.into());
    }
    let old = exe.with_extension("rbsr-backup.exe");
    let _ = std::fs::remove_file(&old);
    // A running exe can be renamed, not overwritten.
    std::fs::rename(exe, &old).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e.to_string());
    }
    Ok(())
}

/// HTTPS GET with WinHTTP (follows redirects). Gives up past `limit` bytes.
fn get(url: &str, limit: usize) -> std::result::Result<Vec<u8>, String> {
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
            if out.len() + n as usize > limit {
                close();
                return Err("response exceeds size limit".into());
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        close();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, names: &[&str]) -> serde_json::Value {
        let assets: Vec<_> = names
            .iter()
            .map(|n| {
                serde_json::json!({
                    "name": n,
                    "size": 5,
                    "digest": format!("sha256:{}", "0a".repeat(32)),
                    "browser_download_url": format!("https://github.com/a/b/releases/download/{tag}/{n}"),
                })
            })
            .collect();
        serde_json::json!({ "tag_name": tag, "assets": assets })
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(version("2.10.0") > version("2.9.9"));
        assert!(version("3") > version("2.9.9"));
        assert_eq!(version("2.8"), version("2.8.0"));
        assert_eq!(version("nightly"), [0; 3]);
    }

    #[test]
    fn release_asset_choice() {
        let pick = |tag: &str, names: &[&str]| parse_release(&release(tag, names), "a/b", "2.8.0");
        assert_eq!(pick("v2.8.0", &["RBSR.exe"]), Ok(None));
        assert_eq!(pick("v2.7.9", &[]), Ok(None));
        let (tag, asset) = pick("v2.9.0", &["RBSR-2.9.0.exe", "rbsr.exe"])
            .unwrap()
            .unwrap();
        assert_eq!((tag.as_str(), asset.size), ("2.9.0", 5));
        assert!(asset.url.ends_with("/rbsr.exe"));
        assert_eq!(asset.sha256, Some([10; 32]));
        assert!(pick("V2.9.0", &["RBSR-2.9.0.exe"]).unwrap().is_some());
        assert!(pick("v2.9.0", &["RBSR-2.8.0.exe", "source.zip"]).is_err());
        // Another repository's file, or a digest that cannot be checked.
        assert!(parse_release(&release("v2.9.0", &["RBSR.exe"]), "a/c", "2.8.0").is_err());
        let mut bad = release("v2.9.0", &["RBSR.exe"]);
        bad["assets"][0]["digest"] = "sha256:xyz".into();
        assert!(parse_release(&bad, "a/b", "2.8.0").is_err());
    }

    #[test]
    fn swap_refuses_a_file_without_a_newer_version() {
        let tmp = crate::regression::Temp::new();
        let (exe, new) = (tmp.0.join("RBSR.exe"), tmp.0.join("new.tmp"));
        std::fs::write(&exe, b"current").unwrap();
        assert!(swap(&exe, &new, b"MZ not really").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"current");
        let windir = std::env::var("WINDIR").unwrap();
        let dll = std::path::Path::new(&windir).join("System32\\kernel32.dll");
        assert!(exe_version(&dll).is_some());
    }
}
