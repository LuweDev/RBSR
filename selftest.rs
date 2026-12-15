//! `--selftest <secs> <dir>`: record, save and decode a clip. Results go to the log.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::*;

use crate::config::{CaptureMode, Settings};
use crate::engine::{self, Cmd, Event};
use crate::util::qpc_now;

pub fn run(secs: u32, dir: &str, extra: &[String]) -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut s = Settings::load();
    s.mode = CaptureMode::Everything;
    s.save_dir = dir.to_string();
    for e in extra {
        match e.as_str() {
            "h264" => s.codec = crate::config::CodecPref::H264,
            "av1" => s.codec = crate::config::CodecPref::Av1,
            "30" => s.fps = 30,
            "native" => s.resolution = crate::config::Resolution::Native,
            "1080" => s.resolution = crate::config::Resolution::P1080,
            "alldesk" => s.all_desktop_audio = true,
            "nomic" => s.mic_device = String::new(),
            "window" => {
                // Record the foreground window as a game (benchmarks window capture against the monitor).
                s.mode = CaptureMode::Games;
                s.include_apps = vec!["powershell.exe".into()];
            }
            _ => {}
        }
    }
    let _ = std::fs::create_dir_all(dir);
    log!("selftest: {secs}s into {dir} {:?}", extra);
    let mut e = engine::start(s, HWND::default());
    e.send(Cmd::Foreground(unsafe { GetForegroundWindow() }));
    let t0 = Instant::now();
    let fail_at = extra.iter().any(|e| e == "fail").then_some(secs as u64 / 2);
    while t0.elapsed() < Duration::from_secs(secs as u64) {
        std::thread::sleep(Duration::from_secs(1));
        if extra.iter().any(|e| e == "stall") && t0.elapsed().as_secs() == 4 {
            log!("selftest: holding the audio thread up for 10 s");
            crate::audio::TEST_STALL_SECS.store(10, std::sync::atomic::Ordering::Relaxed);
        }
        if fail_at == Some(t0.elapsed().as_secs()) {
            log!("selftest: simulating an encoder failure");
            e.send(Cmd::TestFail);
        }
        let st = e.status();
        log!(
            "selftest t={:.0}s rec={} target='{}' buffered={:.1}s ram={} kbps={:.0} {} {} {}x{}@{} err='{}'",
            t0.elapsed().as_secs_f64(),
            st.recording,
            st.target,
            st.buffered_secs,
            st.ram_used,
            st.kbps,
            st.codec,
            st.encoder,
            st.size.0,
            st.size.1,
            st.fps,
            st.error
        );
    }
    let want = (secs as f64 - 3.0).max(2.0);
    e.send(Cmd::Save {
        secs: Some(want),
        end_qpc: qpc_now(),
    });
    let mut ok = false;
    let t1 = Instant::now();
    'wait: while t1.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
        for ev in e.take_events() {
            match ev {
                Event::Saved { path, secs: got } => {
                    log!(
                        "selftest: saved {} ({got:.2}s, asked {want:.1}s) in {:.0} ms",
                        path.display(),
                        t1.elapsed().as_secs_f64() * 1000.0
                    );
                    ok = verify(&path);
                    break 'wait;
                }
                Event::SaveFailed(m) => {
                    log!("selftest: SAVE FAILED {m}");
                    break 'wait;
                }
            }
        }
    }
    e.shutdown();
    log!("selftest: {}", if ok { "PASS" } else { "FAIL" });
    ok
}

