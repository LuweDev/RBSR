//! Saved clips: listing, thumbnails and deletion.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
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

pub fn rename(path: &Path, name: &str) -> std::result::Result<PathBuf, &'static str> {
    if name.is_empty()
        || name.ends_with('.')
        || name
            .chars()
            .any(|c| c.is_control() || "<>:\\\"/\\\\|?*".contains(c))
        || crate::save::reserved_name(name)
        || name.ends_with(' ')
    {
        return Err("Choose a valid Windows file name.");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or("Missing file extension.")?;
    let dest = path.with_file_name(format!("{name}.{ext}"));
    if path != dest {
        // Thumbnails and previews may have only just let go of the file. This runs on the UI thread.
        crate::save::retry_busy(&[30, 60], || crate::save::publish(path, &dest)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "That name is already in use."
            } else if e.raw_os_error() == Some(32) {
                "This file is open in another app. Close it and try again."
            } else {
                "Cannot rename this file. Check the name or permissions."
            }
        })?;
    }
    Ok(dest)
}

pub fn is_image(p: &Path) -> bool {
    p.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
}

pub enum Scan {
    Listing(Vec<Clip>),
    Duration(usize, PathBuf, f64),
    Failed,
    Done,
}

pub fn scan(dir: String) -> Receiver<Scan> {
    let (tx, rx) = sync_channel(256);
    let _ = std::thread::Builder::new()
        .name("ir-library".into())
        .spawn(move || {
            let Ok(clips) = list(&dir) else {
                let _ = tx.send(Scan::Failed);
                return;
            };
            let files: Vec<_> = clips
                .iter()
                .enumerate()
                .filter(|(_, c)| !is_image(&c.path))
                .map(|(i, c)| (i, c.path.clone(), c.bytes, c.modified))
                .collect();
            if tx.send(Scan::Listing(clips)).is_err() {
                return;
            }
            for (i, path, bytes, modified) in files {
                let d = cached_duration(&path, bytes, modified);
                if tx.send(Scan::Duration(i, path, d)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Scan::Done);
        });
    rx
}

/// Folders below the Library folder that are searched for clips.
pub(crate) const DEPTH: u32 = 2;

fn list(dir: &str) -> std::io::Result<Vec<Clip>> {
    let mut v = Vec::new();
    fn walk(p: &Path, depth: u32, v: &mut Vec<Clip>) -> std::io::Result<()> {
        let rd = std::fs::read_dir(p)?;
        for e in rd.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            // Links and junctions only. OneDrive marks ordinary files and folders as reparse points too.
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth < DEPTH {
                    let _ = walk(&path, depth + 1, v);
                }
                continue;
            }
            if is_image(&path)
                || path
                    .extension()
                    .map(|x| x.eq_ignore_ascii_case("mp4"))
                    .unwrap_or(false)
            {
                let game = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let bytes = meta.len();
                v.push(Clip {
                    name: path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    game,
                    modified,
                    bytes,
                    secs: 0.0,
                    path,
                });
            }
        }
        Ok(())
    }
    walk(Path::new(dir), 0, &mut v)?;
    v.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(v)
}

fn cached_duration(p: &Path, bytes: u64, modified: SystemTime) -> f64 {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    type Cache = HashMap<PathBuf, (u64, SystemTime, f64)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
    if let Some(&(_, _, d)) = CACHE
        .lock()
        .unwrap()
        .get(p)
        .filter(|e| e.0 == bytes && e.1 == modified)
    {
        return d;
    }
    let Some(d) = mp4_duration(p) else { return 0.0 };
    let mut cache = CACHE.lock().unwrap();
    // Well above any real library: clearing on every scan would read each file again.
    if cache.len() >= 65536 {
        cache.clear();
    }
    cache.insert(p.to_owned(), (bytes, modified, d));
    d
}

pub fn mp4_duration(p: &Path) -> Option<f64> {
    let mut file = std::fs::File::open(p).ok()?;
    let meta = file.metadata().ok()?;
    // Reading a clip that is only stored online would download it just to show its length.
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 != 0 {
        return None;
    }
    duration(&mut file, meta.len())
}

// Walk only top-level boxes and direct children of moov. Seek past mdat even for multi-GB clips.
fn duration(f: &mut (impl std::io::Read + std::io::Seek), len: u64) -> Option<f64> {
    use std::io::SeekFrom;
    let mut pos = 0u64;
    let mut end = len;
    let mut in_movie = false;
    for _ in 0..4096 {
        if end.checked_sub(pos)? < 8 {
            return None;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0; 8];
        f.read_exact(&mut h).ok()?;
        let mut header = 8;
        let size = match u32::from_be_bytes(h[..4].try_into().ok()?) {
            0 => end - pos,
            1 => {
                let mut n = [0; 8];
                f.read_exact(&mut n).ok()?;
                header = 16;
                u64::from_be_bytes(n)
            }
            n => n as u64,
        };
        if size < header || size > end - pos {
            return None;
        }
        if !in_movie && &h[4..] == b"moov" {
            in_movie = true;
            end = pos + size;
            pos += header;
        } else if in_movie && &h[4..] == b"mvhd" {
            let mut data = [0; 32];
            let n = (size - header).min(32) as usize;
            f.read_exact(&mut data[..n]).ok()?;
            let (offset, d) = match data[0] {
                0 if n >= 20 => (12, u32::from_be_bytes(data[16..20].try_into().ok()?) as u64),
                1 if n >= 32 => (20, u64::from_be_bytes(data[24..32].try_into().ok()?)),
                _ => return None,
            };
            let scale = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?);
            if scale == 0 || d == u64::MAX || (data[0] == 0 && d == u32::MAX as u64) {
                return None;
            }
            return Some(d as f64 / scale as f64);
        } else {
            pos += size;
        }
    }
    None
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

