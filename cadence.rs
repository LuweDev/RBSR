//! Explicit opt-in local monitor benchmark. In-memory video only, no audio,
//! no input hooks or cursor movement, no snapshots, files or pixel readback.
//! Swap-chain statistics measure the test patch, not physical cursor updates.
//! See CURSOR-CADENCE.md in the project root for instructions and ETW results.
use super::*;
use std::time::Instant;
use windows::Win32::{Graphics::Gdi::*, System::Com::*, UI::WindowsAndMessaging::*};

unsafe extern "system" fn patch_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, msg, w, l) }
}
struct Patch(HWND);
impl Drop for Patch {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
#[ignore = "Requires explicit opt-in to in-memory monitor capture and an interactive desktop"]
fn desktop_cadence() {
    if std::env::var("RBSR_CADENCE").as_deref() != Ok("monitor") {
        eprintln!("Skipped: enable only for an intentional monitor test.");
        return;
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let mon = d3d::monitors()[0];
        let r = d3d::monitor_rect(mon);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        assert!(GetMonitorInfoW(mon, &mut info.monitorInfo).as_bool());
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        assert!(
            EnumDisplaySettingsW(
                PCWSTR(info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode
            )
            .as_bool()
        );
        let hz = mode.dmDisplayFrequency;
        eprintln!(
            "CADENCE primary {}x{} at {hz}Hz, HDR {:?}",
            mode.dmPelsWidth,
            mode.dmPelsHeight,
            d3d::hdr_info(mon)
        );
        let wc = WNDCLASSW {
            lpszClassName: w!("RBSRCadencePatch"),
            lpfnWndProc: Some(patch_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            hInstance: windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .unwrap()
                .into(),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&wc), 0);
        let win = Patch(
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                wc.lpszClassName,
                w!("RBSR timing test"),
                WS_POPUP | WS_VISIBLE,
                r.left + 20,
                r.top + 20,
                420,
                420,
                None,
                None,
                Some(wc.hInstance),
                None,
            )
            .unwrap(),
        );
        SetWindowPos(
            win.0,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
        .unwrap();
        eprintln!(
            "Patch visible={} hit={}",
            IsWindowVisible(win.0).as_bool(),
            WindowFromPoint(POINT {
                x: r.left + 340,
                y: r.top + 230
            }) == win.0
        );
        let adapter = d3d::adapter_for_monitor(mon).unwrap();
        let dev = d3d::create_device(&adapter, false).unwrap();
        let factory: IDXGIFactory2 = adapter.GetParent().unwrap();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 420,
            Height: 420,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swap = factory
            .CreateSwapChainForHwnd(&dev.device, win.0, &desc, None, None)
            .unwrap();
        let back: ID3D11Texture2D = swap.GetBuffer(0).unwrap();
        let mut rtv = None;
        dev.device
            .CreateRenderTargetView(&back, None, Some(&mut rtv))
            .unwrap();
        let rtv = rtv.unwrap();
        let cfg = VideoConfig {
            fps: 60,
            out_w: 1920,
            out_h: 1080,
            kbps_av1: 16000,
            kbps_h264: 24000,
            quality: 1,
            prefer_av1: true,
            force_h264: false,
            vendor_pref: 1,
            cursor: false,
        };
        let mut v = None;
        let mut step = 0;
        let idle = std::env::var("RBSR_ANIMATE").as_deref() != Ok("1");
        dev.context
            .ClearRenderTargetView(&rtv, &[0.09, 0.12, 0.15, 1.]);
        swap.Present(1, DXGI_PRESENT(0)).ok().unwrap();
        let phases = std::env::var("RBSR_PHASES").unwrap_or("off,dxgi,4,window,dxgi,off".into());
        let seconds = std::env::var("RBSR_SECONDS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(4)
            .clamp(2, 20);
        for phase in phases.split(',') {
            assert!(matches!(
                phase,
                "off" | "dxgi" | "window" | "paused" | "1" | "2" | "3" | "4"
            ));
            if matches!(phase, "off" | "dxgi" | "window")
                || v.as_ref()
                    .is_some_and(|p: &VideoPipeline| matches!(p.target, Target::Window(_)))
            {
                drop(v.take());
            }
            if phase == "dxgi" {
                compare_dxgi(mon, seconds);
                continue;
            }
            if phase != "off" {
                if v.is_none() {
                    let target = if phase == "window" {
                        Target::Window(win.0)
                    } else {
                        Target::Monitor(mon)
                    };
                    let new = VideoPipeline::start(target, &cfg, Arc::new(Ring::new(64))).unwrap();
                    {
                        let c = new.shared.cap.lock().unwrap();
                        let session = c.session.as_ref().unwrap();
                        eprintln!(
                            "CADENCE cursor={:?} interval_100ns={:?}",
                            session.IsCursorCaptureEnabled(),
                            session.MinUpdateInterval().map(|t| t.duration)
                        );
                    }
                    v = Some(new);
                }
                let pipe = v.as_ref().unwrap();
                pipe.shared.probe_batch.store(
                    phase.parse::<usize>().unwrap_or(BATCH).clamp(1, BATCH),
                    Relaxed,
                );
                pipe.set_paused(phase == "paused");
            }
            eprintln!("BEGIN {phase} {:.4}", qpc_now() as f64 / qpc_freq() as f64);
            for duration in [Duration::from_millis(650), Duration::from_secs(seconds)] {
                let read = || {
                    v.as_ref()
                        .map(|p| {
                            let c = &p.shared.counters;
                            [
                                &c.delivered,
                                &c.captured,
                                &c.encoded,
                                &c.repeated,
                                &c.dropped_no_slot,
                            ]
                            .map(|a| a.load(Relaxed))
                        })
                        .unwrap_or_default()
                };
                let before = read();
                let start = Instant::now();
                let mut last_time = start;
                let mut last_stat: Option<DXGI_FRAME_STATISTICS> = None;
                let mut intervals = Vec::with_capacity(6000);
                let (mut refresh, mut presents, mut missed, mut jumps, mut errors) =
                    (0, 0, 0, 0, 0);
                while start.elapsed() < duration {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    if idle {
                        std::thread::sleep(Duration::from_millis(8));
                        continue;
                    }
                    step = (step + 1) % 32;
                    let level = 0.1 + (step as f32 - 16.).abs() / 255.;
                    dev.context
                        .ClearRenderTargetView(&rtv, &[level, 0.12, 0.15, 1.]);
                    swap.Present(1, DXGI_PRESENT(0)).ok().unwrap();
                    let now = Instant::now();
                    intervals.push((now - last_time).as_secs_f64() * 1000.);
                    last_time = now;
                    let mut s = DXGI_FRAME_STATISTICS::default();
                    if swap.GetFrameStatistics(&mut s).is_ok() {
                        if let Some(old) = last_stat {
                            let dr = s.PresentRefreshCount.wrapping_sub(old.PresentRefreshCount);
                            let dp = s.PresentCount.wrapping_sub(old.PresentCount);
                            if dr < 1000 && dp < 1000 {
                                refresh += dr;
                                presents += dp;
                                missed += dr.saturating_sub(dp);
                                if dr > 1 {
                                    jumps += 1;
                                }
                            } else {
                                errors += 1;
                            }
                        }
                        last_stat = Some(s);
                    } else {
                        last_stat = None;
                        errors += 1;
                    }
                }
                if duration.as_secs() == 0 {
                    continue;
                }
                let elapsed = start.elapsed().as_secs_f64();
                let after = read();
                let counters: [u64; 5] =
                    std::array::from_fn(|i| after[i].saturating_sub(before[i]));
                if idle {
                    eprintln!(
                        "STILL {phase} end={:.4} {elapsed:.3}s capture={counters:?}",
                        qpc_now() as f64 / qpc_freq() as f64
                    );
                    continue;
                }
                intervals.sort_by(f64::total_cmp);
                let n = intervals.len();
                let slow = intervals.iter().filter(|&&t| t > 1500. / hz as f64).count();
                eprintln!(
                    "RESULT {phase} {:.2}s app={:.1}Hz p99={:.2}ms max={:.2}ms slow={slow} refresh={refresh} presents={presents} missing={missed} jumps={jumps} errors={errors} capture={counters:?}",
                    elapsed,
                    n as f64 / elapsed,
                    intervals[n * 99 / 100],
                    intervals[n - 1]
                );
            }
        }
        drop(v);
    }
}

// Compare just the DXGI capture path with WGC. Never map the image or read
// pointer coordinates. While the surface is held, Windows can accumulate updates.
fn compare_dxgi(mon: HMONITOR, seconds: u64) {
    unsafe {
        let adapter = d3d::adapter_for_monitor(mon).unwrap();
        let dev = d3d::create_device(&adapter, false).unwrap();
        let mut i = 0;
        let output: IDXGIOutput5 = loop {
            let o = adapter.EnumOutputs(i).unwrap();
            if o.GetDesc().unwrap().Monitor == mon {
                break o.cast().unwrap();
            }
            i += 1;
        };
        let dupl = output
            .DuplicateOutput1(
                &dev.device,
                0,
                &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM],
            )
            .unwrap();
        let desc = dupl.GetDesc();
        let mut held = false;
        eprintln!(
            "BEGIN dxgi {:.4} {}x{} format={:?}",
            qpc_now() as f64 / qpc_freq() as f64,
            desc.ModeDesc.Width,
            desc.ModeDesc.Height,
            desc.ModeDesc.Format
        );
        for duration in [Duration::from_millis(650), Duration::from_secs(seconds)] {
            let (mut video, mut visible, mut pointer, mut total) = (0, 0, 0, 0);
            let start = Instant::now();
            let mut index = 0;
            while start.elapsed() < duration {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                if held {
                    dupl.ReleaseFrame().unwrap();
                    held = false;
                }
                let mut frame = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                match dupl.AcquireNextFrame(0, &mut frame, &mut resource) {
                    Ok(()) => {
                        held = true;
                        total += 1;
                        if frame.LastPresentTime != 0 {
                            video += 1;
                        }
                        if frame.LastMouseUpdateTime != 0 {
                            pointer += 1;
                            if frame.PointerPosition.Visible.as_bool() {
                                visible += 1;
                            }
                        }
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                    Err(e) => panic!("DXGI acquisition failed {e}"),
                }
                drop(resource);
                index += 1;
                std::thread::sleep(
                    Duration::from_secs_f64(index as f64 / 60.).saturating_sub(start.elapsed()),
                );
            }
            if duration.as_secs() > 0 {
                eprintln!(
                    "STILL dxgi end={:.4} surface={total} updates={video} pointer={pointer} visible={visible}",
                    qpc_now() as f64 / qpc_freq() as f64
                );
            }
        }
        if held {
            dupl.ReleaseFrame().unwrap();
        }
    }
}
