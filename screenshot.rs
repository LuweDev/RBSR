//! One-shot native-resolution capture and PNG I/O. Only used on demand.
use crate::{
    d3d,
    library::Thumb,
    video::{self, Target},
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    Graphics::Capture::Direct3D11CaptureFramePool,
    Win32::{
        Foundation::*,
        Graphics::{Direct3D11::*, Dxgi::IDXGIDevice, Imaging::*},
        System::{Com::*, WinRT::Direct3D11::*},
    },
    core::*,
};

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

fn capture(target: Target, cursor: bool) -> Result<Thumb> {
    let item = video::create_item(target)?;
    let size = item.Size()?;
    let monitor = video::monitor_of(target);
    let (hdr, white, peak) = d3d::hdr_info(monitor);
    let dev = d3d::create_device(&d3d::adapter_for_monitor(monitor)?, false)?;
    let dxgi: IDXGIDevice = dev.device.cast()?;
    let device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()? };
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device,
        video::capture_format(hdr),
        2,
        size,
    )?;
    let session = pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(cursor);
    session.StartCapture()?;
    let start = Instant::now();
    let result = (|| {
        let frame = loop {
            if let Ok(frame) = pool.TryGetNextFrame() {
                break frame;
            }
            if start.elapsed() > Duration::from_secs(2) {
                return Err(Error::new(E_FAIL, "No frame received"));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let content = frame.ContentSize()?;
        unsafe {
            let src: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = d3d::texture_desc(&src);
            let (w, h) = (content.Width as u32, content.Height as u32);
            if w == 0
                || h == 0
                || w > desc.Width
                || h > desc.Height
                || w as u64 * h as u64 > 64_000_000
            {
                return Err(Error::from(E_INVALIDARG));
            }
            let src = if hdr {
                let mut converter = crate::convert::Converter::new(&dev, desc.Width, desc.Height)?;
                converter.set_hdr(true, white, peak);
                let bgra = converter.screenshot(&src)?;
                desc = d3d::texture_desc(&bgra);
                bgra
            } else {
                src
            };
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            dev.device
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            dev.context.CopyResource(&staging, &src);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            dev.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut pixels = vec![0; (w * h * 4) as usize];
            for (y, row) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
                std::ptr::copy_nonoverlapping(
                    map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                    row.as_mut_ptr(),
                    row.len(),
                );
            }
            dev.context.Unmap(&staging, 0);
            for a in pixels.iter_mut().skip(3).step_by(4) {
                *a = 255;
            }
            Ok(Thumb {
                w,
                h,
                pixels,
                path: PathBuf::new(),
            })
        }
    })();
    let _ = session.Close();
    let _ = pool.Close();
    result
}

fn encode(path: &Path, img: &Thumb) -> Result<()> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
        let enc = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(img.w, img.h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat32bppBGRA {
            return Err(Error::from(E_FAIL));
        }
        frame.WritePixels(img.h, img.w * 4, &img.pixels)?;
        frame.Commit()?;
        enc.Commit()
    }
}

pub fn save(
    target: Target,
    cursor: bool,
    dir: &str,
    name: &str,
) -> std::result::Result<PathBuf, String> {
    let _apt = Apartment::new().map_err(|e| e.to_string())?;
    let img = capture(target, cursor).map_err(|e| e.to_string())?;
    let title = crate::save::sanitize_name(name);
    let (path, part, file) = crate::save::reserve_media(
        &Path::new(dir).join(&title),
        &format!("{title} {}", crate::save::local_stamp()),
        "png",
    )
    .map_err(|e| e.to_string())?;
    drop(file);
    let result = encode(&part, &img)
        .map_err(|e| e.to_string())
        .and_then(|_| crate::save::publish_unique(&part, &path).map_err(|e| e.to_string()));
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

pub fn load(path: PathBuf) -> Result<Thumb> {
    let _apt = Apartment::new()?;
    decode(path, None)
}

// The Library worker already owns a COM apartment. Scale before allocating
// the output buffer, keeping portrait and very thin captures in proportion.
pub(crate) fn decode(path: PathBuf, bounds: Option<(u32, u32)>) -> Result<Thumb> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(
            &HSTRING::from(path.as_os_str()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 || w > 16384 || h > 16384 || w as u64 * h as u64 > 64_000_000 {
            return Err(Error::from(E_INVALIDARG));
        }
        let mut source: IWICBitmapSource = frame.cast()?;
        if let Some((mw, mh)) = bounds
            && (w > mw || h > mh)
        {
            let factor = (mw as f64 / w as f64).min(mh as f64 / h as f64);
            w = ((w as f64 * factor).round() as u32).max(1);
            h = ((h as f64 * factor).round() as u32).max(1);
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(&source, w, h, WICBitmapInterpolationModeFant)?;
            source = scaler.cast()?;
        }
        let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &source)?;
        let mut pixels = vec![0; (w * h * 4) as usize];
        source.CopyPixels(std::ptr::null(), w * 4, &mut pixels)?;
        Ok(Thumb { path, w, h, pixels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_roundtrip_and_library_filter() {
        let _apt = Apartment::new().unwrap();
        let tmp = crate::regression::Temp::new();
        for (w, h) in [(1, 513), (777, 3), (101, 203)] {
            let path = tmp.0.join(format!("{w}.PNG"));
            let pixels = (0..w * h).flat_map(|i| [i as u8, 17, 93, 255]).collect();
            let image = Thumb {
                w,
                h,
                pixels,
                path: path.clone(),
            };
            encode(&path, &image).unwrap();
            let preview = decode(path.clone(), Some((384, 216))).unwrap();
            assert_eq!(
                (preview.w, preview.h),
                match w {
                    1 => (1, 216),
                    777 => (384, 1),
                    _ => (w, h),
                }
            );
            let decoded = load(path).unwrap();
            assert_eq!((decoded.w, decoded.h), (w, h));
            assert_eq!(decoded.pixels, image.pixels);
        }
        std::fs::write(tmp.0.join("partial.png.rbsr-writing"), b"pending").unwrap();
        std::fs::write(tmp.0.join("video.mp4"), b"video").unwrap();
        let rx = crate::library::scan(tmp.0.to_string_lossy().into_owned());
        let crate::library::Scan::Listing(entries) = rx.recv().unwrap() else {
            panic!()
        };
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries
                .iter()
                .filter(|e| crate::library::is_image(&e.path))
                .count(),
            3
        );
        assert!(load(tmp.0.join("video.mp4")).is_err());
        for ev in rx {
            if let crate::library::Scan::Duration(_, p, _) = ev {
                assert!(!crate::library::is_image(&p));
            }
        }
    }
}