pub fn open_folder(p: &str) {
    let _ = std::fs::create_dir_all(p);
    // Explorer splits an unquoted path at commas.
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe")
        .raw_arg(format!("\"{p}\""))
        .spawn();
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
    tx: SyncSender<()>,
    queue: Arc<Mutex<VecDeque<PathBuf>>>,
    pub rx: Receiver<Thumb>,
}

impl Thumbnailer {
    pub fn new() -> Thumbnailer {
        let (tx, rx_req) = sync_channel::<()>(1);
        let queue = Arc::new(Mutex::new(VecDeque::<PathBuf>::new()));
        let pending = queue.clone();
        // Bound decoded pixels waiting for UI uploads during fast scrolling.
        let (tx_out, rx) = std::sync::mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("ir-thumbs".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                'worker: while rx_req.recv().is_ok() {
                    loop {
                        let Some(p) = pending.lock().unwrap().pop_front() else {
                            break;
                        };
                        if let Some(t) = thumbnail(&p, 384, 216)
                            && tx_out.send(t).is_err()
                        {
                            break 'worker;
                        }
                    }
                }
                unsafe { CoUninitialize() };
            })
            .ok();
        Thumbnailer { tx, rx, queue }
    }
    // Discard requests left behind by a scrollbar jump before decoding.
    pub fn request(&self, near: &HashSet<PathBuf>, added: Vec<PathBuf>) {
        let mut pending = self.queue.lock().unwrap();
        pending.retain(|p| near.contains(p));
        if !added.is_empty() {
            pending.extend(added);
            drop(pending);
            let _ = self.tx.try_send(());
        }
    }
}

fn thumbnail(p: &Path, w: i32, h: i32) -> Option<Thumb> {
    if is_image(p) {
        return crate::screenshot::decode(p.to_owned(), Some((w as u32, h as u32))).ok();
    }
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(p.as_os_str()), None).ok()?;
        let bmp = item
            .GetImage(SIZE { cx: w, cy: h }, SIIGBF_THUMBNAILONLY)
            .or_else(|_| item.GetImage(SIZE { cx: w, cy: h }, SIIGBF_RESIZETOFIT))
            .ok()?;
        let mut bm = BITMAP::default();
        GetObjectW(
            bmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        );
        let (bw, bh) = (bm.bmWidth, bm.bmHeight);
        if bw <= 0 || bh <= 0 || bw > w || bh > h {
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
        if lines != bh {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rename_keeps_extension_and_refuses_overwrites() {
        let tmp = crate::regression::Temp::new();
        let original = tmp.0.join("old.PNG");
        std::fs::write(&original, b"png").unwrap();
        std::fs::write(tmp.0.join("other.PNG"), b"other").unwrap();
        for bad in [
            "",
            "..",
            "CON",
            "COM\u{b9}",
            "aux.foo",
            "../outside",
            "a:b",
            "other",
        ] {
            assert!(rename(&original, bad).is_err());
        }
        assert_eq!(
            rename(&original, "other").unwrap_err(),
            "That name is already in use."
        );
        assert_eq!(std::fs::read(tmp.0.join("other.PNG")).unwrap(), b"other");
        use std::os::windows::fs::OpenOptionsExt;
        let open = std::fs::File::options()
            .read(true)
            .share_mode(1)
            .open(&original)
            .unwrap();
        assert!(
            rename(&original, "My screenshot")
                .unwrap_err()
                .contains("open in another app")
        );
        drop(open);
        let dest = rename(&original, "My screenshot").unwrap();
        assert_eq!(dest, tmp.0.join("My screenshot.PNG"));
        assert_eq!(std::fs::read(dest).unwrap(), b"png");
    }
    fn atom(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        [&((data.len() + 8) as u32).to_be_bytes()[..], tag, data].concat()
    }
    fn parse(bytes: Vec<u8>) -> Option<f64> {
        duration(&mut std::io::Cursor::new(&bytes), bytes.len() as u64)
    }
    #[test]
    fn finds_tail_metadata_ignoring_fake_header_in_media() {
        let media = atom(b"mdat", &[b"mvhd".as_slice(), &[0; 8192]].concat());
        let mut h = vec![0; 12];
        h.extend(1000u32.to_be_bytes());
        h.extend(9250u32.to_be_bytes());
        assert_eq!(
            parse([media, atom(b"moov", &atom(b"mvhd", &h))].concat()),
            Some(9.25)
        );
    }
    #[test]
    fn rejects_corrupt_or_unbounded_boxes() {
        for b in [
            vec![0; 8],
            vec![255; 8],
            atom(b"moov", &atom(b"mvhd", &[0; 19])),
            atom(b"moov", &atom(b"mvhd", &[0; 32])),
        ] {
            assert_eq!(parse(b), None);
        }
    }
    #[test]
    fn listing_goes_two_folders_deep_and_skips_links() {
        let dir = crate::regression::Temp::new();
        let deep = dir.0.join("Game").join("Best").join("Deeper");
        std::fs::create_dir_all(&deep).unwrap();
        for p in deep.ancestors().take(4) {
            std::fs::write(p.join("clip.MP4"), b"x").unwrap();
        }
        // Needs a privilege on some systems.
        let _ = std::os::windows::fs::symlink_dir(dir.0.join("Game"), dir.0.join("Link"));
        assert_eq!(list(dir.0.to_str().unwrap()).unwrap().len(), 3);
    }
    #[test]
    fn inaccessible_folder_is_not_an_empty_library() {
        let dir = crate::regression::Temp::new();
        assert!(matches!(
            scan(dir.0.join("missing").to_string_lossy().into()).recv(),
            Ok(Scan::Failed)
        ));
    }
}
