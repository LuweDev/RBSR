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
cbuffer P : register(b0) { float scale; float linearKnee; float whiteNits; float srcMax; float2 lumaTexel; float maxLum; float knee; };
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
    if (linearKnee > 0.0) {
        c *= scale;                                   // 1.0 = the display's SDR white
        float Y = dot(c, kY);
        float mn = min(c.r, min(c.g, c.b));
        if (mn < 0.0 && Y > 0.0) c = Y + (c - Y) * (Y / (Y - mn));   // into BT.709 gamut, hue kept
        c = max(c, 0.0);
        float m = max(c.r, max(c.g, c.b));
        // Below the knee PQ encode followed by PQ decode is the identity.
        // Skip four powers and two divides over the SDR portion of the image.
        [branch] if (m > linearKnee) {
            float e = saturate(pqEnc(m * whiteNits) / srcMax);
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
float4 PSScreenshot(VSOut i) : SV_Target { return float4(fetch(i.uv), 1.0); }
float PSLuma(VSOut i) : SV_Target { return lumaOf(fetch(i.uv)); }
// 4:2:0 chroma sits on the left luma column of each 2x2 block, halfway between its two rows. That is what players
// assume of H.264 and AV1 that doesn't say otherwise: averaging the block itself shifts colour half a pixel right.
// Weights 1 2 1 over the columns around that position, from bilinear taps half a pixel either side of it.
// Four taps, so a large downscale (4K to 1080p) doesn't skip source rows and fringe edges.
float3 quad(float2 uv, bool tm) {
    float2 d = float2(lumaTexel.x, lumaTexel.y * 0.5);
    float2 o[4] = { float2(-d.x, -d.y), float2(0, -d.y), float2(-d.x, d.y), float2(0, d.y) };
    float3 s = 0;
    [unroll] for (int k = 0; k < 4; ++k) s += src.SampleLevel(samp, uv + o[k], 0).rgb;
    s *= 0.25;
    // HDR: average in linear light, then tone map once (four tone maps per pixel cost more than the rest).
    return tm ? srgbEnc(toSdrLinear(s)) : s;
}
float3 pair(float2 uv, bool tm) {
    float3 s = (src.SampleLevel(samp, uv, 0).rgb + src.SampleLevel(samp, uv - float2(lumaTexel.x, 0), 0).rgb) * 0.5;
    return tm ? srgbEnc(toSdrLinear(s)) : s;
}
float2 PSChroma(VSOut i) : SV_Target { return chromaOf(quad(i.uv, true)); }
float PSLuma8(VSOut i) : SV_Target { return lumaOf(fetchGamma(i.uv)); }
float2 PSChroma8(VSOut i) : SV_Target { return chromaOf(quad(i.uv, false)); }
// Source no larger than the picture: one bilinear tap already averages both rows, so two taps give the same result
// (same space as quad: linear light for HDR, as stored for SDR).
float2 PSChroma1(VSOut i) : SV_Target { return chromaOf(pair(i.uv, true)); }
float2 PSChroma81(VSOut i) : SV_Target { return chromaOf(pair(i.uv, false)); }
"#;

// Bytecode is independent of the D3D device. Reuse it across game switches,
// encoder restarts and display changes, recreating only device objects.
struct Shaders {
    vs: Vec<u8>,
    ps: [Vec<u8>; 6],
}

fn shaders() -> Result<&'static Shaders> {
    static CODE: std::sync::OnceLock<Shaders> = std::sync::OnceLock::new();
    if let Some(code) = CODE.get() {
        return Ok(code);
    }
    let ps = |e| compile_shader(SHADER, e, "ps_5_0");
    let code = Shaders {
        vs: compile_shader(SHADER, "VSMain", "vs_5_0")?,
        ps: [
            ps("PSLuma")?,
            ps("PSChroma")?,
            ps("PSLuma8")?,
            ps("PSChroma8")?,
            ps("PSChroma1")?,
            ps("PSChroma81")?,
        ],
    };
    Ok(CODE.get_or_init(|| code))
}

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
    /// Two-tap chroma for a source no larger than the picture (HDR, SDR).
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
            let code = shaders()?;
            let mk = |b: &[u8]| -> Result<ID3D11PixelShader> {
                let mut ps = None;
                d.CreatePixelShader(b, None, Some(&mut ps))?;
                Ok(ps.unwrap())
            };
            let mut vs = None;
            d.CreateVertexShader(&code.vs, None, Some(&mut vs))?;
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
                ps_y: mk(&code.ps[0])?,
                ps_uv: mk(&code.ps[1])?,
                ps_y8: mk(&code.ps[2])?,
                ps_uv8: mk(&code.ps[3])?,
                ps_uv1: mk(&code.ps[4])?,
                ps_uv81: mk(&code.ps[5])?,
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
            if hdr {
                pq_dec(knee * src_max) / white
            } else {
                0.0
            },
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

    fn targets_for<'a>(
        targets: &'a mut HashMap<usize, Targets>,
        device: &ID3D11Device,
        tex: &ID3D11Texture2D,
    ) -> Result<&'a mut Targets> {
        use std::collections::hash_map::Entry;
        let vacant = match targets.entry(tex.as_raw() as usize) {
            Entry::Occupied(o) => return Ok(o.into_mut()),
            Entry::Vacant(v) => v,
        };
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
            device.CreateRenderTargetView(tex, Some(&d), Some(&mut y))?;
            d.Format = DXGI_FORMAT_R8G8_UNORM;
            device.CreateRenderTargetView(tex, Some(&d), Some(&mut uv))?;
        }
        Ok(vacant.insert(Targets {
            y: y.unwrap(),
            uv: uv.unwrap(),
            cleared: None,
        }))
    }

    /// One native-size BGRA pass with the recording tone curve. No NV12
    /// subsampling, even-dimension constraint or extra work on the SDR path.
    pub fn screenshot(&mut self, src: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let d = &self.dev.device;
        let dst = create_tex(
            d,
            self.out_w,
            self.out_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET,
            D3D11_RESOURCE_MISC_FLAG(0),
        )?;
        let mut rtv = None;
        let mut ps = None;
        static CODE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        if CODE.get().is_none() {
            let _ = CODE.set(compile_shader(SHADER, "PSScreenshot", "ps_5_0")?);
        }
        unsafe {
            d.CreatePixelShader(CODE.get().unwrap(), None, Some(&mut ps))?;
            d.CreateRenderTargetView(&dst, None, Some(&mut rtv))?;
        }
        let (srv, _) = self.source_view(src)?;
        let ctx = &self.dev.context;
        unsafe {
            ctx.UpdateSubresource(&self.cb, 0, None, self.params.as_ptr().cast(), 0, 0);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.RSSetState(&self.raster);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.out_w as f32,
                Height: self.out_h as f32,
                MaxDepth: 1.,
                ..Default::default()
            }]));
            ctx.OMSetRenderTargets(Some(&[rtv]), None);
            ctx.PSSetShader(ps.as_ref(), None);
            ctx.Draw(3, 0);
            ctx.OMSetRenderTargets(Some(&[None]), None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(dst)
    }

    fn source_view(
        &mut self,
        src: &ID3D11Texture2D,
    ) -> Result<(ID3D11ShaderResourceView, D3D11_TEXTURE2D_DESC)> {
        let mut sd = texture_desc(src);
        let copy;
        let mut input = src;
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
            copy = self.copy.clone().unwrap();
            unsafe { self.dev.context.CopyResource(&copy, src) };
            input = &copy;
            sd = texture_desc(input);
        }
        let srv = self.srv_for(input, sd.Format)?;
        Ok((srv, sd))
    }

    /// Converts `src` (any size) into the NV12 texture `dst` (out_w x out_h), letterboxed to keep the aspect ratio.
    /// Records GPU work only; the caller flushes.
    pub fn convert(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        let (srv, sd) = self.source_view(src)?;
        let fp16 = sd.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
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

        // Not downscaling (the usual case: recording at the game's resolution): two chroma taps instead of four.
        let two_tap = sd.Width as f32 <= vw + 0.5 && sd.Height as f32 <= vh + 0.5;
        let (ps_y, ps_uv) = match (fp16, two_tap) {
            (true, false) => (&self.ps_y, &self.ps_uv),
            (true, true) => (&self.ps_y, &self.ps_uv1),
            (false, false) => (&self.ps_y8, &self.ps_uv8),
            (false, true) => (&self.ps_y8, &self.ps_uv81),
        };
        // One luma pixel in source uv units (the viewport maps the source onto the vw x vh rectangle).
        let lt = [1.0 / vw, 1.0 / vh];
        if lt != [self.params[4], self.params[5]] {
            self.params[4] = lt[0];
            self.params[5] = lt[1];
            self.params_dirty = true;
        }
        let ctx = &self.dev.context;
        let t = Self::targets_for(&mut self.targets, &self.dev.device, dst)?;
        // Clear borders only once per destination and letterbox rectangle.
        let rect = [vx, vy, vw, vh];
        let clear = letterbox && t.cleared != Some(rect);
        t.cleared = letterbox.then_some(rect);
        unsafe {
            if self.params_dirty {
                ctx.UpdateSubresource(&self.cb, 0, None, self.params.as_ptr() as *const _, 0, 0);
                self.params_dirty = false;
            }
            if clear {
                ctx.ClearRenderTargetView(&t.y, &[16.0 / 255.0, 0.0, 0.0, 0.0]);
                ctx.ClearRenderTargetView(&t.uv, &[0.5, 0.5, 0.0, 0.0]);
            }
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.RSSetState(&self.raster);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);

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
            ctx.PSSetShader(ps_y, None);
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
            ctx.PSSetShader(ps_uv, None);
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

/// Inverse transfer at the tone curve knee, in nits. Only runs on a display change.
fn pq_dec(e: f32) -> f32 {
    let p = e.clamp(0., 1.).powf(1. / 78.843_75);
    ((p - 0.835_937_5).max(0.) / (18.851_562 - 18.687_5 * p)).powf(1. / 0.159_301_76) * 10000.
}

#[test]
fn screenshot_shader_compiles() {
    assert!(
        !compile_shader(SHADER, "PSScreenshot", "ps_5_0")
            .unwrap()
            .is_empty()
    );
}

#[cfg(test)]
pub(crate) fn check_hdr_pixels(dev: &Device) {
    // FP16 scRGB. Peak blue and 4% red should map to 255 and 56 in sRGB.
    let mut converter = Converter::new(dev, 7, 5).unwrap();
    converter.set_hdr(true, 160., 1000.);
    let src = create_tex(
        &dev.device,
        7,
        5,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0),
        D3D11_RESOURCE_MISC_FLAG(0),
    )
    .unwrap();
    unsafe {
        let mut rtv = None;
        dev.device
            .CreateRenderTargetView(&src, None, Some(&mut rtv))
            .unwrap();
        dev.context
            .ClearRenderTargetView(rtv.as_ref().unwrap(), &[0.5, 0., 12.5, 1.]);
        let out = converter.screenshot(&src).unwrap();
        let mut desc = texture_desc(&out);
        desc.BindFlags = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut read = None;
        dev.device
            .CreateTexture2D(&desc, None, Some(&mut read))
            .unwrap();
        let read = read.unwrap();
        dev.context.CopyResource(&read, &out);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        dev.context
            .Map(&read, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .unwrap();
        let pixel = map.pData.cast::<[u8; 4]>().read_unaligned();
        dev.context.Unmap(&read, 0);
        // Peak blue rolls off while red keeps its ratio to it.
        assert!(
            pixel[0] >= 253 && pixel[1] == 0 && (54..=58).contains(&pixel[2]) && pixel[3] == 255,
            "{pixel:?}"
        );
        eprintln!("HDR screenshot BGRA sample {pixel:?}");
    }
}

/// Colour must land on the left column of each 2x2 block, where players put it back.
#[test]
#[ignore = "requires a GPU"]
fn chroma_is_sited_left() {
    let dev = crate::d3d::monitors()
        .first()
        .and_then(|&m| crate::d3d::adapter_for_monitor(m).ok())
        .and_then(|a| crate::d3d::create_device(&a, false).ok())
        .unwrap();
    // Separate planes stand in for NV12, which can't be read back everywhere.
    let tex = |w, h, fmt| {
        let bind = D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0);
        create_tex(&dev.device, w, h, fmt, bind, D3D11_RESOURCE_MISC_FLAG(0)).unwrap()
    };
    let view = |t: &ID3D11Texture2D| unsafe {
        let mut v = None;
        dev.device
            .CreateRenderTargetView(t, None, Some(&mut v))
            .unwrap();
        v.unwrap()
    };
    let read = |t: &ID3D11Texture2D, n: usize| unsafe {
        let mut d = texture_desc(t);
        d.BindFlags = 0;
        d.Usage = D3D11_USAGE_STAGING;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut s = None;
        dev.device.CreateTexture2D(&d, None, Some(&mut s)).unwrap();
        let s = s.unwrap();
        dev.context.CopyResource(&s, t);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        dev.context
            .Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .unwrap();
        let row = std::slice::from_raw_parts(map.pData.cast::<u8>(), n).to_vec();
        dev.context.Unmap(&s, 0);
        row
    };
    // Source columns 0-7 are white, the rest blue, at the picture's size and at twice that.
    for scale in [1u32, 2] {
        let (w, h) = (16u32, 8u32);
        let src = tex(w * scale, h * scale, DXGI_FORMAT_B8G8R8A8_UNORM);
        let pixels: Vec<[u8; 4]> = (0..w * h * scale * scale)
            .map(|i| {
                if i % (w * scale) < 8 * scale {
                    [255; 4]
                } else {
                    [255, 0, 0, 255]
                }
            })
            .collect();
        unsafe {
            dev.context
                .UpdateSubresource(&src, 0, None, pixels.as_ptr().cast(), w * scale * 4, 0);
        }
        let (y, uv) = (
            tex(w, h, DXGI_FORMAT_R8_UNORM),
            tex(w / 2, h / 2, DXGI_FORMAT_R8G8_UNORM),
        );
        let mut conv = Converter::new(&dev, w, h).unwrap();
        conv.targets.insert(
            y.as_raw() as usize,
            Targets {
                y: view(&y),
                uv: view(&uv),
                cleared: None,
            },
        );
        conv.convert(&src, &y).unwrap();
        let u: Vec<u8> = read(&uv, w as usize).into_iter().step_by(2).collect();
        let luma = read(&y, w as usize);
        eprintln!("scale {scale}: luma {luma:?} u {u:?}");
        // Block 4 starts on the first blue column: a quarter of it still sees the white one before.
        let near = |v: u8, want: f32| (v as f32 - want).abs() <= 1.5;
        assert!(near(u[3], 128.) && near(u[4], 128. + 112. * 0.75) && near(u[5], 240.));
        assert!(near(luma[7], 235.) && near(luma[8], 16. + 219. * 0.0722));
    }
}
