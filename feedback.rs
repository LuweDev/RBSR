//! Save sounds: short chimes synthesised once into in-memory WAVs and played asynchronously.

use std::sync::OnceLock;

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

fn wav(notes: &[(f32, f32, f32)], volume: f32) -> Vec<u8> {
    // notes: (frequency Hz, start s, length s)
    const RATE: u32 = 48000;
    let end = notes.iter().map(|n| n.1 + n.2).fold(0.0, f32::max) + 0.02;
    let n = (end * RATE as f32) as usize;
    let mut buf = vec![0f32; n];
    for &(f, start, len) in notes {
        let s0 = (start * RATE as f32) as usize;
        let ln = (len * RATE as f32) as usize;
        for i in 0..ln {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.006).min(1.0);
            let decay = (-t * 9.0 / len.max(0.05)).exp();
            let v = (2.0 * std::f32::consts::PI * f * t).sin() * 0.8
                + (4.0 * std::f32::consts::PI * f * t).sin() * 0.12;
            if let Some(o) = buf.get_mut(s0 + i) {
                *o += v * attack * decay * volume;
            }
        }
    }
    let data: Vec<u8> = buf
        .iter()
        .flat_map(|v| ((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
        .collect();
    let mut w = Vec::with_capacity(44 + data.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    w
}

static OK: OnceLock<Vec<u8>> = OnceLock::new();
static FAIL: OnceLock<Vec<u8>> = OnceLock::new();

pub fn chime(ok: bool) {
    let w = if ok {
        OK.get_or_init(|| wav(&[(1046.5, 0.0, 0.18), (1568.0, 0.07, 0.28)], 0.22))
    } else {
        FAIL.get_or_init(|| wav(&[(392.0, 0.0, 0.2), (311.1, 0.12, 0.3)], 0.25))
    };
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(w.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}
