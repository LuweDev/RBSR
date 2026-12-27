//! egui renderer on Direct3D 11 (premultiplied alpha, gamma-space blending as egui expects).

use std::collections::HashMap;

use egui::epaint::{ImageDelta, Primitive};
use egui::{ClippedPrimitive, ImageData, TextureId, TexturesDelta};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::*;

use crate::d3d::compile_shader;

const SHADER: &str = r#"
cbuffer C : register(b0) { float2 screen; float2 pad; };
struct VIn { float2 pos : POSITION; float2 uv : TEXCOORD; float4 col : COLOR; };
struct VOut { float4 pos : SV_Position; float2 uv : TEXCOORD; float4 col : COLOR; };
VOut vs(VIn i) {
    VOut o;
    o.pos = float4(i.pos.x / screen.x * 2.0 - 1.0, 1.0 - i.pos.y / screen.y * 2.0, 0, 1);
    o.uv = i.uv;
    o.col = i.col;
    return o;
}
Texture2D t0 : register(t0);
SamplerState s0 : register(s0);
float4 ps(VOut i) : SV_Target { return i.col * t0.Sample(s0, i.uv); }
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vtx {
    pos: [f32; 2],
    uv: [f32; 2],
    col: [u8; 4],
}

struct Tex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
}

pub struct Painter {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    cb: ID3D11Buffer,
    sampler_lin: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    vb: Option<(ID3D11Buffer, usize)>,
    ib: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<TextureId, Tex>,
    /// Per-frame geometry, kept between frames so painting doesn't allocate.
    verts: Vec<Vtx>,
    idx: Vec<u32>,
    draws: Vec<(RECT, TextureId, u32, u32, i32)>,
    /// External textures (thumbnails, video frames) by user id.
    pub user: HashMap<u64, ID3D11ShaderResourceView>,
    /// Pixels the last paint drew into (every mesh's extent, clipped), None if nothing.
    pub bounds: Option<RECT>,
}

