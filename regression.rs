//! Hardware-independent coverage for the path from encoded packets to a published clip.
use crate::{library, ring::*, save, util::qpc_freq};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Temp(pub PathBuf);
impl Temp {
    pub fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rbsr-test-{}-{}-{}",
            std::process::id(),
            crate::util::qpc_now(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn params() -> VideoParams {
    VideoParams {
        codec: Codec::H264,
        width: 1280,
        height: 720,
        fps: 30,
    }
}
fn packet(r: &Ring, stream: u8, seg: u32, pts: i64, key: bool, data: &[u8]) {
    r.push(
        RecHdr {
            stream,
            seg,
            pts,
            key,
            size: data.len() as u32,
        },
        data,
    );
}
// Synthetic Annex B packets for indexing and mux tests only.
fn frames(r: &Ring, start: i64, end: i64) {
    let seg = r.begin_segment(params());
    for i in start..end {
        let key = i % 30 == 0;
        let data: &[u8] = if key {
            &[0, 0, 1, 103, 66, 0, 30, 0, 0, 1, 104, 1, 0, 0, 1, 101, 2]
        } else {
            &[0, 0, 1, 65, 3]
        };
        packet(r, 0, seg, i * qpc_freq() / 30, key, data);
    }
}
#[test]
fn only_decodable_frames_count() {
    let r = Ring::new(128);
    frames(&r, 5, 30);
    assert_eq!(r.stats().buffered_secs, 0.0);
    assert!(r.snapshot(qpc_freq(), None).is_none());
    frames(&r, 30, 60);
    assert_eq!(r.snapshot(2 * qpc_freq(), None).unwrap().video.len(), 30);
}
#[test]
fn same_target_recovery_preserves_frames_but_target_change_splits() {
    let r = Ring::new(128);
    frames(&r, 0, 30);
    frames(&r, 30, 60);
    let snap = r.snapshot(2 * qpc_freq(), None).unwrap();
    r.split_on_next_frame();
    frames(&r, 60, 90);
    assert_eq!(snap.video.len(), 60);
    assert_eq!(r.snapshot(3 * qpc_freq(), None).unwrap().video.len(), 30);
}
#[test]
fn timed_save_skips_keyframe_preroll_and_publishes_correct_duration() {
    let tmp = Temp::new();
    let r = Ring::new(128);
    frames(&r, 0, 90);
    let snap = r.snapshot(3 * qpc_freq(), Some(1.5)).unwrap();
    assert_eq!(snap.skip_frames, 15);
    let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Example", 192).unwrap();
    assert_eq!(clip.bytes, clip.path.metadata().unwrap().len());
    assert_eq!(library::mp4_duration(&clip.path), Some(1.5));
    let events: Vec<_> = library::scan(tmp.0.to_string_lossy().into_owned())
        .into_iter()
        .collect();
    assert!(
        matches!(events.as_slice(), [library::Scan::Listing(v),library::Scan::Duration(0,_,1.5),library::Scan::Done] if v.len()==1)
    );
}
#[test]
fn trim_preserves_original_and_supports_nested_cuts() {
    let tmp = Temp::new();
    let r = Ring::new(128);
    frames(&r, 0, 90);
    let snap = r.snapshot(3 * qpc_freq(), Some(1.5)).unwrap();
    let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Example", 192).unwrap();
    let orig = std::fs::read(&clip.path).unwrap();
    let cut = crate::mp4::trim::save(&clip.path, 0.2, 1.3).unwrap();
    assert_eq!(library::mp4_duration(&cut), Some(1.1));
    let second = crate::mp4::trim::save(&cut, 0.1, 0.8).unwrap();
    assert_eq!(library::mp4_duration(&second), Some(0.7));
    assert!(crate::mp4::trim::save(&clip.path, 1., 0.2).is_err());
    assert_eq!(std::fs::read(&clip.path).unwrap(), orig);
}
#[test]
fn timed_save_counts_recorded_time_across_pause() {
    let r = Ring::new(128);
    let f = qpc_freq();
    frames(&r, 0, 90);
    r.mark_pause(true, 3 * f);
    r.mark_pause(true, 4 * f);
    assert_eq!(r.snapshot(6 * f, Some(2.0)).unwrap().video.len(), 60);
    r.mark_pause(false, 8 * f);
    frames(&r, 240, 300);
    assert!((r.stats().buffered_secs - 5.0).abs() < 0.001);
    let snap = r.snapshot(10 * f, Some(4.0)).unwrap();
    assert_eq!(snap.video.len(), 120);
    let tmp = Temp::new();
    let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Paused", 192).unwrap();
    assert_eq!(library::mp4_duration(&clip.path), Some(4.0));
}
#[test]
fn audio_stems_follow_name_when_indices_change() {
    let r = Ring::new(128);
    frames(&r, 0, 30);
    r.set_audio_tracks(vec!["Mix".into(), "Game".into(), "Mic".into()]);
    packet(&r, 3, 0, 0, true, &[33]);
    r.set_audio_tracks(vec![
        "Mix".into(),
        "Game".into(),
        "Chat".into(),
        "Mic".into(),
    ]);
    let snap = r.snapshot(qpc_freq(), None).unwrap();
    assert!(snap.audio[2].is_empty());
    assert_eq!(snap.data(&snap.audio[3][0]), &[33]);
}
#[test]
fn failed_mux_leaves_no_partial_file() {
    let tmp = Temp::new();
    let r = Ring::new(128);
    let seg = r.begin_segment(params());
    packet(&r, 0, seg, 0, true, &[0, 0, 1, 101, 2]);
    assert!(
        save::write_clip(
            r.snapshot(qpc_freq(), None).unwrap(),
            tmp.0.to_str().unwrap(),
            "Empty",
            192
        )
        .is_err()
    );
    assert_eq!(tmp.0.join("Empty").read_dir().unwrap().count(), 0);
}

/// Captures only an app-owned non-activating window. Audio packets are synthesized locally.
#[test]
#[ignore = "requires an interactive Windows session and a hardware video encoder"]
fn hardware_roundtrip() {
    use crate::video::{Target, VideoConfig, VideoPipeline};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use windows::Win32::{Foundation::*, System::Com::*, UI::WindowsAndMessaging::*};
    use windows::core::w;
    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
    }
    let tmp = Temp::new();
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("RBSR hardware test"),
            WS_POPUP | WS_VISIBLE,
            40,
            40,
            640,
            360,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });

    for h264 in [true, false] {
        let r = Arc::new(Ring::new(128));
        let cfg = VideoConfig {
            fps: 30,
            out_w: 640,
            out_h: 360,
            kbps_av1: 2000,
            kbps_h264: 3000,
            quality: 1,
            prefer_av1: !h264,
            force_h264: h264,
            vendor_pref: 0,
            cursor: false,
        };
        unsafe {
            SetWindowPos(
                window.0,
                None,
                40,
                40,
                640,
                360,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap();
        }
        let mut v = VideoPipeline::start(Target::Window(window.0), &cfg, r.clone()).unwrap();
        let shot = crate::screenshot::save(
            Target::Window(window.0),
            false,
            tmp.0.to_str().unwrap(),
            "Test",
        )
        .unwrap();
        let image = crate::screenshot::load(shot).unwrap();
        assert_eq!((image.w, image.h), (640, 360));

        let start = Instant::now();
        let mut i = 0;
        while start.elapsed() < Duration::from_secs(5) {
            v.set_paused((600..1150).contains(&start.elapsed().as_millis()));
            if i == 45 {
                unsafe {
                    SetWindowPos(
                        window.0,
                        None,
                        40,
                        40,
                        800,
                        450,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    )
                    .unwrap();
                }
            }
            let text = windows::core::HSTRING::from(format!("RBSR hardware test   Frame {i}"));
            unsafe {
                SetWindowTextW(window.0, &text).unwrap();
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            assert!(!v.failed());
            i += 1;
            std::thread::sleep(Duration::from_millis(32));
        }
        let size = v
            .shared
            .source_size
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!((size >> 32, size as u32), (800, 450));
        v.stop();
        let end = r.last_video_pts() + qpc_freq() / 30;
        let full = r.snapshot(end, None).expect("no decodable frames");
        let resumed = full
            .video
            .windows(2)
            .find(|pair| pair[1].hdr.pts - pair[0].hdr.pts > qpc_freq() / 3)
            .expect("pause missing from capture");
        assert!(resumed[1].hdr.key, "first resumed frame must be a keyframe");
        let first = full.video[0].hdr.pts;
        // Re-use the captured frames, but generate AAC with the same final
        // partial input and flush as pausing the live mixer.
        let tail = Ring::new(32);
        let id = tail.begin_segment(full.params.clone());
        for v in &full.video {
            packet(&tail, 0, id, v.hdr.pts, v.hdr.key, full.data(v));
        }
        let offsets = [200, 100, 50, 20];
        tail.set_audio_tracks(offsets.iter().map(|ms| format!("Tail {ms}")).collect());
        let samples = ((end - first) * 48000 / qpc_freq()) as usize;
        for (i, &ms) in offsets.iter().enumerate() {
            for (at, data) in crate::audio::tail_packets(samples, ms) {
                packet(
                    &tail,
                    (i + 1) as u8,
                    0,
                    first + at * qpc_freq() / 48000,
                    true,
                    &data,
                );
            }
        }
        let tail_clip = save::write_clip(
            tail.snapshot(end, None).unwrap(),
            tmp.0.to_str().unwrap(),
            "Tail",
            192,
        )
        .unwrap();
        let mut heard = [None; 4];
        assert!(crate::selftest::verify_with_audio(
            &tail_clip.path,
            Some((tail_clip.secs, 4)),
            |track, time| heard[track as usize] = Some(time)
        ));
        eprintln!(
            "Tail duration {:.4}, decoded markers {heard:?}",
            tail_clip.secs
        );
        for (time, ms) in heard.into_iter().zip(offsets) {
            assert!(
                (tail_clip.secs - time.expect("missing tail audio") - ms as f64 / 1000.).abs()
                    < 0.005
            );
        }
        drop(full);
        r.set_audio_tracks(vec!["Synthetic".into()]);
        let count = (((end - first) as f64 / qpc_freq() as f64) * 48000. / 1024.).ceil() as usize;
        let signal = crate::audio::marker_packets(count, count - 39);
        let mut n = 0;
        while first + n * qpc_freq() * 1024 / 48000 < end {
            packet(
                &r,
                1,
                0,
                first + n * qpc_freq() * 1024 / 48000,
                true,
                &signal[n as usize],
            );
            n += 1;
        }
        // Deliberately start between keyframes to exercise the edit-list path.
        let snap = (0..12)
            .find_map(|i| {
                r.snapshot(end - i * qpc_freq() / 30, Some(2.5))
                    .filter(|s| s.skip_frames >= 5)
            })
            .unwrap();
        assert!(snap.video.len() > 30, "test window did not update");
        eprintln!("Testing {:?}", snap.params.codec);
        let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Hardware", 192).unwrap();
        assert!((clip.secs - 2.5).abs() < 0.1);
        let marker = |path: &std::path::Path, duration| {
            let mut found = None;
            assert!(crate::selftest::verify_with_audio(
                path,
                Some((duration, 1)),
                |_, time| found = Some(time)
            ));
            found.expect("audio marker missing")
        };
        let original = marker(&clip.path, 2.5);
        let late = crate::mp4::trim::save(&clip.path, 1.07, 2.40).unwrap();
        let delta = marker(&late, 1.33) + 1.07 - original;
        eprintln!("Decoded audio marker shift: {:.3} ms", delta * 1000.);
        assert!(delta.abs() < 0.012);
        // Exercise cuts in different GOPs and a second trim of an edited file.
        for start in [0.137, 0.723, 1.203] {
            let partial = crate::mp4::trim::save(&clip.path, start, 2.4).unwrap();
            let shift = marker(&partial, 2.4 - start) + start - original;
            eprintln!("Cut at {start} marker shift: {:.3} ms", shift * 1000.);
            assert!(shift.abs() < 0.012);
        }
        let early = crate::mp4::trim::save(&clip.path, 0.137, 2.45).unwrap();
        let recut = crate::mp4::trim::save(&early, 0.933, 2.263).unwrap();
        let shift = marker(&recut, 1.33) + 1.07 - original;
        eprintln!("Repeated trim marker shift: {:.3} ms", shift * 1000.);
        assert!(shift.abs() < 0.012);
        let cut = crate::mp4::trim::save(&clip.path, 0.42, 1.93).unwrap();
        assert!(crate::selftest::verify_inner(&cut, Some((1.51, 1))));
        let mon = crate::d3d::monitors()[0];
        let adapter = crate::d3d::adapter_for_monitor(mon).unwrap();
        let device = crate::d3d::create_device(&adapter, true).unwrap();
        crate::convert::check_hdr_pixels(&device);
        let review_start = Instant::now();
        let owner = std::sync::Arc::new(());
        let review = save::review(
            r.snapshot(end, Some(300.)).unwrap(),
            tmp.0.to_str().unwrap(),
            "Hardware",
            192,
            &std::sync::Arc::downgrade(&owner),
        )
        .unwrap();
        let path = review.0.path.clone();
        save::clean_parts(tmp.0.to_str().unwrap(), std::time::SystemTime::now());
        assert!(path.exists());
        eprintln!(
            "Review preparation {:?}, {} bytes",
            review_start.elapsed(),
            review.0.bytes
        );
        let mut review_player =
            crate::player::Player::open_with_playback(&device.device, &path, false).unwrap();
        let opening = Instant::now();
        while !review_player.update() && opening.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(12));
        }
        assert!(
            review_player.texture.is_some(),
            "Review has no paused frame"
        );
        assert!(!review_player.playing());
        eprintln!("Review first frame {:?}", opening.elapsed());
        review_player.seek(0.5);
        let at = Instant::now();
        while (review_player.seeking() || !review_player.update())
            && at.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(12));
        }
        assert!(!review_player.playing() && (review_player.time() - 0.5).abs() < 0.05);
        review_player.resume();
        let at = Instant::now();
        while review_player.time() < 0.6 && at.elapsed() < Duration::from_secs(2) {
            review_player.update();
            std::thread::sleep(Duration::from_millis(12));
        }
        assert!(review_player.playing() && review_player.time() >= 0.6);
        review_player.pause();
        let hover = crate::preview::Worker::start(path.clone()).unwrap();
        for i in 0..16 {
            assert!(hover.request(i as f64 / 8.));
            assert!(
                hover
                    .rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .is_some(),
                "hover frame {i}"
            );
        }
        drop(hover);
        let exported = crate::mp4::trim::save(&path, 0., review.0.secs).unwrap();
        assert!(crate::selftest::verify_inner(
            &exported,
            Some((review.0.secs, 1))
        ));
        drop(review_player);
        drop(review);
        for _ in 0..50 {
            if !path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists());
        let mut player = crate::player::Player::open(&device.device, &clip.path).unwrap();
        let started = Instant::now();
        while !player.update() && started.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(16));
        }
        eprintln!("Player duration {} seconds", player.duration());
        assert!(player.texture.is_some());
        assert!((player.duration() - clip.secs).abs() < 0.01);
        player.seek(2.1);
        let seek = Instant::now();
        while player.time() < 2.1 && seek.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(16));
            player.update();
        }
        assert!((2.1..=player.duration()).contains(&player.time()));
        player.seek(0.);
        for rate in [1., 2., 1., 0.5, 1.] {
            let at = Instant::now();
            player.set_rate(rate);
            let setter = at.elapsed();
            let mut first = None;
            let mut last = at;
            let mut worst = Duration::ZERO;
            let mut frames = 0;
            while at.elapsed() < Duration::from_millis(330) {
                if player.update() {
                    first.get_or_insert(at.elapsed());
                    worst = worst.max(last.elapsed());
                    last = Instant::now();
                    frames += 1;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            eprintln!(
                "RATE {rate} setter {setter:?} first {first:?} worst {worst:?} frames {frames} pos {}",
                player.time()
            );
            assert!(!player.failed());
            assert!(frames > 0, "playback stalled after setting {rate}x");
        }
        for rate in [0.5, 2.] {
            if player.playing() {
                player.toggle();
            }
            player.seek(0.25);
            let start = Instant::now();
            while player.seeking() && start.elapsed() < Duration::from_secs(2) {
                player.update();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!player.playing());
            let start = Instant::now();
            player.set_rate(rate);
            player.resume();
            let mut first = None;
            while start.elapsed() < Duration::from_millis(450) {
                if player.update() {
                    first.get_or_insert(start.elapsed());
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            let advanced = player.time() - 0.25;
            eprintln!(
                "RATE paused to {rate}x first {first:?}, advanced {advanced:.3}s in {:?}",
                start.elapsed()
            );
            assert!(player.playing() && !player.failed());
            let actual = advanced / start.elapsed().as_secs_f64();
            assert!(
                (actual - rate).abs() < 0.4,
                "resume rate {actual}, expected {rate}"
            );
            player.set_rate(1.);
        }
        for forward in [true, true, false, false] {
            let before = player.frame_pts().unwrap();
            player.step(forward).unwrap();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(500) {
                player.update();
                std::thread::sleep(Duration::from_millis(4));
            }
            let after = player.frame_pts().unwrap();
            eprintln!("STEP {forward} {before} -> {after} time {} ", player.time());
            assert!(!player.playing());
            assert!(if forward {
                after > before
            } else {
                after < before
            });
        }
        let meta = clip.path.metadata().unwrap();
        drop(player);
        let replaced = crate::mp4::trim::export(
            &clip.path,
            1.07,
            2.40,
            Some((meta.len(), meta.modified().unwrap())),
        )
        .unwrap();
        assert_eq!(replaced, clip.path);
        let shift = marker(&replaced, 1.33) + 1.07 - original;
        eprintln!("Replacement marker shift: {:.3} ms", shift * 1000.);
        assert!(shift.abs() < 0.012);

        // Re-open just as the editor would on a retry. Exercise pause
        // during loading, then seek in both directions across a cut.
        let tiny = crate::mp4::trim::save(&replaced, 0.12, 0.22).unwrap();
        for (path, duration, targets) in [
            (&replaced, 1.33, &[0.12, 0.92, 0., 1.18][..]),
            (&tiny, 0.1, &[0.07, 0.][..]),
        ] {
            let bytes = std::fs::read(path).unwrap();
            let lead = crate::player::edit_lead_in(path).unwrap_or_default();
            let mut preview = crate::player::Player::open(&device.device, path).unwrap();
            preview.pause();
            let thumbnails = crate::preview::Worker::start(path.to_owned()).unwrap();
            let mut first_pixels = None;
            for &target in targets {
                let before = preview.time();
                let t = Instant::now();
                assert!(thumbnails.request(target));
                let image = thumbnails
                    .rx
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .expect("preview missing");
                eprintln!(
                    "Scrub target {target} preview {:?} in {:?}",
                    image.resolution(),
                    t.elapsed()
                );
                assert!(image.resolution()[0] <= 224 && image.resolution()[1] <= 128);
                assert!(
                    image
                        .pixels()
                        .iter()
                        .any(|pixel| pixel != &image.pixels()[0])
                );
                // The fixture renders changing text along its upper edge.
                let pixels = image.pixels();
                let (top, bottom) = pixels.split_at(pixels.len() / 2);
                // Downscaling the resized window antialiases thin text. Compare
                // contrast to the fixture background instead of counting black pixels.
                let ink = |area: &[egui::Color32]| {
                    area.iter()
                        .map(|p| pixels[pixels.len() / 2].r().saturating_sub(p.r()) as u64)
                        .sum::<u64>()
                };
                eprintln!(
                    "Preview ink top {} bottom {}, min {:?}, background {:?}",
                    ink(top),
                    ink(bottom),
                    pixels.iter().map(|p| p.r()).min(),
                    pixels[pixels.len() / 2]
                );
                assert!(ink(top) > ink(bottom), "preview is upside down");
                if let Some(first) = &first_pixels {
                    if duration > 1. && target > 0.8 {
                        assert!(first != pixels, "preview remained on the first frame");
                    }
                } else {
                    first_pixels = Some(pixels.to_vec());
                }
                assert!(!preview.playing() && (preview.time() - before).abs() < 0.05);
                let at = Instant::now();
                let mut sent = false;
                let reached = |p: &crate::player::Player| {
                    (p.time() - target).abs() < 0.012
                        && p.frame_pts()
                            .is_some_and(|pts| (pts as f64 / 1e7 - lead - target).abs() < 0.05)
                };
                while at.elapsed() < Duration::from_secs(3) {
                    preview.update();
                    if !preview.seeking() && preview.duration() > 0. {
                        if !sent {
                            preview.seek(target);
                            sent = true;
                        } else if reached(&preview) {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                eprintln!(
                    "Scrub target {target}, clock {}, frame {:?}, lead {lead}",
                    preview.time(),
                    preview.frame_pts()
                );
                assert!(sent && !preview.failed() && !preview.playing() && !preview.seeking());
                assert!((preview.duration() - duration).abs() < 0.001 && reached(&preview));
            }
            drop(preview);
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }
}

#[test]
fn history_caps_full_and_timed_saves_across_pauses() {
    let r = Ring::new(128);
    let f = qpc_freq();
    frames(&r, 0, 90);
    r.mark_pause(true, 3 * f);
    r.mark_pause(false, 8 * f);
    frames(&r, 240, 300);
    r.set_history(4);
    assert_eq!(r.stats().buffered_secs, 4.);
    assert_eq!(r.stats().still_slack, 0.);
    for secs in [None, Some(99.)] {
        let snap = r.snapshot(10 * f, secs).unwrap();
        assert_eq!(snap.video.len(), 120);
        assert_eq!(snap.video[0].hdr.pts, f);
    }
    assert_eq!(r.snapshot(10 * f, Some(1.)).unwrap().video.len(), 30);
    r.set_history(0);
    // The test data still fits in a single chunk.
    assert_eq!(r.snapshot(10 * f, None).unwrap().video.len(), 150);
}

#[test]
fn held_h264_can_start_and_end_inside_a_still() {
    let r = Ring::new(128);
    let f = qpc_freq();
    let seg = r.begin_segment(params());
    let idr = [0, 0, 1, 103, 66, 0, 30, 0, 0, 1, 104, 1, 0, 0, 1, 101, 2];
    for i in 0..5 {
        let key = i % 3 == 0;
        packet(
            &r,
            0,
            seg,
            i * f,
            key,
            if key { &idr } else { &[0, 0, 1, 65, 3] },
        );
    }
    let snap = r.snapshot(9 * f / 2, Some(3.)).unwrap();
    assert_eq!(snap.skip_frames, 1);
    let tmp = Temp::new();
    let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Still", 192).unwrap();
    assert_eq!(library::mp4_duration(&clip.path), Some(3.));
}

#[test]
fn large_keyframes_survive_rollover_and_shrinking_the_memory_limit() {
    let r = Ring::new(16);
    let f = qpc_freq();
    let seg = r.begin_segment(params());
    let data = vec![42; (5 << 20) + 1];
    packet(&r, 0, seg, 0, true, &data);
    let saved = r.snapshot(f, None).unwrap();
    for i in 1..5 {
        packet(&r, 0, seg, i * f, true, &data);
        assert!(r.stats().bytes_used <= 16 << 20);
    }
    r.set_limit(8);
    assert_eq!(saved.data(&saved.video[0]), &data);
    let newest = r.snapshot(5 * f, None).unwrap();
    assert_eq!(newest.video.len(), 1);
    assert_eq!(newest.video[0].hdr.pts, 4 * f);
    assert_eq!(newest.data(&newest.video[0]), &data);
}

#[test]
fn silent_pause_keeps_visible_portion_of_a_held_frame() {
    let r = Ring::new(8);
    let f = qpc_freq();
    let seg = r.begin_segment(params());
    let idr = [0, 0, 1, 103, 66, 0, 30, 0, 0, 1, 104, 1, 0, 0, 1, 101, 2];
    packet(&r, 0, seg, 0, true, &idr);
    r.mark_pause(true, f / 2);
    r.mark_pause(false, 5 * f / 2);
    packet(&r, 0, seg, 5 * f / 2, true, &idr);
    let snap = r.snapshot(3 * f, None).unwrap();
    let tmp = Temp::new();
    let clip = save::write_clip(snap, tmp.0.to_str().unwrap(), "Held", 192).unwrap();
    assert_eq!(library::mp4_duration(&clip.path), Some(1.));
}
