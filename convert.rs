//! GPU colour conversion and scaling to NV12, with HDR to SDR tone mapping.

use std::collections::HashMap;

use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::*;

use crate::d3d::{Device, compile_shader, create_tex, texture_desc};

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
SamplerState samp : register(s0);
// srcMax, maxLum and knee are the tone curve's constants (PQ of the peak, white relative to it, roll-off start),
// worked out on the CPU when the display changes rather than for every pixel.
cbuffer P : register(b0) { float scale; float hdr; float whiteNits; float srcMax; float2 lumaTexel; float maxLum; float knee; };
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut VSMain(uint id : SV_VertexID) {
    VSOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = uv;
    return o;
}
static const float3 kY = float3(0.2126, 0.7152, 0.0722);
float pqEnc(float nits) {
    const float m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    float p = pow(saturate(nits / 10000.0), m1);
    return pow((c1 + c2 * p) / (1.0 + c3 * p), m2);
}
float pqDec(float e) {
    const float m1 = 0.1593017578125, m2 = 78.84375, c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    float p = pow(saturate(e), 1.0 / m2);
    return pow(max(p - c1, 0.0) / (c2 - c3 * p), 1.0 / m1) * 10000.0;
}
float3 toSdrLinear(float3 c) {
    if (hdr > 0.5) {
        c *= scale;                                   // 1.0 = the display's SDR white
        float Y = dot(c, kY);
        float mn = min(c.r, min(c.g, c.b));
        if (mn < 0.0 && Y > 0.0) c = Y + (c - Y) * (Y / (Y - mn));   // into BT.709 gamut, hue kept
        c = max(c, 0.0);
        float m = max(c.r, max(c.g, c.b));
        if (m > 0.0) {
            float e = pqEnc(m * whiteNits) / srcMax;
            float ks = knee;
            if (e > ks) {
                float t = (e - ks) / (1.0 - ks);
                float t2 = t * t, t3 = t2 * t;
                e = (2 * t3 - 3 * t2 + 1) * ks + (t3 - 2 * t2 + t) * (1 - ks) + (-2 * t3 + 3 * t2) * maxLum;
            }
            float outRel = pqDec(e * srcMax) / whiteNits;
            c *= outRel / m;
        }
    }
    return saturate(c);
}
float3 srgbEnc(float3 c) { return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055; }
float3 fetch(float2 uv) {
    float4 s = src.SampleLevel(samp, uv, 0);
    return srgbEnc(toSdrLinear(s.rgb));
}
float3 fetchGamma(float2 uv) { return src.SampleLevel(samp, uv, 0).rgb; }
float lumaOf(float3 c) { return dot(c, kY) * (219.0 / 255.0) + 16.0 / 255.0; }
float2 chromaOf(float3 c) {
    float y = dot(c, kY);
    return float2((c.b - y) / 1.8556, (c.r - y) / 1.5748) * (224.0 / 255.0) + 128.0 / 255.0;
}
float PSLuma(VSOut i) : SV_Target { return lumaOf(fetch(i.uv)); }
// Chroma covers 2x2 output pixels: average those four (each a bilinear tap), so a large downscale
// (4K to 1080p) doesn't skip source columns and fringe edges.
float3 quad(float2 uv, bool tm) {
    float2 d = lumaTexel * 0.5;
    float2 o[4] = { float2(-d.x, -d.y), float2(d.x, -d.y), float2(-d.x, d.y), float2(d.x, d.y) };
    float3 s = 0;
    [unroll] for (int k = 0; k < 4; ++k) s += src.SampleLevel(samp, uv + o[k], 0).rgb;
    s *= 0.25;
    // HDR: average in linear light, then tone map once (four tone maps per pixel cost more than the rest).
    return tm ? srgbEnc(toSdrLinear(s)) : s;
}
float2 PSChroma(VSOut i) : SV_Target { return chromaOf(quad(i.uv, true)); }
float PSLuma8(VSOut i) : SV_Target { return lumaOf(fetchGamma(i.uv)); }
float2 PSChroma8(VSOut i) : SV_Target { return chromaOf(quad(i.uv, false)); }
// Source no larger than the picture: a chroma pixel's 2x2 luma block covers at most 2x2 source texels, and one
// bilinear tap at its centre already averages them (same space as quad: linear light for HDR, as stored for SDR).
float2 PSChroma1(VSOut i) : SV_Target { return chromaOf(fetch(i.uv)); }
float2 PSChroma81(VSOut i) : SV_Target { return chromaOf(fetchGamma(i.uv)); }
"#;