impl Painter {
    pub fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<Painter> {
        unsafe {
            let (vsb, psb) = shader_bytecode()?;
            let mut vs = None;
            dev.CreateVertexShader(vsb, None, Some(&mut vs))?;
            let mut ps = None;
            dev.CreatePixelShader(psb, None, Some(&mut ps))?;
            let elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: s!("POSITION"),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: s!("TEXCOORD"),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: s!("COLOR"),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    InputSlot: 0,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut layout = None;
            dev.CreateInputLayout(&elems, vsb, Some(&mut layout))?;
            let mut cb = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut cb),
            )?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler_lin = None;
            dev.CreateSamplerState(&sd, Some(&mut sampler_lin))?;
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            dev.CreateBlendState(&bd, Some(&mut blend))?;
            let rd = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                ..Default::default()
            };
            let mut raster = None;
            dev.CreateRasterizerState(&rd, Some(&mut raster))?;
            Ok(Painter {
                dev: dev.clone(),
                ctx: ctx.clone(),
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                layout: layout.unwrap(),
                cb: cb.unwrap(),
                sampler_lin: sampler_lin.unwrap(),
                blend: blend.unwrap(),
                raster: raster.unwrap(),
                vb: None,
                ib: None,
                textures: HashMap::new(),
                verts: Vec::new(),
                idx: Vec::new(),
                draws: Vec::new(),
                user: HashMap::new(),
                bounds: None,
            })
        }
    }

    fn update_texture(&mut self, id: TextureId, delta: &ImageDelta) -> Result<()> {
        // egui's pixels are already premultiplied RGBA8 in memory: upload them as they are (this used to copy
        // the whole font atlas byte by byte into a new Vec on every upload).
        let (w, h, pixels): (u32, u32, &[u8]) = match &delta.image {
            ImageData::Color(img) => {
                let px = img.pixels();
                (
                    img.resolution()[0] as u32,
                    img.resolution()[1] as u32,
                    // SAFETY: Color32 is #[repr(C)] around [u8; 4] (what to_array() returns), so the pixel slice
                    // is exactly len * 4 initialised bytes.
                    unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) },
                )
            }
        };
        if pixels.len() < w as usize * h as usize * 4 {
            return Ok(());
        }
        if let Some(pos) = delta.pos {
            if let Some(t) = self.textures.get(&id) {
                let b = D3D11_BOX {
                    left: pos[0] as u32,
                    top: pos[1] as u32,
                    front: 0,
                    right: pos[0] as u32 + w,
                    bottom: pos[1] as u32 + h,
                    back: 1,
                };
                if b.right <= t.w && b.bottom <= t.h {
                    unsafe {
                        self.ctx.UpdateSubresource(
                            &t.tex,
                            0,
                            Some(&b),
                            pixels.as_ptr() as *const _,
                            w * 4,
                            0,
                        )
                    };
                }
            }
            return Ok(());
        }
        let d = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { self.dev.CreateTexture2D(&d, Some(&init), Some(&mut tex))? };
        let tex = tex.unwrap();
        let mut srv = None;
        unsafe {
            self.dev
                .CreateShaderResourceView(&tex, None, Some(&mut srv))?
        };
        self.textures.insert(
            id,
            Tex {
                tex,
                srv: srv.unwrap(),
                w,
                h,
            },
        );
        Ok(())
    }

    pub fn paint(
        &mut self,
        rtv: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        ppp: f32,
        prims: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Result<()> {
        // egui sends each change once: one failed upload must not lose the rest, or this frame.
        let mut uploaded = Ok(());
        for (id, d) in &delta.set {
            for d in d.iter() {
                uploaded = uploaded.and(self.update_texture(*id, d));
            }
        }
        // Gather geometry.
        let mut verts = std::mem::take(&mut self.verts);
        let mut idx = std::mem::take(&mut self.idx);
        let mut draws = std::mem::take(&mut self.draws);
        verts.clear();
        idx.clear();
        draws.clear();
        let mut bounds: Option<RECT> = None;
        for p in prims {
            let Primitive::Mesh(m) = &p.primitive else {
                continue;
            };
            if m.indices.is_empty() {
                continue;
            }
            let c = p.clip_rect;
            let r = RECT {
                left: (c.min.x * ppp).round().clamp(0.0, width as f32) as i32,
                top: (c.min.y * ppp).round().clamp(0.0, height as f32) as i32,
                right: (c.max.x * ppp).round().clamp(0.0, width as f32) as i32,
                bottom: (c.max.y * ppp).round().clamp(0.0, height as f32) as i32,
            };
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            let base = verts.len() as i32;
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            verts.extend(m.vertices.iter().map(|v| {
                let (x, y) = (v.pos.x * ppp, v.pos.y * ppp);
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                Vtx {
                    pos: [x, y],
                    uv: [v.uv.x, v.uv.y],
                    col: v.color.to_array(),
                }
            }));
            // What this mesh can touch: its extent inside its clip.
            let mb = RECT {
                left: (x0.floor() as i32).max(r.left),
                top: (y0.floor() as i32).max(r.top),
                right: (x1.ceil() as i32).min(r.right),
                bottom: (y1.ceil() as i32).min(r.bottom),
            };
            if mb.right > mb.left && mb.bottom > mb.top {
                bounds = Some(match bounds {
                    Some(b) => RECT {
                        left: b.left.min(mb.left),
                        top: b.top.min(mb.top),
                        right: b.right.max(mb.right),
                        bottom: b.bottom.max(mb.bottom),
                    },
                    None => mb,
                });
            }
            let start = idx.len() as u32;
            idx.extend_from_slice(&m.indices);
            draws.push((r, m.texture_id, start, m.indices.len() as u32, base));
        }
        unsafe {
            let ctx = &self.ctx;
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
            if !verts.is_empty() {
                let vb = ensure_buffer(
                    &self.dev,
                    &mut self.vb,
                    verts.len() * std::mem::size_of::<Vtx>(),
                    D3D11_BIND_VERTEX_BUFFER,
                )?;
                let ib = ensure_buffer(
                    &self.dev,
                    &mut self.ib,
                    idx.len() * 4,
                    D3D11_BIND_INDEX_BUFFER,
                )?;
                upload(
                    ctx,
                    &vb,
                    verts.as_ptr() as *const u8,
                    verts.len() * std::mem::size_of::<Vtx>(),
                )?;
                upload(ctx, &ib, idx.as_ptr() as *const u8, idx.len() * 4)?;
                let screen = [width as f32, height as f32, 0.0, 0.0];
                ctx.UpdateSubresource(&self.cb, 0, None, screen.as_ptr() as *const _, 0, 0);
                ctx.IASetInputLayout(&self.layout);
                ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                let stride = std::mem::size_of::<Vtx>() as u32;
                let offset = 0u32;
                ctx.IASetVertexBuffers(0, 1, Some(&Some(vb)), Some(&stride), Some(&offset));
                ctx.IASetIndexBuffer(&ib, DXGI_FORMAT_R32_UINT, 0);
                ctx.VSSetShader(&self.vs, None);
                ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                ctx.PSSetShader(&self.ps, None);
                ctx.PSSetSamplers(0, Some(&[Some(self.sampler_lin.clone())]));
                ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
                ctx.RSSetState(&self.raster);
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                // Most consecutive draws share the font atlas and often the clip: only rebind what changes.
                let mut bound: Option<TextureId> = None;
                let mut scissor: Option<RECT> = None;
                for &(r, tid, start, count, base) in &draws {
                    if bound != Some(tid) {
                        let srv = match tid {
                            TextureId::Managed(_) => self.textures.get(&tid).map(|t| &t.srv),
                            TextureId::User(u) => self.user.get(&u),
                        };
                        let Some(srv) = srv else { continue };
                        ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                        bound = Some(tid);
                    }
                    if scissor != Some(r) {
                        ctx.RSSetScissorRects(Some(&[r]));
                        scissor = Some(r);
                    }
                    ctx.DrawIndexed(count, start, base);
                }
                ctx.PSSetShaderResources(0, Some(&[None]));
            }
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
        self.verts = verts;
        self.idx = idx;
        self.draws = draws;
        self.bounds = bounds;
        uploaded
    }
}

/// The overlay's shaders, compiled once per run instead of on every overlay open (D3DCompile is the slowest
/// part of creating the painter).
fn shader_bytecode() -> Result<(&'static [u8], &'static [u8])> {
    static BC: std::sync::OnceLock<(Vec<u8>, Vec<u8>)> = std::sync::OnceLock::new();
    if let Some((v, p)) = BC.get() {
        return Ok((v, p));
    }
    let vs = compile_shader(SHADER, "vs", "vs_5_0")?;
    let ps = compile_shader(SHADER, "ps", "ps_5_0")?;
    let (v, p) = BC.get_or_init(|| (vs, ps));
    Ok((v, p))
}

fn ensure_buffer(
    dev: &ID3D11Device,
    slot: &mut Option<(ID3D11Buffer, usize)>,
    bytes: usize,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Buffer> {
    if let Some((b, cap)) = slot {
        if *cap >= bytes {
            return Ok(b.clone());
        }
    }
    let cap = bytes.next_power_of_two().max(65536);
    let d = D3D11_BUFFER_DESC {
        ByteWidth: cap as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: bind.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut b = None;
    unsafe { dev.CreateBuffer(&d, None, Some(&mut b))? };
    let b = b.unwrap();
    *slot = Some((b.clone(), cap));
    Ok(b)
}

fn upload(ctx: &ID3D11DeviceContext, b: &ID3D11Buffer, src: *const u8, n: usize) -> Result<()> {
    unsafe {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
        std::ptr::copy_nonoverlapping(src, m.pData as *mut u8, n);
        ctx.Unmap(b, 0);
    }
    Ok(())
}