pub fn verify(path: &std::path::Path) -> bool {
    unsafe {
        if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
            return false;
        }
        let url = HSTRING::from(path.as_os_str());
        let mut attrs = None;
        let _ = MFCreateAttributes(&mut attrs, 1);
        let mut _keep = None;
        // Decode on the GPU, as players do: Windows' hardware decoders are stricter than its software ones.
        {
            if let Some(&mon) = crate::d3d::monitors().first() {
                if let Ok(d) = crate::d3d::adapter_for_monitor(mon)
                    .and_then(|a| crate::d3d::create_device(&a, true))
                {
                    let mut token = 0u32;
                    let mut m = None;
                    if MFCreateDXGIDeviceManager(&mut token, &mut m).is_ok() {
                        let m = m.unwrap();
                        let _ = m.ResetDevice(&d.device, token);
                        if let Some(a) = attrs.as_ref() {
                            let _ = a.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &m);
                        }
                        _keep = Some((m, d));
                    }
                }
            }
        }
        let r = match MFCreateSourceReaderFromURL(&url, attrs.as_ref()) {
            Ok(r) => r,
            Err(e) => {
                log!("selftest: cannot open clip: {e}");
                return false;
            }
        };
        // Duration.
        if let Ok(pv) =
            r.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        {
            let d = pv.Anonymous.Anonymous.Anonymous.uhVal;
            log!("selftest: container duration {:.3}s", d as f64 / 1e7);
        }
        // Streams.
        let mut audio_idx = Vec::new();
        let mut i = 0u32;
        loop {
            let Ok(mt) = r.GetNativeMediaType(i, 0) else {
                break;
            };
            let major = mt.GetGUID(&MF_MT_MAJOR_TYPE).unwrap_or_default();
            let sub = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let kind = if major == MFMediaType_Video {
                "video"
            } else if major == MFMediaType_Audio {
                "audio"
            } else {
                "other"
            };
            let sel = r
                .GetStreamSelection(i)
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let nm = r
                .GetPresentationAttribute(i, &MF_SD_STREAM_NAME)
                .ok()
                .map(|pv| {
                    let p = pv.Anonymous.Anonymous.Anonymous.pwszVal;
                    if p.is_null() {
                        String::new()
                    } else {
                        p.to_string().unwrap_or_default()
                    }
                })
                .unwrap_or_default();
            log!("selftest: stream {i} {kind} '{nm}' subtype {sub:?} selected={sel}");
            if kind == "audio" {
                audio_idx.push(i);
            }
            i += 1;
        }
        // Decode video to NV12 and count frames; also count audio samples on the first audio stream.
        let out = MFCreateMediaType().unwrap();
        let _ = out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
        if let Err(e) =
            r.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &out)
        {
            log!("selftest: no decoder for the video: {e}");
            return false;
        }
        let _ = r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        let _ = r.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true);
        let (mut frames, mut first, mut last, mut errors) = (0u32, -1i64, 0i64, 0u32);
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample = None;
            if r.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample),
            )
            .is_err()
            {
                errors += 1;
                break;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                errors += 1;
                break;
            }
            if sample.is_some() {
                frames += 1;
                if first < 0 {
                    first = ts;
                }
                last = ts;
            }
        }
        log!(
            "selftest: decoded {frames} video frames, first ts {:.3}s, last {:.3}s, errors {errors}",
            first as f64 / 1e7,
            last as f64 / 1e7
        );
        // Seek, then decode a few frames: a clip a player can't seek in shows up here as missing frames.
        for t in [1.0f64, 3.3, 5.7] {
            let pv =
                windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from((t * 1e7) as i64);
            if let Err(e) = r.SetCurrentPosition(&GUID::zeroed(), &pv) {
                log!("selftest: seek to {t}s failed: {e}");
                continue;
            }
            let mut got = Vec::new();
            for _ in 0..20 {
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                if r.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .is_err()
                    || flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32
                        != 0
                {
                    got.push(format!("flags {flags:#x}"));
                    break;
                }
                if sample.is_some() {
                    got.push(format!("{:.3}", ts as f64 / 1e7));
                }
            }
            log!("selftest: after seek to {t}s: {}", got.join(" "));
        }
        for &ai in &audio_idx {
            let Ok(r) = MFCreateSourceReaderFromURL(&url, attrs.as_ref()) else {
                return false;
            };
            let _ = r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            let _ = r.SetStreamSelection(ai, true);
            let pcm = MFCreateMediaType().unwrap();
            let _ = pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
            let _ = pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float);
            if let Err(e) = r.SetCurrentMediaType(ai, None, &pcm) {
                log!("selftest: no AAC decoder: {e}");
            }
            let (mut asamples, mut alast, mut peak, mut sq, mut cnt) =
                (0u32, 0i64, 0f32, 0f64, 0f64);
            loop {
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample = None;
                if r.ReadSample(
                    ai,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .is_err()
                {
                    break;
                }
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0
                {
                    break;
                }
                if let Some(smp) = sample {
                    asamples += 1;
                    alast = ts;
                    if let Ok(buf) = smp.ConvertToContiguousBuffer() {
                        let mut ptr = std::ptr::null_mut();
                        let mut len = 0u32;
                        if buf.Lock(&mut ptr, None, Some(&mut len)).is_ok() {
                            let f = std::slice::from_raw_parts(ptr as *const f32, len as usize / 4);
                            for v in f {
                                peak = peak.max(v.abs());
                                sq += (*v as f64) * (*v as f64);
                                cnt += 1.0;
                            }
                            let _ = buf.Unlock();
                        }
                    }
                }
            }
            log!(
                "selftest: audio track {ai}: samples {asamples}, last ts {:.3}s, peak {:.3}, rms {:.4}",
                alast as f64 / 1e7,
                peak,
                (sq / cnt.max(1.0)).sqrt()
            );
        }
        frames > 10 && errors == 0
    }
}