struct Targets {
    y: ID3D11RenderTargetView,
    uv: ID3D11RenderTargetView,
    /// Letterbox rectangle the borders were last cleared for (they don't change between frames).
    cleared: Option<[f32; 4]>,
}

pub struct Converter {
    dev: Device,
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    ps_y8: ID3D11PixelShader,
    ps_uv8: ID3D11PixelShader,
    /// Single-tap chroma for a source no larger than the picture (HDR, SDR).
    ps_uv1: ID3D11PixelShader,
    ps_uv81: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    srvs: HashMap<usize, (ID3D11Texture2D, ID3D11ShaderResourceView)>,
    targets: HashMap<usize, Targets>,
    copy: Option<ID3D11Texture2D>,
    params: [f32; 8],
    params_dirty: bool,
    pub out_w: u32,
    pub out_h: u32,
}

impl Converter {
    pub fn new(dev: &Device, out_w: u32, out_h: u32) -> Result<Self> {
        let d = &dev.device;
        unsafe {
            let support = d.CheckFormatSupport(DXGI_FORMAT_NV12)?;
            if support & D3D11_FORMAT_SUPPORT_RENDER_TARGET.0 as u32 == 0 {
                return Err(Error::new(E_NOTIMPL_HR, "GPU cannot render to NV12"));
            }
            let vsb = compile_shader(SHADER, "VSMain", "vs_5_0")?;
            let mk = |e: &str| -> Result<ID3D11PixelShader> {
                let b = compile_shader(SHADER, e, "ps_5_0")?;
                let mut ps = None;
                d.CreatePixelShader(&b, None, Some(&mut ps))?;
                Ok(ps.unwrap())
            };
            let mut vs = None;
            d.CreateVertexShader(&vsb, None, Some(&mut vs))?;
            let cbd = D3D11_BUFFER_DESC {
                ByteWidth: 32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            d.CreateBuffer(&cbd, None, Some(&mut cb))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            d.CreateSamplerState(&sd, Some(&mut sampler))?;
            let rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ..Default::default()
            };
            let mut raster = None;
            d.CreateRasterizerState(&rd, Some(&mut raster))?;
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let mut blend = None;
            d.CreateBlendState(&bd, Some(&mut blend))?;
            Ok(Converter {
                dev: dev.clone(),
                vs: vs.unwrap(),
                ps_y: mk("PSLuma")?,
                ps_uv: mk("PSChroma")?,
                ps_y8: mk("PSLuma8")?,
                ps_uv8: mk("PSChroma8")?,
                ps_uv1: mk("PSChroma1")?,
                ps_uv81: mk("PSChroma81")?,
                cb: cb.unwrap(),
                sampler: sampler.unwrap(),
                raster: raster.unwrap(),
                blend: blend.unwrap(),
                srvs: HashMap::new(),
                targets: HashMap::new(),
                copy: None,
                params: [1.0, 0.0, 80.0, 1000.0, 0.0, 0.0, 0.0, 0.0],
                params_dirty: true,
                out_w,
                out_h,
            })
        }
    }

    /// HDR display state of the captured monitor.
    pub fn set_hdr(&mut self, hdr: bool, white_nits: f32, peak_nits: f32) {
        let white = white_nits.max(1.0);
        let src_max = pq_enc(peak_nits.max(white + 1.0));
        let max_lum = pq_enc(white) / src_max;
        // Roll-off only over the top of the range: BT.2390's knee (1.5 * maxLum - 0.5) starts low enough that SDR
        // white itself came out about 10% dim, which shows on desktop and UI content.
        let knee = max_lum - 0.15 * (1.0 - max_lum);
        let p = [
            if hdr { 80.0 / white } else { 1.0 },
            if hdr { 1.0 } else { 0.0 },
            white,
            src_max,
            self.params[4],
            self.params[5],
            max_lum,
            knee,
        ];
        if p != self.params {
            self.params = p;
            self.params_dirty = true;
        }
    }

