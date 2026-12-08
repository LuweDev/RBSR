//! User settings, stored as JSON in %LOCALAPPDATA%\InstantReplay\settings.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::util::data_dir;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    Low,
    Medium,
    High,
    Max,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resolution {
    Native,
    P1440,
    P1080,
    P720,
}

impl Resolution {
    pub fn max_height(self) -> u32 {
        match self {
            Resolution::Native => u32::MAX,
            Resolution::P1440 => 1440,
            Resolution::P1080 => 1080,
            Resolution::P720 => 720,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum CodecPref {
    Auto,
    Av1,
    H264,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum EncoderPref {
    Auto,
    Nvidia,
    Amd,
    Intel,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaptureMode {
    /// Record only while a game is in front.
    Games,
    /// Record a monitor all the time.
    Everything,
}

/// Controller shortcut that opens the overlay.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PadShortcut {
    HoldShare,
    ShareA,
    ShareMenu,
    ViewMenu,
    Off,
}

impl PadShortcut {
    pub const ALL: [PadShortcut; 5] = [PadShortcut::HoldShare, PadShortcut::ShareA, PadShortcut::ShareMenu, PadShortcut::ViewMenu, PadShortcut::Off];
    pub fn label(self) -> &'static str {
        match self {
            PadShortcut::HoldShare => "Hold Share",
            PadShortcut::ShareA => "Share + A",
            PadShortcut::ShareMenu => "Share + Menu",
            PadShortcut::ViewMenu => "View + Menu",
            PadShortcut::Off => "Off",
        }
    }
}

/// Controller chord that saves at once (no overlay).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PadQuickSave {
    Off,
    ShareY,
    ShareB,
    DoubleTapShare,
}

impl PadQuickSave {
    pub const ALL: [PadQuickSave; 4] = [PadQuickSave::Off, PadQuickSave::ShareY, PadQuickSave::ShareB, PadQuickSave::DoubleTapShare];
    pub fn label(self) -> &'static str {
        match self {
            PadQuickSave::Off => "Off",
            PadQuickSave::ShareY => "Share + Y",
            PadQuickSave::ShareB => "Share + B",
            PadQuickSave::DoubleTapShare => "Double-tap Share",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hotkey {
    /// MOD_ALT 1, MOD_CONTROL 2, MOD_SHIFT 4, MOD_WIN 8
    pub mods: u32,
    pub vk: u32,
}

impl Hotkey {
    pub fn label(&self) -> String {
        if self.vk == 0 {
            return "None".into();
        }
        let mut s = String::new();
        if self.mods & 2 != 0 {
            s += "Ctrl+";
        }
        if self.mods & 1 != 0 {
            s += "Alt+";
        }
        if self.mods & 4 != 0 {
            s += "Shift+";
        }
        if self.mods & 8 != 0 {
            s += "Win+";
        }
        s += &vk_name(self.vk);
        s
    }
}

pub fn vk_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x20 => "Space".into(),
        0x2C => "PrtSc".into(),
        0x13 => "Pause".into(),
        0x91 => "ScrLk".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PgUp".into(),
        0x22 => "PgDn".into(),
        0xC0 => "`".into(),
        _ => format!("Key{vk:02X}"),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub ram_limit_mb: u32,
    pub resolution: Resolution,
    pub fps: u32,
    pub quality: Quality,
    pub codec: CodecPref,
    pub encoder: EncoderPref,
    pub audio_kbps: u32,
    pub all_desktop_audio: bool,
    /// Extra apps recorded on their own tracks (exe file names, e.g. "Discord.exe").
    pub extra_apps: Vec<String>,
    /// Microphone endpoint id; empty = none.
    pub mic_device: String,
    pub save_dir: String,
    pub hotkey_save: Hotkey,
    pub hotkey_overlay: Hotkey,
    /// Length saved by the hotkey and the controller quick-save, seconds.
    pub quick_save_secs: u32,
    /// Duration last picked in the overlay, seconds.
    pub last_duration_secs: u32,
    pub pad_shortcut: PadShortcut,
    pub pad_quick_save: PadQuickSave,
    pub feedback_sound: bool,
    pub feedback_rumble: bool,
    pub feedback_toast: bool,
    pub mode: CaptureMode,
    /// Monitor index for Everything mode and desktop recording (0 = primary).
    pub monitor: u32,
    /// In Games mode, keep recording the desktop when no game is in front.
    pub record_desktop: bool,
    pub pause_while_overlay: bool,
    pub overlay_takes_focus: bool,
    pub start_with_windows: bool,
    pub capture_cursor: bool,
    pub auto_update: bool,
    pub player_volume: f32,
    /// Microphone level in the recording (1.0 = as captured), independent of the Windows level.
    pub mic_gain: f32,
    pub overlay_in_recordings: bool,
    pub include_apps: Vec<String>,
    pub exclude_apps: Vec<String>,
}

pub fn total_ram_mb() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe {
        if GlobalMemoryStatusEx(&mut st).is_ok() {
            return st.ullTotalPhys / (1024 * 1024);
        }
    }
    8192
}

pub fn default_save_dir() -> String {
    let videos = unsafe {
        use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
        SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            s
        })
    };
    let base = videos.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::env::var("USERPROFILE").map(|p| format!("{p}\\Videos")).unwrap_or_else(|_| "C:\\Videos".into())
    });
    format!("{base}\\Instant Replay")
}

