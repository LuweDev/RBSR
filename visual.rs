//! Render the actual overlay to offscreen textures without hooks, capture or user preferences.
use super::*;
use crate::d3d;
use ui::Tab;

#[test]
#[ignore = "writes visual review frames to target/visual and requires Direct3D"]
fn visual_sweep() -> Result<()> {
    let dev = d3d::create_device(&d3d::adapter_for_monitor(Default::default())?, false)?;
    let dir = PathBuf::from("target/visual");
    std::fs::create_dir_all(&dir).unwrap();
    for (w, h, scale) in [
        (1280, 720, 1.0f32),
        (1920, 1080, 1.0),
        (1024, 768, 1.0),
        // 125% leaves the layout between pixels; the last is a portrait monitor.
        (1920, 1080, 1.25),
        (1440, 2560, 1.40625),
    ] {
        let surface = d3d::create_tex(
            &dev.device,
            w,
            h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET,
            D3D11_RESOURCE_MISC_FLAG(0),
        )?;
        let mut view = None;
        unsafe {
            dev.device
                .CreateRenderTargetView(&surface, None, Some(&mut view))?;
        }
        let view = view.unwrap();
        let ctx = egui::Context::default();
        setup_egui(&ctx);
        let mut painter = Painter::new(&dev.device, &dev.context)?;
        for (i, screen) in [
            Screen::Main,
            Screen::Settings(Tab::Video),
            Screen::Settings(Tab::Audio),
            Screen::Settings(Tab::Controls),
            Screen::Settings(Tab::General),
            Screen::Library,
            Screen::Settings(Tab::Audio),
            Screen::Player,
            Screen::Main,
            Screen::Player,
            Screen::Player,
            Screen::Player,
            Screen::Library,
            Screen::Library,
            Screen::Library,
            Screen::Library,
            Screen::Player,
            Screen::Player,
            Screen::Player,
            Screen::Player,
        ]
        .into_iter()
        .enumerate()
        {
            let mut st = UiState::new(
                Settings {
                    save_dir: r"D:\Media\Instant Replay".into(),
                    ..Default::default()
                },
                Status {
                    recording: true,
                    target: "Example Game".into(),
                    buffered_secs: 187.,
                    ram_used: 900 << 20,
                    ram_limit: 4096u64 << 20,
                    encoder: "NVIDIA NVENC".into(),
                    codec: "AV1".into(),
                    size: (2560, 1440),
                    fps: 60,
                    ..Default::default()
                },
            );
            st.native = (w, h);
            st.screen = screen;
            st.monitors = 2;
            st.pad_connected = true;
            st.pad_sony = w == 1280;
            st.settings.extra_apps = vec![
                "discord.exe".into(),
                "music.exe".into(),
                "browser.exe".into(),
            ];
            st.settings.mic_device = "test".into();
            st.mics.push(crate::audio::Endpoint {
                id: "test".into(),
                name: "Microphone (High Definition Audio Device with a long descriptive name)"
                    .into(),
            });
            if i == 2 {
                st.settings.extra_apps[1] = "very-long-descriptive-music-application.exe".into();
            }
            if i == 6 {
                st.app_picker = Some(
                    (0..10)
                        .map(|j| (format!("example{j}.exe"), format!("Example {j}")))
                        .collect(),
                );
            }
            if screen == Screen::Library || screen == Screen::Player {
                st.clips = (0..8)
                    .map(|j| library::Clip {
                        path: format!("test{j}.mp4").into(),
                        name: "Example 2026-03-01 11-22-33".into(),
                        game: "Example".into(),
                        modified: std::time::SystemTime::UNIX_EPOCH,
                        bytes: 12000000,
                        secs: 60.0,
                    })
                    .collect();
                if screen == Screen::Player {
                    st.player_full = i == 9;
                    st.reveal_controls();
                    st.player_clip = Some(st.clips[if st.player_full { 7 } else { 0 }].clone());
                    st.player = Some(ui::PlayerView {
                        seeking: false,
                        tex: None,
                        time: 23.,
                        duration: 60.,
                        playing: true,
                        muted: false,
                    });
                }
            }
            if matches!(i, 10 | 11 | 16 | 17 | 18 | 19) {
                let (iw, ih) = if i == 10 { (181, 359) } else { (640, 360) };
                let mut pixels = vec![0u8; (iw * ih * 4) as usize];
                for (n, p) in pixels.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (n as u32 % iw, n as u32 / iw);
                    p.copy_from_slice(&[150, (y * 255 / ih) as u8, (x * 255 / iw) as u8, 255]);
                }
                let (_, srv) = Overlay::upload_bgra(&dev.device, &pixels, iw, ih)?;
                painter.user.insert(PLAYER_TEX, srv);
                if i == 10 {
                    st.clips[0].path = "test.png".into();
                }
                st.player_clip = Some(st.clips[0].clone());
                st.player.as_mut().unwrap().tex = Some((PLAYER_TEX, iw, ih));
                st.pressure = if i == 10 { 1. } else { 0. };
            }
            if i == 19 {
                st.pad_connected = w != 1920;
                st.player.as_mut().unwrap().playing = false;
                let mut clip = st.player_clip.clone().unwrap();
                clip.path = dir.join(format!(
                    "review-{}-{}.mp4.rbsr-review",
                    w,
                    crate::util::qpc_now()
                ));
                drop(std::fs::File::create_new(&clip.path).unwrap());
                st.review = Some(std::sync::Arc::new(crate::save::Review(clip, None)));
            }
            if i == 16 {
                st.pad_connected = false;
            }
            if (13..=15).contains(&i) {
                st.settings.library_size = [0, 1, 4][i - 13];
                st.clips[2].name = "Example highlight".into();
                st.clips[2].path = "shot.png".into();
                st.clips[3].name = "Example 2026-03-01 11-22-33 - Trim".into();
            }
            if i == 5 {
                st.clips[0].path = "test.png".into();
            }
            if i == 8 {
                st.settings.mic_muted = true;
                st.settings.mode = crate::config::CaptureMode::Everything;
                st.status.target = "Desktop".into();
                st.status.buffered_secs = 5.;
                st.pad_connected = false;
            }
            let mut nav = Nav::new();
            nav.reset(Some(if screen == Screen::Player {
                Id::unique("picture")
            } else if let Screen::Settings(t) = screen {
                Id::unique(("tab", t as usize))
            } else {
                ui::home_focus(&st)
            }));
            if i == 5 {
                nav.reset(Some(Id::unique(("clip", 0usize))));
                st.settings.favourites.insert(st.clips[0].path.clone());
            }
            let player = screen == Screen::Player && i < 10;
            for step in 0..if player {
                8
            } else if i == 10 {
                32
            } else if i == 16 {
                6
            } else if i > 10 {
                5
            } else {
                3
            } {
                let mut input = NavInput::default();
                if i == 11 || i == 16 || i == 18 {
                    st.player.as_mut().unwrap().playing = false;
                    if i == 16 {
                        input.menu = step == 1;
                        input.replace = step == 4;
                    }
                    if step == 0 {
                        input.trim = true;
                    }
                    if step == 2 {
                        input.page = -1;
                    }
                    if step == 3 {
                        input.dir = Some(Dir::Right);
                        input.stick = true;
                    }
                }
                if i == 12 && step == 1 {
                    nav.set_focus(Id::unique(("clip", 0usize)));
                    input.rename = true;
                }
                if i == 10 && step > 26 {
                    input.dir = Some(Dir::Down);
                }
                if player {
                    input.dir = match step {
                        2 => Some(Dir::Down),
                        3 if st.player_full => None,
                        3 | 5 | 6 | 7 => Some(Dir::Right),
                        4 => Some(Dir::Up),
                        _ => None,
                    };
                    input.stick = step == 7;
                    st.actions.clear();
                }
                nav.begin(input);
                let mut events = vec![];
                if (17..=18).contains(&i) && step == 4 {
                    let rect = ctx
                        .read_response(Id::unique(if i == 18 { "trim-range" } else { "scrub" }))
                        .unwrap()
                        .rect;
                    nav.mouse_used();
                    st.preview_fixture(&ctx);
                    events.push(egui::Event::PointerMoved(rect.center()));
                }
                let mut raw = egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        vec2(w as f32, h as f32) / scale,
                    )),
                    ..Default::default()
                };
                raw.viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .native_pixels_per_point = Some(scale);
                let mut full = ctx.run_pass(raw, |c| ui::draw(c, &mut st, &mut nav));
                if player {
                    let expected = match step {
                        2 if !st.player_full => "pvol",
                        3 if !st.player_full => "pfull",
                        _ => "picture",
                    };
                    assert_eq!(nav.focus, Some(Id::unique(expected)));
                    if step >= 5 {
                        let target = [28., 33., 43.][step - 5];
                        assert!(matches!(st.actions.as_slice(), [Action::Seek(t)] if *t==target));
                        st.player.as_mut().unwrap().time = target;
                    }
                }
                let prims = ctx.tessellate(full.shapes, full.pixels_per_point);
                painter.paint(&view, w, h, scale, &prims, &full.textures_delta)?;
                full.textures_delta.clear();
            }
            let mut desc = d3d::texture_desc(&surface);
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            unsafe {
                dev.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))?;
                let staging = staging.unwrap();
                dev.context.CopyResource(&staging, &surface);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                dev.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                let mut out = b"BM".to_vec();
                for n in [54 + w * h * 4, 0, 54, 40, w, h, 0x200001, 0, 0, 0, 0, 0, 0] {
                    out.extend(n.to_le_bytes());
                }
                for y in (0..h).rev() {
                    let row = std::slice::from_raw_parts(
                        (m.pData as *const u8).add((y * m.RowPitch) as usize),
                        w as usize * 4,
                    );
                    for px in row.chunks_exact(4) {
                        let bg = (255 - px[3]) / 3;
                        for b in &px[..3] {
                            out.push(b.saturating_add(bg));
                        }
                        out.push(255);
                    }
                }
                dev.context.Unmap(&staging, 0);
                std::fs::write(dir.join(format!("{w}x{h}@{scale}-{i}.bmp")), out).unwrap();
            }
        }
    }
    Ok(())
}