    pub fn forget_sources(&mut self) {
        self.srvs.clear();
    }

    fn srv_for(
        &mut self,
        tex: &ID3D11Texture2D,
        fmt: DXGI_FORMAT,
    ) -> Result<ID3D11ShaderResourceView> {
        let key = tex.as_raw() as usize;
        if let Some((_, v)) = self.srvs.get(&key) {
            return Ok(v.clone());
        }
        if self.srvs.len() > 16 {
            self.srvs.clear();
        }
        let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv = None;
        unsafe {
            self.dev
                .device
                .CreateShaderResourceView(tex, Some(&d), Some(&mut srv))?
        };
        let srv = srv.unwrap();
        self.srvs.insert(key, (tex.clone(), srv.clone()));
        Ok(srv)
    }

    fn targets_for(&mut self, tex: &ID3D11Texture2D) -> Result<&Targets> {
        let key = tex.as_raw() as usize;
        if !self.targets.contains_key(&key) {
            let mut d = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            let mut y = None;
            let mut uv = None;
            unsafe {
                self.dev
                    .device
                    .CreateRenderTargetView(tex, Some(&d), Some(&mut y))?;
                d.Format = DXGI_FORMAT_R8G8_UNORM;
                self.dev
                    .device
                    .CreateRenderTargetView(tex, Some(&d), Some(&mut uv))?;
            }
            self.targets.insert(
                key,
                Targets {
                    y: y.unwrap(),
                    uv: uv.unwrap(),
                    cleared: None,
                },
            );
        }
        Ok(&self.targets[&key])
    }

