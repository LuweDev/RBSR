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
    /// Limit for the shorter side, so a portrait monitor gets the same detail as a landscape one.
    fn short_side(self) -> u32 {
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

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PadStyle {
    Auto,
    PlayStation,
    Xbox,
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
    pub const ALL: [PadShortcut; 5] = [
        PadShortcut::HoldShare,
        PadShortcut::ShareA,
        PadShortcut::ShareMenu,
        PadShortcut::ViewMenu,
        PadShortcut::Off,
    ];
    pub fn label(self, sony: bool) -> &'static str {
        match self {
            PadShortcut::HoldShare => "Hold Share",
            PadShortcut::ShareA if sony => "Share + Cross",
            PadShortcut::ShareMenu if sony => "Share + Options",
            PadShortcut::ViewMenu if sony => "Touchpad + Options",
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
    pub const ALL: [PadQuickSave; 4] = [
        PadQuickSave::Off,
        PadQuickSave::ShareY,
        PadQuickSave::ShareB,
        PadQuickSave::DoubleTapShare,
    ];
    pub fn label(self, sony: bool) -> &'static str {
        match self {
            PadQuickSave::Off => "Off",
            PadQuickSave::ShareY if sony => "Share + Triangle",
            PadQuickSave::ShareB if sony => "Share + Circle",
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
    pub fn bindable(self) -> bool {
        // AltGr and shifted punctuation vary by layout. Never register a
        // printable key globally when Shift is its only modifier.
        (match self.mods {
            0 => matches!(self.vk, 0x70..=0x87 | 0x13 | 0x91 | 0x2c | 0x2d),
            4 => !matches!(self.vk, 0x20 | 0x30..=0x5a | 0x60..=0x6f | 0xba..=0xe2),
            _ => self.mods & !15 == 0,
        }) && self.vk > 0
            && self.vk < 255
    }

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
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x1B => "Esc".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x6A => "Num*".into(),
        0x6B => "Num+".into(),
        0x6D => "Num-".into(),
        0x6E => "Num.".into(),
        0x6F => "Num/".into(),
        _ => {
            // Punctuation keys carry different characters on each keyboard layout.
            use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_CHAR, MapVirtualKeyW};
            let c = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_CHAR) } & 0x7fff_ffff;
            match char::from_u32(c).filter(|c| !c.is_control() && !c.is_whitespace()) {
                Some(c) if vk >= 0xBA => c.to_string(),
                _ => format!("Key{vk:02X}"),
            }
        }
    }
}

/// Preserve both choices from the original Auto toggle. A missing value checks only.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(from = "Option<bool>", into = "Option<bool>")]
pub enum UpdateMode {
    Manual,
    Check,
    Install,
}

impl UpdateMode {
    fn is_check(&self) -> bool {
        *self == Self::Check
    }
}

impl From<Option<bool>> for UpdateMode {
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(false) => Self::Manual,
            None => Self::Check,
            Some(true) => Self::Install,
        }
    }
}

impl From<UpdateMode> for Option<bool> {
    fn from(mode: UpdateMode) -> Self {
        match mode {
            UpdateMode::Manual => Some(false),
            UpdateMode::Check => None,
            UpdateMode::Install => Some(true),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub ram_limit_mb: u32,
    pub history_secs: u32,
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
    pub hotkey_screenshot: Hotkey,
    /// Length saved by the hotkey and the controller quick-save, seconds.
    pub quick_save_secs: u32,
    /// Duration last picked in the overlay, seconds.
    pub last_duration_secs: u32,
    pub pad_style: PadStyle,
    pub pad_shortcut: PadShortcut,
    pub pad_quick_save: PadQuickSave,
    pub feedback_sound: bool,
    pub feedback_rumble: bool,
    pub mode: CaptureMode,
    /// Monitor index for Everything mode and desktop recording (0 = primary).
    pub monitor: u32,
    /// In Games mode, keep recording the desktop when no game is in front.
    pub record_desktop: bool,
    pub pause_while_overlay: bool,
    pub overlay_takes_focus: bool,
    pub start_with_windows: bool,
    pub capture_cursor: bool,
    // Older builds expect a boolean and reject the entire file on null.
    #[serde(skip_serializing_if = "UpdateMode::is_check")]
    pub auto_update: UpdateMode,
    pub player_volume: f32,
    pub review_on_open: bool,
    pub favourites: std::collections::BTreeSet<PathBuf>,
    pub library_size: u8,
    /// Microphone level in the recording (1.0 = as captured), independent of the Windows level.
    pub mic_gain: f32,
    pub mic_muted: bool,
    pub overlay_in_recordings: bool,
    pub include_apps: Vec<String>,
    pub exclude_apps: Vec<String>,
}

pub const HISTORY_OPTIONS: &[u32] = &[30, 60, 120, 300, 600, 900, 1800, 3600, 0];
pub const QUICK_STEP: u32 = 5;
const QUICK_MAX: u32 = 30 * 60;

pub fn total_ram_mb() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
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
        SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None)
            .ok()
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                s
            })
    };
    let base = videos.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::env::var("USERPROFILE")
            .map(|p| format!("{p}\\Videos"))
            .unwrap_or_else(|_| "C:\\Videos".into())
    });
    format!("{base}\\Instant Replay")
}

