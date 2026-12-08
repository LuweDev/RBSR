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
            let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4)?;
            let attrs = attrs.unwrap();
            let notify: IMFMediaEngineNotify = Notify.into();
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
            let engine = factory.CreateInstance(0, &attrs)?;
            let url = BSTR::from(path.to_string_lossy().as_ref());
            engine.SetSource(&url)?;
            engine.Play()?;
            Ok(Player { engine, _manager: manager, dev: dev.clone(), texture: None, shown_pts: None })
        }
    }

    /// Copies the current frame into our texture if a new one is due. Returns true if the texture changed.
    pub fn update(&mut self) -> bool {
        unsafe {
            let Ok(pts) = self.engine.OnVideoStreamTick() else { return false };
            // Same frame as last time (paused, or drawn faster than the video's rate): nothing to copy.
            if self.shown_pts == Some(pts) && self.texture.is_some() {
                return false;
            }
            let (mut w, mut h) = (0u32, 0u32);
            if self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)).is_err() || w == 0 || h == 0 {
                return false;
            }
            let need = match &self.texture {
                Some((_, _, tw, th)) => *tw != w || *th != h,
                None => true,
            };
            if need {
                let Ok(t) = crate::d3d::create_tex(&self.dev, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_FLAG(0)) else { return false };
                let mut srv = None;
                if self.dev.CreateShaderResourceView(&t, None, Some(&mut srv)).is_err() {
                    return false;
                }
                self.texture = Some((t, srv.unwrap(), w, h));
            }
            let (t, _, w, h) = self.texture.as_ref().unwrap();
            let dst = RECT { left: 0, top: 0, right: *w as i32, bottom: *h as i32 };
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