    /// Converts `src` (any size) into the NV12 texture `dst` (out_w x out_h), letterboxed to keep the aspect ratio.
    /// Records GPU work only; the caller flushes.
    pub fn convert(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        let mut sd = texture_desc(src);
        let mut input = src.clone();
        let fp16 = sd.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let ok_fmt = fp16 || sd.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
        if sd.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0
            || !ok_fmt
            || sd.SampleDesc.Count != 1
        {
            let fmt = if fp16 {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let need_new = match &self.copy {
                Some(c) => {
                    let cd = texture_desc(c);
                    cd.Width != sd.Width || cd.Height != sd.Height || cd.Format != fmt
                }
                None => true,
            };
            if need_new {
                self.copy = Some(create_tex(
                    &self.dev.device,
                    sd.Width,
                    sd.Height,
                    fmt,
                    D3D11_BIND_SHADER_RESOURCE,
                    D3D11_RESOURCE_MISC_FLAG(0),
                )?);
                crate::log!(
                    "capture texture needs an intermediate copy (bind 0x{:x}, format {})",
                    sd.BindFlags,
                    sd.Format.0
                );
            }
            let c = self.copy.clone().unwrap();
            unsafe { self.dev.context.CopyResource(&c, src) };
            input = c;
            sd = texture_desc(&input);
        }
        let srv = self.srv_for(&input, sd.Format)?;
        let (ow, oh) = (self.out_w as f32, self.out_h as f32);
        // Letterbox rectangle (even-aligned so chroma lines up).
        let sa = sd.Width as f32 / sd.Height.max(1) as f32;
        let oa = ow / oh;
        let (vw, vh) = if (sa - oa).abs() < 0.01 {
            (ow, oh)
        } else if sa > oa {
            (ow, (((ow / sa) / 2.0).round() * 2.0).max(2.0))
        } else {
            ((((oh * sa) / 2.0).round() * 2.0).max(2.0), oh)
        };
        let vx = (((ow - vw) / 4.0).round() * 2.0).max(0.0);
        let vy = (((oh - vh) / 4.0).round() * 2.0).max(0.0);
        let letterbox = vw < ow || vh < oh;

        // Not downscaling (the usual case: recording at the game's resolution): one chroma tap instead of four.
        let one_tap = sd.Width as f32 <= vw + 0.5 && sd.Height as f32 <= vh + 0.5;
        let (ps_y, ps_uv) = match (fp16, one_tap) {
            (true, false) => (self.ps_y.clone(), self.ps_uv.clone()),
            (true, true) => (self.ps_y.clone(), self.ps_uv1.clone()),
            (false, false) => (self.ps_y8.clone(), self.ps_uv8.clone()),
            (false, true) => (self.ps_y8.clone(), self.ps_uv81.clone()),
        };
        // One luma pixel in source uv units (the viewport maps the source onto the vw x vh rectangle).
        let lt = [1.0 / vw, 1.0 / vh];
        if lt != [self.params[4], self.params[5]] {
            self.params[4] = lt[0];
            self.params[5] = lt[1];
            self.params_dirty = true;
        }
        let params = self.params;
        let dirty = std::mem::replace(&mut self.params_dirty, false);
        let cb = self.cb.clone();
        let (vs, sampler, raster, blend) = (
            self.vs.clone(),
            self.sampler.clone(),
            self.raster.clone(),
            self.blend.clone(),
        );
        let ctx = self.dev.context.clone();
        // The black borders only need drawing once per pool texture, until the letterbox rectangle changes.
        let key = dst.as_raw() as usize;
        let rect = [vx, vy, vw, vh];
        self.targets_for(dst)?;
        let clear = match self.targets.get_mut(&key) {
            Some(e) => {
                let c = letterbox && e.cleared != Some(rect);
                e.cleared = if letterbox { Some(rect) } else { None };
                c
            }
            None => letterbox,
        };
        let t = self.targets_for(dst)?;
        unsafe {
            if dirty {
                ctx.UpdateSubresource(&cb, 0, None, params.as_ptr() as *const _, 0, 0);
            }
            if clear {
                ctx.ClearRenderTargetView(&t.y, &[16.0 / 255.0, 0.0, 0.0, 0.0]);
                ctx.ClearRenderTargetView(&t.uv, &[0.5, 0.5, 0.0, 0.0]);
            }
            ctx.PSSetConstantBuffers(0, Some(&[Some(cb)]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&vs, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.PSSetSamplers(0, Some(&[Some(sampler)]));
            ctx.RSSetState(&raster);
            ctx.OMSetBlendState(&blend, None, 0xffff_ffff);

            let vp = D3D11_VIEWPORT {
                TopLeftX: vx,
                TopLeftY: vy,
                Width: vw,
                Height: vh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.OMSetRenderTargets(Some(&[Some(t.y.clone())]), None);
            ctx.PSSetShader(&ps_y, None);
            ctx.Draw(3, 0);

            let vp2 = D3D11_VIEWPORT {
                TopLeftX: vx / 2.0,
                TopLeftY: vy / 2.0,
                Width: vw / 2.0,
                Height: vh / 2.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[vp2]));
            ctx.OMSetRenderTargets(Some(&[Some(t.uv.clone())]), None);
            ctx.PSSetShader(&ps_uv, None);
            ctx.Draw(3, 0);

            ctx.OMSetRenderTargets(Some(&[None]), None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }
}

const E_NOTIMPL_HR: HRESULT = HRESULT(0x80004001u32 as i32);

/// SMPTE ST 2084 (PQ) encoding of an absolute luminance, as the shader's pqEnc.
fn pq_enc(nits: f32) -> f32 {
    let (m1, m2, c1, c2, c3) = (
        0.159_301_76_f32,
        78.843_75_f32,
        0.835_937_5_f32,
        18.851_562_f32,
        18.687_5_f32,
    );
    let p = (nits / 10000.0).clamp(0.0, 1.0).powf(m1);
    ((c1 + c2 * p) / (1.0 + c3 * p)).powf(m2)
}
