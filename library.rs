//! Saved clips: listing, thumbnails and deletion.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::SystemTime;

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::core::*;

#[derive(Clone, Debug)]
pub struct Clip {
    pub path: PathBuf,
    pub name: String,
    pub game: String,
    pub modified: SystemTime,
    pub bytes: u64,
    pub secs: f64,
}

pub fn scan(dir: &str) -> Vec<Clip> {
    let mut v = Vec::new();
    fn walk(p: &Path, depth: u32, v: &mut Vec<Clip>) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                if depth < 2 {
                    walk(&path, depth + 1, v);
                }
                continue;
            }
            if path
                .extension()
                .map(|x| x.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false)
            {
                let meta = e.metadata().ok();
                let game = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let modified = meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let bytes = meta.map(|m| m.len()).unwrap_or(0);
                v.push(Clip {
                    name: path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    game,
                    modified,
                    bytes,
                    secs: cached_duration(&path, bytes, modified),
                    path,
                });
            }
        }
    }
    walk(Path::new(dir), 0, &mut v);
    v.sort_by(|a, b| b.modified.cmp(&a.modified));
    v
}

thread_local! {
    /// Clip durations by path, valid while size and modification time match: reopening the library
    /// does not read every file again.
    static DURATIONS: std::cell::RefCell<std::collections::HashMap<PathBuf, (u64, SystemTime, f64)>> = Default::default();
}

fn cached_duration(p: &Path, bytes: u64, modified: SystemTime) -> f64 {
    if let Some(d) = DURATIONS.with(|c| {
        c.borrow()
            .get(p)
            .filter(|e| e.0 == bytes && e.1 == modified)
            .map(|e| e.2)
    }) {
        return d;
    }
    let d = mp4_duration(p).unwrap_or(0.0);
    DURATIONS.with(|c| c.borrow_mut().insert(p.to_path_buf(), (bytes, modified, d)));
    d
}

/// Duration from the mvhd box near the start of the file (fast-start files only; others: None).
pub fn mp4_duration(p: &Path) -> Option<f64> {
    use std::io::Read;
    let mut f = std::fs::File::open(p).ok()?;
    let mut buf = vec![0u8; 4096];
    let n = f.read(&mut buf).ok()?;
    let b = &buf[..n];
    let pos = b.windows(4).position(|w| w == b"mvhd")?;
    let ver = *b.get(pos + 4)?;
    let be32 = |o: usize| -> Option<u64> {
        Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?) as u64)
    };
    let be64 =
        |o: usize| -> Option<u64> { Some(u64::from_be_bytes(b.get(o..o + 8)?.try_into().ok()?)) };
    let (ts, dur) = if ver == 1 {
        (be32(pos + 8 + 16)?, be64(pos + 8 + 20)?)
    } else {
        (be32(pos + 8 + 8)?, be32(pos + 8 + 12)?)
    };
    if ts == 0 {
        None
    } else {
        Some(dur as f64 / ts as f64)
    }
}

pub fn delete_to_recycle_bin(p: &Path) -> bool {
    let mut from: Vec<u16> = p.as_os_str().encode_wide_vec();
    from.push(0);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

trait EncodeWideVec {
    fn encode_wide_vec(&self) -> Vec<u16>;
}
impl EncodeWideVec for std::ffi::OsStr {
    fn encode_wide_vec(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().collect()
    }
}

pub fn reveal_in_explorer(p: &Path) {
    let arg = format!("/select,\"{}\"", p.display());
    let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
}

pub fn open_folder(p: &str) {
    let _ = std::fs::create_dir_all(p);
    let _ = std::process::Command::new("explorer.exe").arg(p).spawn();
}

// ------------------------------------------------------------------------------------------------ thumbnails

pub struct Thumb {
    pub path: PathBuf,
    pub w: u32,
    pub h: u32,
    /// BGRA, top-down, opaque.
    pub pixels: Vec<u8>,
}

pub struct Thumbnailer {
    tx: Sender<PathBuf>,
    pub rx: Receiver<Thumb>,
}

impl Thumbnailer {
    pub fn new() -> Thumbnailer {
        let (tx, rx_req) = channel::<PathBuf>();
        let (tx_out, rx) = channel();
        std::thread::Builder::new()
            .name("ir-thumbs".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                while let Ok(p) = rx_req.recv() {
                    if let Some(t) = thumbnail(&p, 384, 216) {
                        if tx_out.send(t).is_err() {
                            break;
                        }
                    }
                }
                unsafe { CoUninitialize() };
            })
            .ok();
        Thumbnailer { tx, rx }
    }
    pub fn request(&self, p: PathBuf) {
        let _ = self.tx.send(p);
    }
}

fn thumbnail(p: &Path, w: i32, h: i32) -> Option<Thumb> {
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(p.as_os_str()), None).ok()?;
        let bmp = item
            .GetImage(
                SIZE { cx: w, cy: h },
                SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
            )
            .or_else(|_| item.GetImage(SIZE { cx: w, cy: h }, SIIGBF_RESIZETOFIT))
            .ok()?;
        let mut bm = BITMAP::default();
        GetObjectW(
            bmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        );
        let (bw, bh) = (bm.bmWidth, bm.bmHeight);
        if bw <= 0 || bh <= 0 {
            let _ = DeleteObject(bmp.into());
            return None;
        }
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bw,
            biHeight: -bh,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut px = vec![0u8; (bw * bh * 4) as usize];
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bmp,
            0,
            bh as u32,
            Some(px.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        let _ = DeleteObject(bmp.into());
        if lines == 0 {
            return None;
        }
        for c in px.chunks_exact_mut(4) {
            c[3] = 255;
        }
        Some(Thumb {
            path: p.to_path_buf(),
            w: bw as u32,
            h: bh as u32,
            pixels: px,
        })
    }
}
