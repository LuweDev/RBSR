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
}

impl Player {
    pub fn open(dev: &ID3D11Device, path: &std::path::Path) -> Result<Player> {
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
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
            let url = BSTR::from(path.to_string_lossy().as_ref());
            engine.SetSource(&url)?;
            engine.Play()?;
            Ok(Player {
                engine,
                _manager: manager,
                dev: dev.clone(),
                texture: None,
                shown_pts: None,
            })
        }
    }

    /// Copies the current frame into our texture if a new one is due. Returns true if the texture changed.
    pub fn update(&mut self) -> bool {
        unsafe {
            let Ok(pts) = self.engine.OnVideoStreamTick() else {
                return false;
            };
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
                let _ = self.engine.SetCurrentTime(0.0);
                let _ = self.engine.Play();
            } else if self.engine.IsPaused().as_bool() {
                let _ = self.engine.Play();
            } else {
                let _ = self.engine.Pause();
            }
        }
    }
    pub fn time(&self) -> f64 {
        unsafe { self.engine.GetCurrentTime() }
    }
    pub fn duration(&self) -> f64 {
        let d = unsafe { self.engine.GetDuration() };
        if d.is_finite() { d } else { 0.0 }
    }
    pub fn seek(&self, t: f64) {
        unsafe {
            let _ = self.engine.SetCurrentTime(t.clamp(0.0, self.duration()));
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
