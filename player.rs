//! Clip playback with the Media Foundation media engine into a D3D11 texture.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::core::*;

#[implement(IMFMediaEngineNotify)]
struct Notify;

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, _event: u32, _p1: usize, _p2: u32) -> Result<()> {
        Ok(())
    }
}

pub struct Player {
    engine: IMFMediaEngine,
    _manager: IMFDXGIDeviceManager,
    dev: ID3D11Device,
    pub texture: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, u32, u32)>,
    /// Presentation time of the frame in `texture`.
    shown_pts: Option<i64>,
    /// Seconds of decode lead-in at the start of the file that the clip's edit list hides.
    ///
    /// A clip starts on the key frame before the requested start, and the edit list skips the frames up to it.
    /// Media Foundation's MP4 source ignores edit lists: it played those frames too (a 30 s clip ran for 31 s and
    /// the time read 0:31 / 0:30). The player applies the edit itself: playback starts at the lead-in's end, and
    /// times, seeks and the duration are all on the clip's own timeline.
    lead_in: f64,
    /// Waiting to jump past the lead-in (the source must load first).
    start_pending: bool,
}

impl Player {
    pub fn open(dev: &ID3D11Device, path: &std::path::Path) -> Result<Player> {
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        }
        let r = Self::open_inner(dev, path);
        if r.is_err() {
            // No Player to drop: balance the MFStartup here.
            unsafe {
                let _ = MFShutdown();
            }
        }
        r
    }

    fn open_inner(dev: &ID3D11Device, path: &std::path::Path) -> Result<Player> {
        unsafe {
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(dev, token)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4)?;
            let attrs = attrs.unwrap();
            let notify: IMFMediaEngineNotify = Notify.into();
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
            let engine = factory.CreateInstance(0, &attrs)?;
            let lead_in = edit_lead_in(path).unwrap_or(0.0);
            let url = BSTR::from(path.to_string_lossy().as_ref());
            engine.SetSource(&url)?;
            engine.Play()?;
            Ok(Player {
                engine,
                _manager: manager,
                dev: dev.clone(),
                texture: None,
                shown_pts: None,
                lead_in,
                start_pending: lead_in > 0.0,
            })
        }
    }

    /// Copies the current frame into our texture if a new one is due. Returns true if the texture changed.
    pub fn update(&mut self) -> bool {
        unsafe {
            if self.start_pending {
                // Seekable once the source has loaded (the duration is known): skip the lead-in, and show none of
                // its frames meanwhile.
                if !self.engine.GetDuration().is_finite() {
                    return false;
                }
                self.start_pending = false;
                let _ = self.engine.SetCurrentTime(self.lead_in);
                self.shown_pts = None;
            }
            let Ok(pts) = self.engine.OnVideoStreamTick() else {
                return false;
            };
            // A lead-in frame still queued from before the jump past it: not part of the clip.
            if self.lead_in > 0.0 && (pts as f64) / 1e7 < self.lead_in - 0.001 {
                return false;
            }
            // Same frame as last time (paused, or drawn faster than the video's rate): nothing to copy.
            if self.shown_pts == Some(pts) && self.texture.is_some() {
                return false;
            }
            let (mut w, mut h) = (0u32, 0u32);
            if self
                .engine
                .GetNativeVideoSize(Some(&mut w), Some(&mut h))
                .is_err()
                || w == 0
                || h == 0
            {
                return false;
            }
            let need = match &self.texture {
                Some((_, _, tw, th)) => *tw != w || *th != h,
                None => true,
            };
            if need {
                let Ok(t) = crate::d3d::create_tex(
                    &self.dev,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                    D3D11_RESOURCE_MISC_FLAG(0),
                ) else {
                    return false;
                };
                let mut srv = None;
                if self
                    .dev
                    .CreateShaderResourceView(&t, None, Some(&mut srv))
                    .is_err()
                {
                    return false;
                }
                self.texture = Some((t, srv.unwrap(), w, h));
            }
            let (t, _, w, h) = self.texture.as_ref().unwrap();
            let dst = RECT {
                left: 0,
                top: 0,
                right: *w as i32,
                bottom: *h as i32,
            };
            let ok = self.engine.TransferVideoFrame(t, None, &dst, None).is_ok();
            if ok {
                self.shown_pts = Some(pts);
            }
            ok
        }
    }

    pub fn playing(&self) -> bool {
        unsafe { !self.engine.IsPaused().as_bool() && !self.engine.IsEnded().as_bool() }
    }
    pub fn toggle(&self) {
        unsafe {
            if self.engine.IsEnded().as_bool() {
                let _ = self.engine.SetCurrentTime(self.lead_in);
                let _ = self.engine.Play();
            } else if self.engine.IsPaused().as_bool() {
                let _ = self.engine.Play();
            } else {
                let _ = self.engine.Pause();
            }
        }
    }
    /// Position on the clip's timeline.
    pub fn time(&self) -> f64 {
        if self.start_pending {
            return 0.0;
        }
        let t = unsafe { self.engine.GetCurrentTime() } - self.lead_in;
        t.clamp(0.0, self.duration())
    }
    /// The clip's length (what the file says, without the lead-in).
    pub fn duration(&self) -> f64 {
        let d = unsafe { self.engine.GetDuration() };
        if d.is_finite() {
            (d - self.lead_in).max(0.0)
        } else {
            0.0
        }
    }
    pub fn seek(&self, t: f64) {
        unsafe {
            let _ = self
                .engine
                .SetCurrentTime(self.lead_in + t.clamp(0.0, self.duration()));
        }
    }
    pub fn set_muted(&self, m: bool) {
        unsafe {
            let _ = self.engine.SetMuted(m);
        }
    }
    pub fn set_volume(&self, v: f32) {
        unsafe {
            let _ = self.engine.SetVolume(v.clamp(0.0, 1.0) as f64);
        }
    }
    pub fn muted(&self) -> bool {
        unsafe { self.engine.GetMuted().as_bool() }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
            // Balances the MFStartup in open().
            let _ = MFShutdown();
        }
    }
}

