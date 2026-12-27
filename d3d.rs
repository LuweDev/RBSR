//! Direct3D 11 devices, adapters and display information.

use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::*;

#[derive(Clone)]
pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub vendor: u32,
    pub adapter_name: String,
}

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;

pub fn factory() -> Result<IDXGIFactory6> {
    unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
}

/// The adapter that drives a monitor, or the first hardware adapter.
pub fn adapter_for_monitor(mon: HMONITOR) -> Result<IDXGIAdapter1> {
    let f = factory()?;
    let mut first: Option<IDXGIAdapter1> = None;
    unsafe {
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            i += 1;
            let Ok(d) = a.GetDesc1() else { continue };
            if (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            if first.is_none() {
                first = Some(a.clone());
            }
            let mut j = 0;
            while let Ok(o) = a.EnumOutputs(j) {
                j += 1;
                if let Ok(od) = o.GetDesc() {
                    if od.Monitor == mon {
                        return Ok(a);
                    }
                }
            }
        }
    }
    first.ok_or_else(|| Error::new(E_FAIL, "no GPU adapter"))
}

pub fn create_device(adapter: &IDXGIAdapter1, video: bool) -> Result<Device> {
    let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    if video {
        flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    }
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device: ID3D11Device = device.unwrap();
        let context = context.unwrap();
        // Several threads use this device (capture callback, UI, media engine): make the immediate context safe.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let d = adapter.GetDesc1()?;
        Ok(Device {
            device,
            context,
            vendor: d.VendorId,
            adapter_name: crate::util::from_wide(&d.Description),
        })
    }
}

pub fn monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, p: LPARAM) -> BOOL {
        unsafe { (*(p.0 as *mut Vec<HMONITOR>)).push(m) };
        TRUE
    }
    let mut v: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    // Primary first.
    v.sort_by_key(|m| {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = GetMonitorInfoW(*m, &mut mi);
        }
        if mi.dwFlags & 1 != 0 {
            0
        } else {
            1 + (mi.rcMonitor.left as i64 + 100000) as u64
        }
    });
    v
}

pub fn monitor_rect(m: HMONITOR) -> RECT {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(m, &mut mi);
    }
    mi.rcMonitor
}

thread_local! {
    static FACTORY: std::cell::RefCell<Option<IDXGIFactory6>> = const { std::cell::RefCell::new(None) };
}

/// This thread's DXGI factory, made again only when the display setup changed since (an output added or removed,
/// HDR switched on or off: DXGI then reports the factory as no longer current). `hdr_info` runs every few seconds
/// while recording; a new factory each time also re-enumerated every adapter.
fn current_factory() -> Option<IDXGIFactory6> {
    FACTORY.with(|c| {
        let mut c = c.borrow_mut();
        if !c
            .as_ref()
            .is_some_and(|f| unsafe { f.IsCurrent() }.as_bool())
        {
            *c = factory().ok();
        }
        c.clone()
    })
}

/// HDR state of a monitor: (hdr_on, sdr_white_nits, peak_nits).
pub fn hdr_info(mon: HMONITOR) -> (bool, f32, f32) {
    let mut hdr = false;
    let mut white = 80.0f32;
    let mut peak = 1000.0f32;
    unsafe {
        // Peak luminance and colour space from DXGI.
        if let Some(f) = current_factory() {
            let mut i = 0;
            'outer: while let Ok(a) = f.EnumAdapters1(i) {
                i += 1;
                let mut j = 0;
                while let Ok(o) = a.EnumOutputs(j) {
                    j += 1;
                    if let Ok(o6) = o.cast::<IDXGIOutput6>() {
                        if let Ok(d) = o6.GetDesc1() {
                            if d.Monitor == mon {
                                hdr = d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                                if d.MaxLuminance > 100.0 {
                                    peak = d.MaxLuminance;
                                }
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        // The white level below only matters on an HDR display, and this runs every few seconds while recording.
        if !hdr {
            return (false, white, peak);
        }
        // SDR white level ("SDR content brightness") from the display configuration.
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
            let dev_name = crate::util::from_wide(&mi.szDevice);
            let mut np = 0u32;
            let mut nm = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) == ERROR_SUCCESS
            {
                let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
                let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
                if QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut np,
                    paths.as_mut_ptr(),
                    &mut nm,
                    modes.as_mut_ptr(),
                    None,
                ) == ERROR_SUCCESS
                {
                    for p in &paths[..np as usize] {
                        let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                        src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
                        src.header.size =
                            std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
                        src.header.adapterId = p.sourceInfo.adapterId;
                        src.header.id = p.sourceInfo.id;
                        if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                            continue;
                        }
                        if crate::util::from_wide(&src.viewGdiDeviceName) != dev_name {
                            continue;
                        }
                        let mut wl = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
                        wl.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
                        wl.header.size =
                            std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
                        wl.header.adapterId = p.targetInfo.adapterId;
                        wl.header.id = p.targetInfo.id;
                        if DisplayConfigGetDeviceInfo(&mut wl.header) == 0 && wl.SDRWhiteLevel > 0 {
                            white = wl.SDRWhiteLevel as f32 / 1000.0 * 80.0;
                        }
                        break;
                    }
                }
            }
        }
    }
    (hdr, white, peak.max(white * 1.5))
}

pub fn texture_desc(t: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut d) };
    d
}

pub fn create_tex(
    dev: &ID3D11Device,
    w: u32,
    h: u32,
    fmt: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
    misc: D3D11_RESOURCE_MISC_FLAG,
) -> Result<ID3D11Texture2D> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc.0 as u32,
    };
    let mut t = None;
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut t))? };
    Ok(t.unwrap())
}

pub fn compile_shader(src: &str, entry: &str, target: &str) -> Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::*;
    let entry_c = std::ffi::CString::new(entry).unwrap();
    let target_c = std::ffi::CString::new(target).unwrap();
    let mut blob = None;
    let mut err = None;
    let r = unsafe {
        D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            s!("ir"),
            None,
            None,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut err),
        )
    };
    if let Err(e) = r {
        let msg = err
            .map(|b: ID3DBlob| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    b.GetBufferPointer() as *const u8,
                    b.GetBufferSize(),
                ))
                .into_owned()
            })
            .unwrap_or_default();
        crate::log!("shader {entry} compile failed: {msg}");
        return Err(e);
    }
    let b = blob.unwrap();
    Ok(unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    })
}