impl Default for Settings {
    fn default() -> Self {
        // RAM limit: 1/8 of physical memory, between 512 MB and 4 GB.
        let ram = (total_ram_mb() / 8).clamp(512, 4096) as u32;
        Settings {
            ram_limit_mb: ram,
            history_secs: 0,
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
            hotkey_save: Hotkey { mods: 1, vk: 0x79 }, // Alt+F10
            hotkey_screenshot: Hotkey { mods: 1, vk: 0x77 }, // Alt+F8
            hotkey_overlay: Hotkey { mods: 1, vk: 0x78 }, // Alt+F9
            quick_save_secs: 60,
            last_duration_secs: 60,
            pad_style: PadStyle::Auto,
            pad_shortcut: PadShortcut::HoldShare,
            pad_quick_save: PadQuickSave::Off,
            feedback_sound: true,
            feedback_rumble: true,
            mode: CaptureMode::Games,
            monitor: 0,
            record_desktop: false,
            pause_while_overlay: false,
            overlay_takes_focus: false,
            start_with_windows: true,
            capture_cursor: false,
            player_volume: 0.5,
            review_on_open: false,
            favourites: Default::default(),
            library_size: 2,
            mic_gain: 1.0,
            mic_muted: false,
            overlay_in_recordings: false,
            auto_update: UpdateMode::Check,
            include_apps: Vec::new(),
            exclude_apps: Vec::new(),
        }
    }
}

impl Settings {
    pub fn hotkeys(&self) -> [Hotkey; 3] {
        [
            self.hotkey_save,
            self.hotkey_overlay,
            self.hotkey_screenshot,
        ]
    }

    pub fn set_hotkey(&mut self, index: usize, key: Hotkey) {
        let slot = [
            &mut self.hotkey_save,
            &mut self.hotkey_overlay,
            &mut self.hotkey_screenshot,
        ];
        *slot[index] = key;
    }

    pub fn recording_gain(&self) -> f32 {
        if self.mic_muted { 0. } else { self.mic_gain }
    }

    pub fn quick_limit(&self) -> u32 {
        if self.history_secs == 0 {
            QUICK_MAX
        } else {
            QUICK_MAX.min(self.history_secs)
        }
    }

    /// Keep the preference intact when history is temporarily shorter.
    pub fn quick_length(&self) -> u32 {
        self.quick_save_secs.min(self.quick_limit())
    }

    fn path() -> PathBuf {
        data_dir().join("settings.json")
    }

    pub fn load() -> Settings {
        Self::load_checked().0
    }

    /// The second value is false if the original could not be safely read or preserved.
    pub fn load_checked() -> (Settings, bool) {
        Self::load_from(&Self::path())
    }