/// Seconds the video track's edit list skips at the start (the clip's decode lead-in), read from the moov at the
/// front of the file (RBSR writes moov first, video track first). None if there is no such edit.
fn edit_lead_in(path: &std::path::Path) -> Option<f64> {
    use std::io::Read;
    let mut buf = vec![0u8; 16 * 1024];
    let n = std::fs::File::open(path).ok()?.read(&mut buf).ok()?;
    let b = &buf[..n];
    let find = |tag: &[u8; 4]| b.windows(4).position(|w| w == tag);
    let be32 = |o: usize| -> Option<u64> {
        Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?) as u64)
    };
    let be64 =
        |o: usize| -> Option<u64> { Some(u64::from_be_bytes(b.get(o..o + 8)?.try_into().ok()?)) };
    // The first elst and mdhd both belong to the first track; check it is the video track's edit list by the
    // handler that follows.
    let elst = find(b"elst")?;
    let mdhd = find(b"mdhd")?;
    let hdlr = find(b"hdlr")?;
    if !(elst < mdhd && mdhd < hdlr) || b.get(hdlr + 12..hdlr + 16)? != b"vide" {
        return None;
    }
    let ver = *b.get(elst + 4)?;
    let count = be32(elst + 8)?;
    let mut o = elst + 12;
    let mut media_time = None;
    for _ in 0..count.min(4) {
        let mt = if ver == 1 {
            let mt = be64(o + 8)? as i64;
            o += 20;
            mt
        } else {
            let mt = be32(o + 4)? as u32 as i32 as i64;
            o += 12;
            mt
        };
        // -1 is an empty edit (a delay), not a skip.
        if mt >= 0 {
            media_time = Some(mt as u64);
            break;
        }
    }
    let mver = *b.get(mdhd + 4)?;
    let ts = if mver == 1 {
        be32(mdhd + 8 + 16)?
    } else {
        be32(mdhd + 8 + 8)?
    };
    let mt = media_time?;
    if ts == 0 || mt == 0 {
        return None;
    }
    let secs = mt as f64 / ts as f64;
    // A lead-in is at most a GOP or so; anything odd is ignored rather than skipping real footage.
    (secs > 0.0 && secs < 30.0).then_some(secs)
}

/// `--seektest <clip>`: plays a clip and seeks around it the way clicks on the timeline do, logging any seek after
/// which no new frame arrives.
pub fn seek_test(path: &std::path::Path) -> bool {
    use std::time::{Duration, Instant};
    let Some(&mon) = crate::d3d::monitors().first() else {
        return false;
    };
    let Ok(adapter) = crate::d3d::adapter_for_monitor(mon) else {
        return false;
    };
    let Ok(dev) = crate::d3d::create_device(&adapter, true) else {
        return false;
    };
    let mut p = match Player::open(&dev.device, path) {
        Ok(p) => p,
        Err(e) => {
            crate::log!("seektest: open failed: {e}");
            return false;
        }
    };
    let pump = |p: &mut Player, ms: u64| -> u32 {
        let t0 = Instant::now();
        let mut n = 0;
        while t0.elapsed() < Duration::from_millis(ms) {
            if p.update() {
                n += 1;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        n
    };
    let f0 = pump(&mut p, 3000);
    let dur = p.duration();
    crate::log!(
        "seektest: duration {dur:.2}s, {f0} frames in the first 3 s, now {:.2}s, err {:?}",
        p.time(),
        unsafe { p.engine.GetError().ok().map(|e| e.GetErrorCode()) }
    );
    let mut seed = 0x2545F491u64;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % 10_000) as f64 / 10_000.0
    };
    let mut bad = 0;
    for i in 0..40 {
        // Every fourth round clicks three times in quick succession.
        let burst = if i % 4 == 3 { 3 } else { 1 };
        let mut t = 0.0;
        for _ in 0..burst {
            t = rnd() * (dur - 0.5).max(0.0);
            p.seek(t);
            pump(&mut p, 120);
        }
        let frames = pump(&mut p, 1500);
        let now = p.time();
        // Still screens are recorded as long-held frames, so time moving on is the test, not the frame count.
        let ok = now > t + 0.5;
        if !ok {
            bad += 1;
        }
        crate::log!(
            "seektest: {i:2} seek to {t:7.2}s x{burst}: {frames} frames, now {now:7.2}s, playing {}{}",
            p.playing(),
            if ok { "" } else { "  STUCK" }
        );
    }
    crate::log!("seektest: {bad} stuck of 40");
    bad == 0
}

/// `--playloop <clip> <n>`: opens, plays, seeks and closes a clip n times, for finding leaks in playback.
pub fn play_loop(path: &std::path::Path, n: u32) -> bool {
    use std::time::Duration;
    let Some(&mon) = crate::d3d::monitors().first() else {
        return false;
    };
    let Ok(adapter) = crate::d3d::adapter_for_monitor(mon) else {
        return false;
    };
    let Ok(dev) = crate::d3d::create_device(&adapter, true) else {
        return false;
    };
    for i in 0..n {
        let Ok(mut p) = Player::open(&dev.device, path) else {
            return false;
        };
        for k in 0..60 {
            p.update();
            if k == 20 {
                p.seek(p.duration() * 0.7);
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        drop(p);
        crate::log!("playloop: {i}");
    }
    true
}
