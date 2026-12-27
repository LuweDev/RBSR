//! Safe wrapper over the vendor encoders in native/shim.cpp.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D11::*;
use windows::core::Interface;

use crate::d3d::{VENDOR_AMD, VENDOR_INTEL, VENDOR_NVIDIA};
use crate::ffi::*;
use crate::ring::Codec;

pub type Sink = Box<dyn FnMut(&[u8], bool, u64) + Send>;

struct Ctx {
    sink: Sink,
}

unsafe extern "C" fn on_packet(
    user: *mut c_void,
    data: *const u8,
    size: usize,
    key: i32,
    idx: u64,
) {
    let ctx = unsafe { &mut *(user as *mut Ctx) };
    let bytes = unsafe { std::slice::from_raw_parts(data, size) };
    (ctx.sink)(bytes, key != 0, idx);
}

pub struct Encoder {
    h: *mut c_void,
    _ctx: Box<Ctx>,
    pub codec: Codec,
    pub pipelined: bool,
    pub vendor_name: &'static str,
    // The encoder registers these textures without holding references: keep them (and the device) alive.
    _pool: Vec<ID3D11Texture2D>,
    _dev: ID3D11Device,
}
unsafe impl Send for Encoder {}

pub struct EncParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps_av1: u32,
    pub kbps_h264: u32,
    pub gop: u32,
    pub quality: i32,
    pub prefer_av1: bool,
    pub force_h264: bool,
    pub pipeline: bool,
}

pub fn vendor_name(v: i32) -> &'static str {
    match v {
        1 => "NVIDIA NVENC",
        2 => "AMD AMF",
        3 => "Intel Quick Sync",
        _ => "?",
    }
}

impl Encoder {
    /// Tries the device's own vendor first (or the user's choice), AV1 then H.264.
    pub fn create(
        dev: &ID3D11Device,
        adapter_vendor: u32,
        pref_vendor: i32,
        p: &EncParams,
        pool: &[ID3D11Texture2D],
        mut make_sink: impl FnMut(Codec) -> Sink,
    ) -> Result<Encoder, String> {
        let own = match adapter_vendor {
            VENDOR_NVIDIA => 1,
            VENDOR_AMD => 2,
            VENDOR_INTEL => 3,
            _ => 0,
        };
        let mut vendors = Vec::new();
        if pref_vendor != 0 {
            vendors.push(pref_vendor);
        }
        if own != 0 && !vendors.contains(&own) {
            vendors.push(own);
        }
        let codecs: Vec<Codec> = if p.force_h264 || !p.prefer_av1 {
            vec![Codec::H264]
        } else {
            vec![Codec::Av1, Codec::H264]
        };
        let raw: Vec<*mut c_void> = pool.iter().map(|t| t.as_raw()).collect();
        let mut errors = Vec::new();
        for &codec in &codecs {
            for &v in &vendors {
                let cfg = IrEncConfig {
                    vendor: v,
                    codec: if codec == Codec::Av1 { 2 } else { 0 },
                    width: p.width,
                    height: p.height,
                    fps: p.fps,
                    bitrate_kbps: if codec == Codec::Av1 {
                        p.kbps_av1
                    } else {
                        p.kbps_h264
                    },
                    max_bitrate_kbps: (if codec == Codec::Av1 {
                        p.kbps_av1
                    } else {
                        p.kbps_h264
                    }) * 3
                        / 2,
                    gop_frames: p.gop,
                    quality: p.quality,
                    pipeline: i32::from(p.pipeline && v == 1),
                };
                let mut ctx = Box::new(Ctx {
                    sink: make_sink(codec),
                });
                let mut err = [0u8; 512];
                let h = unsafe {
                    ir_enc_create(
                        dev.as_raw(),
                        &cfg,
                        raw.as_ptr(),
                        raw.len() as i32,
                        on_packet,
                        &mut *ctx as *mut Ctx as *mut c_void,
                        err.as_mut_ptr(),
                        err.len() as i32,
                    )
                };
                if !h.is_null() {
                    return Ok(Encoder {
                        h,
                        _ctx: ctx,
                        codec,
                        pipelined: unsafe { ir_enc_is_pipelined(h) != 0 },
                        vendor_name: vendor_name(v),
                        _pool: pool.to_vec(),
                        _dev: dev.clone(),
                    });
                }
                let msg =
                    String::from_utf8_lossy(&err[..err.iter().position(|&b| b == 0).unwrap_or(0)])
                        .into_owned();
                crate::log!("encoder {} {:?} unavailable: {msg}", vendor_name(v), codec);
                errors.push(msg);
            }
        }
        if errors.is_empty() {
            errors.push("this GPU has no supported hardware encoder".into());
        }
        Err(errors.join("; "))
    }

    /// When more is true the caller must keep this texture until the next
    /// submission returns. The final job in each batch always drains the encoder.
    pub fn encode(&mut self, slot: usize, idx: u64, key: bool, more: bool) -> Result<(), String> {
        if unsafe { ir_enc_encode(self.h, slot as i32, idx, key as i32, more as i32) } != 0 {
            return Ok(());
        }
        let mut buf = [0u8; 256];
        unsafe { ir_enc_last_error(self.h, buf.as_mut_ptr(), buf.len() as i32) };
        Err(
            String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == 0).unwrap_or(0)])
                .into_owned(),
        )
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            ir_enc_flush(self.h);
            ir_enc_destroy(self.h);
        }
    }
}