    fn load_from(p: &std::path::Path) -> (Settings, bool) {
        use std::io::{ErrorKind, Write};
        let backup = || {
            std::fs::read(p.with_extension("json.bak"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        };
        let mut writable = true;
        let mut attempts = 0;
        let mut value = loop {
            match std::fs::read(p) {
                Ok(bytes) => {
                    if let Ok(v) = serde_json::from_slice::<Settings>(&bytes) {
                        break v;
                    }
                    // Preserve the original before recovering. Don't replace an older recovery file.
                    let mut bad = p.with_extension("json.bad");
                    if bad.exists() {
                        bad = p.with_extension(format!("json.{}.bad", crate::util::qpc_now()));
                    }
                    writable = std::fs::File::create_new(&bad)
                        .and_then(|mut f| {
                            f.write_all(&bytes)?;
                            f.sync_all()
                        })
                        .is_ok();
                    crate::log!(
                        "Invalid settings, recovering individual fields (backup: {writable})"
                    );
                    if let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_slice(&bytes) {
                        obj.retain(|key, value| {
                            let mut one = serde_json::Map::new();
                            one.insert(key.clone(), value.clone());
                            serde_json::from_value::<Settings>(serde_json::Value::Object(one))
                                .is_ok()
                        });
                        if let Ok(v) = serde_json::from_value(serde_json::Value::Object(obj)) {
                            break v;
                        }
                    }
                    break backup().unwrap_or_default();
                }
                Err(e) if e.kind() == ErrorKind::NotFound => break backup().unwrap_or_default(),
                Err(e)
                    if attempts < 2
                        && (matches!(
                            e.kind(),
                            ErrorKind::PermissionDenied | ErrorKind::WouldBlock
                        ) || e.raw_os_error() == Some(32)) =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    crate::log!("Cannot read settings: {e}. Writes disabled for this session.");
                    writable = false;
                    break backup().unwrap_or_default();
                }
            }
        };
        value.sanitize();
        (value, writable)
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::io::Write;
        let bytes = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        // Keep only a validated previous generation, never a corrupt file.
        match std::fs::read(path) {
            Ok(old) if serde_json::from_slice::<Settings>(&old).is_ok() => {
                let staging = path.with_extension("json.bak.tmp");
                std::fs::write(&staging, old)?;
                std::fs::rename(staging, path.with_extension("json.bak"))?;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        std::fs::rename(tmp, path)
    }

    /// Writes on a thread of its own (each save flushes the disk, which can take long enough to drop overlay
    /// frames while a game is loading).
    pub fn writer(on_error: impl Fn(String) + Send + 'static) -> Writer {
        Writer::start(Self::path(), on_error)
    }

    pub fn sanitize(&mut self) {
        for (i, key) in self.hotkeys().into_iter().enumerate() {
            if !key.bindable() {
                self.set_hotkey(i, Hotkey { mods: 0, vk: 0 });
            }
        }
        // Keep pre-existing bindings when importing settings from before screenshots.
        if [self.hotkey_save, self.hotkey_overlay].contains(&self.hotkey_screenshot) {
            self.hotkey_screenshot = Hotkey { mods: 0, vk: 0 };
        }
        if self.fps != 30 && self.fps != 60 {
            self.fps = 60;
        }
        if ![128, 160, 192].contains(&self.audio_kbps) {
            self.audio_kbps = 192;
        }
        let max = (total_ram_mb() * 3 / 4).max(512) as u32;
        self.ram_limit_mb = self.ram_limit_mb.clamp(256, max);
        if !HISTORY_OPTIONS.contains(&self.history_secs) {
            self.history_secs = 0;
        }
        if self.save_dir.trim().is_empty() {
            self.save_dir = default_save_dir();
        }
        // Audio stream ids fit in a byte including mix, game and mic. Zero is video.
        self.extra_apps.truncate(252);
        self.library_size = self.library_size.min(4);
        self.player_volume = self.player_volume.clamp(0.0, 1.0);
        self.mic_gain = self.mic_gain.clamp(0.0, 2.0);
        let secs = self.quick_save_secs.clamp(QUICK_STEP, QUICK_MAX);
        self.quick_save_secs = (secs + QUICK_STEP / 2) / QUICK_STEP * QUICK_STEP;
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
        (base * px.powf(0.85) * fps * q)
            .round()
            .clamp(1500.0, 150_000.0) as u32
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
        let fit = |(w, h): (u32, u32), side: u32, max: u32| {
            if side <= max {
                return (w, h);
            }
            let scale = |v: u32| (v as u64 * max as u64 / side as u64) as u32;
            (scale(w), scale(h))
        };
        let size = fit(
            (src_w, src_h),
            src_w.min(src_h),
            self.resolution.short_side(),
        );
        // Every NVENC/AMF/QSV generation handles 4096 either way. Encoders want even sizes (4:2:0).
        let (w, h) = fit(size, size.0.max(size.1), 4096);
        let (w, h) = (w & !1, h & !1);
        (w.max(64), h.max(64))
    }
}

/// Saves the newest settings it was given.
pub struct Writer {
    tx: Option<std::sync::mpsc::Sender<Settings>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Writer {
    fn start(path: PathBuf, on_error: impl Fn(String) + Send + 'static) -> Writer {
        let (tx, rx) = std::sync::mpsc::channel::<Settings>();
        let thread = std::thread::Builder::new()
            .name("ir-settings".into())
            .spawn(move || {
                let mut written = None;
                while let Ok(mut s) = rx.recv() {
                    // Holding a direction on a slider queues a change per step: only the last one matters.
                    while let Ok(newer) = rx.try_recv() {
                        s = newer;
                    }
                    if written.as_ref() == Some(&s) {
                        continue;
                    }
                    match s.save_to(&path) {
                        Ok(()) => written = Some(s),
                        Err(e) => {
                            written = None;
                            on_error(e.to_string());
                        }
                    }
                }
            })
            .ok();
        Writer {
            tx: Some(tx),
            thread,
        }
    }

    pub fn save(&self, s: &Settings) -> std::io::Result<()> {
        match &self.tx {
            Some(tx) if tx.send(s.clone()).is_ok() => Ok(()),
            // The thread could not start, or has finished.
            _ => s.save(),
        }
    }

    /// Waits for the last write.
    pub fn finish(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn screenshot_binding_migrates_without_overwriting_existing_shortcuts() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.hotkey_screenshot.label(), "Alt+F8");
        let shot = settings.hotkey_screenshot;
        settings.hotkey_save = shot;
        settings.sanitize();
        assert_eq!(settings.hotkey_save, shot);
        assert_eq!(settings.hotkey_screenshot.vk, 0);
        let custom = Hotkey { mods: 5, vk: 0x77 };
        settings.set_hotkey(2, custom);
        let saved = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.hotkeys(), [shot, settings.hotkey_overlay, custom]);
    }

    #[test]
    fn update_checks_default_on_and_respect_saved_opt_out() {
        assert!(
            !serde_json::to_value(Settings::default())
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("auto_update")
        );
        assert_eq!(
            serde_json::from_str::<Settings>("{}").unwrap().auto_update,
            UpdateMode::Check
        );
        assert_eq!(
            serde_json::from_str::<Settings>(r#"{"auto_update":true}"#)
                .unwrap()
                .auto_update,
            UpdateMode::Install
        );
        let old = r#"{"auto_update":false,"feedback_toast":true}"#;
        let settings = serde_json::from_str::<super::Settings>(old).unwrap();
        assert_eq!(settings.auto_update, UpdateMode::Manual);
        assert!(
            !serde_json::to_string(&settings)
                .unwrap()
                .contains("feedback_toast")
        );
    }

    use super::*;
    #[test]
    fn settings_roundtrip_and_failed_replace() {
        let tmp = crate::regression::Temp::new();
        let path = tmp.0.join("settings.json");
        let s = Settings::default();
        s.save_to(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(s == serde_json::from_slice::<Settings>(&bytes).unwrap());
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(s.save_to(&path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    #[test]
    fn shorter_history_preserves_quick_save_preference() {
        let mut s = Settings {
            history_secs: 30,
            quick_save_secs: 300,
            ..Default::default()
        };
        assert_eq!(s.quick_length(), 30);
        s.history_secs = 0;
        assert_eq!(s.quick_length(), 300);
    }

    #[test]
    fn quick_save_rounding_and_limits() {
        let mut s = Settings::default();
        for (input, expected) in [(7, 5), (8, 10), (62, 60), (63, 65), (u32::MAX, 1800)] {
            s.quick_save_secs = input;
            s.sanitize();
            assert_eq!(s.quick_length(), expected);
        }
        for &history in HISTORY_OPTIONS {
            s.history_secs = history;
            assert_eq!(
                s.quick_length(),
                if history == 0 {
                    1800
                } else {
                    history.min(1800)
                }
            );
        }
    }

    #[test]
    fn invalid_config_is_bounded() {
        let mut s = Settings {
            mic_gain: 99.,
            player_volume: -1.,
            fps: 0,
            quick_save_secs: 0,
            history_secs: u32::MAX,
            audio_kbps: 0,
            ..Settings::default()
        };
        s.sanitize();
        assert_eq!(s.history_secs, 0);
        assert_eq!(
            (
                s.mic_gain,
                s.player_volume,
                s.fps,
                s.quick_save_secs,
                s.audio_kbps
            ),
            (2., 0., 60, 5, 192)
        );
    }
}

#[test]
fn protect_printable_keys_and_allow_explicit_system_bindings() {
    for vk in [0x41, 0x32, 0xba, 0x20] {
        assert!(!(Hotkey { mods: 4, vk }).bindable());
        assert!((Hotkey { mods: 6, vk }).bindable());
    }
    for vk in [0x2c, 0x91, 0x70] {
        assert!((Hotkey { mods: 0, vk }).bindable());
    }
    let mut s = Settings {
        hotkey_save: Hotkey { vk: 0x41, mods: 4 },
        ..Settings::default()
    };
    s.sanitize();
    assert_eq!(s.hotkey_save.vk, 0);
}

#[test]
fn partial_corruption_and_locked_settings_preserve_preferences() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = crate::regression::Temp::new();
    let path = tmp.0.join("settings.json");
    std::fs::write(&path, br#"{"fps":30,"codec":"unknown","mic_muted":true}"#).unwrap();
    let (mut prefs, writable) = Settings::load_from(&path);
    assert!(writable && prefs.mic_muted && prefs.fps == 30);
    assert!(path.with_extension("json.bad").is_file());
    prefs.save_to(&path).unwrap();
    prefs.fps = 60;
    prefs.save_to(&path).unwrap();
    let locked = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let (backup, writable) = Settings::load_from(&path);
    assert!(!writable && backup.mic_muted && backup.fps == 30);
    drop(locked);
    assert_eq!(Settings::load_from(&path).0.fps, 60);
    std::fs::write(&path, b"{").unwrap();
    assert_eq!(Settings::load_from(&path).0.fps, 30);
}

#[test]
fn output_size_limits_the_shorter_side() {
    let size = |resolution, w, h| {
        Settings {
            resolution,
            ..Settings::default()
        }
        .output_size(w, h)
    };
    use Resolution::*;
    assert_eq!(size(P1440, 3840, 2160), (2560, 1440));
    assert_eq!(size(P1440, 3440, 1440), (3440, 1440));
    assert_eq!(size(P1080, 1920, 1080), (1920, 1080));
    // Portrait monitors used to be limited by their long side: 1440x2560 came out as 810x1440.
    assert_eq!(size(P1440, 1440, 2560), (1440, 2560));
    assert_eq!(size(P1080, 1440, 2560), (1080, 1920));
    assert_eq!(size(Native, 5120, 1440), (4096, 1152));
    assert_eq!(size(Native, 1440, 5120), (1152, 4096));
    assert_eq!(size(P720, 101, 3), (100, 64));
}

#[test]
fn writer_keeps_the_newest_settings_and_reports_errors() {
    let tmp = crate::regression::Temp::new();
    let path = tmp.0.join("settings.json");
    let writer = Writer::start(path.clone(), |e| panic!("{e}"));
    let mut s = Settings::default();
    for secs in 1..=50 {
        s.last_duration_secs = secs;
        writer.save(&s).unwrap();
    }
    drop(writer);
    assert_eq!(Settings::load_from(&path).0.last_duration_secs, 50);

    let (tx, rx) = std::sync::mpsc::channel();
    let writer = Writer::start(tmp.0.join("missing").join("settings.json"), move |e| {
        tx.send(e).unwrap();
    });
    writer.save(&s).unwrap();
    drop(writer);
    assert_eq!(rx.try_iter().count(), 1);
}

#[test]
fn shortcut_names() {
    let label = |mods, vk| Hotkey { mods, vk }.label();
    assert_eq!(label(1, 0x78), "Alt+F9");
    assert_eq!(label(3, 0x25), "Ctrl+Alt+Left");
    assert_eq!(label(2, 0x6B), "Ctrl+Num+");
    assert_eq!(label(2, 0xFE), "Ctrl+KeyFE");
}