impl Default for Settings {
    fn default() -> Self {
        // RAM limit: 1/8 of physical memory, between 512 MB and 4 GB.
        let ram = (total_ram_mb() / 8).clamp(512, 4096) as u32;
        Settings {
            ram_limit_mb: ram,
            resolution: Resolution::P1440,
            fps: 60,
            quality: Quality::High,
            codec: CodecPref::Auto,
            encoder: EncoderPref::Auto,
            audio_kbps: 192,
            all_desktop_audio: false,
            extra_apps: Vec::new(),
            mic_device: String::new(),
            save_dir: default_save_dir(),
            hotkey_save: Hotkey { mods: 1, vk: 0x79 },    // Alt+F10
            hotkey_overlay: Hotkey { mods: 1, vk: 0x78 }, // Alt+F9
            quick_save_secs: 60,
            last_duration_secs: 60,
            pad_shortcut: PadShortcut::HoldShare,
            pad_quick_save: PadQuickSave::Off,
            feedback_sound: true,
            feedback_rumble: true,
            feedback_toast: false,
            mode: CaptureMode::Games,
            monitor: 0,
            record_desktop: false,
            pause_while_overlay: false,
            overlay_takes_focus: false,
            start_with_windows: true,
            capture_cursor: true,
            player_volume: 0.5,
            mic_gain: 1.0,
            overlay_in_recordings: false,
            auto_update: false,
            include_apps: Vec::new(),
            exclude_apps: Vec::new(),
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Settings {
        let p = Self::path();
        match std::fs::read_to_string(&p) {
            Ok(s) => match serde_json::from_str::<Settings>(&s) {
                Ok(mut v) => {
                    v.sanitize();
                    v
                }
                Err(e) => {
                    crate::log!("settings.json unreadable ({e}); using defaults");
                    let _ = std::fs::rename(&p, p.with_extension("json.bad"));
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }

    pub fn sanitize(&mut self) {
        if self.fps != 30 && self.fps != 60 {
            self.fps = 60;
        }
        if ![128, 160, 192].contains(&self.audio_kbps) {
            self.audio_kbps = 192;
        }
        let max = (total_ram_mb() * 3 / 4).max(512) as u32;
        self.ram_limit_mb = self.ram_limit_mb.clamp(256, max);
        if self.save_dir.trim().is_empty() {
            self.save_dir = default_save_dir();
        }
        self.quick_save_secs = self.quick_save_secs.clamp(5, 3600);
        self.last_duration_secs = self.last_duration_secs.clamp(1, 7200);
    }

    /// Target video bitrate in kbps for an output size.
    pub fn video_kbps(&self, codec_av1: bool, w: u32, h: u32) -> u32 {
        // Reference: 1080p60 High = 16 Mbps AV1 / 24 Mbps H.264; scale with pixel count^0.85 and frame rate.
        let px = (w as f64 * h as f64) / (1920.0 * 1080.0);
        let base = if codec_av1 { 16_000.0 } else { 24_000.0 };
        let fps = if self.fps >= 60 { 1.0 } else { 0.65 };
        let q = match self.quality {
            Quality::Low => 0.45,
            Quality::Medium => 0.7,
            Quality::High => 1.0,
            Quality::Max => 1.6,
        };
        (base * px.powf(0.85) * fps * q).round().clamp(1500.0, 150_000.0) as u32
    }

    pub fn quality_preset(&self) -> i32 {
        match self.quality {
            Quality::Low => 0,
            Quality::Medium | Quality::High => 1,
            Quality::Max => 2,
        }
    }

    /// Output size for a source size: never upscaled, even dimensions, aspect kept.
    pub fn output_size(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        let src_w = src_w.max(2);
        let src_h = src_h.max(2);
        let max_h = self.resolution.max_height();
        let (w, h) = if src_h > max_h {
            let w = (src_w as u64 * max_h as u64 / src_h as u64) as u32;
            (w, max_h)
        } else {
            (src_w, src_h)
        };
        // Encoders want even sizes (AV1/H.264 4:2:0); keep a 4096 width cap that every NVENC/AMF/QSV handles.
        let (mut w, mut h) = (w & !1, h & !1);
        if w > 4096 {
            h = ((h as u64 * 4096 / w as u64) as u32) & !1;
            w = 4096;
        }
        (w.max(64), h.max(64))
    }
}
