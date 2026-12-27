use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

const KEYRING_SERVICE: &str = "VoiceLink";
const KEYRING_USER: &str = "session-passphrase";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppMode {
    Host,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UiMode {
    #[default]
    Simple,
    Studio,
    P2pCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    OledBlack,
    DarkSlate,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecMode {
    Pcm16,
    Opus,
}

impl CodecMode {
    pub fn id(self) -> u8 {
        match self {
            Self::Pcm16 => 0,
            Self::Opus => 1,
        }
    }

    pub fn from_id(id: u8) -> Self {
        match id {
            1 => Self::Opus,
            _ => Self::Pcm16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameSize {
    Samples128,
    Samples256,
    Samples512,
}

impl FrameSize {
    pub fn samples(self) -> usize {
        match self {
            Self::Samples128 => 128,
            Self::Samples256 => 256,
            Self::Samples512 => 512,
        }
    }

    /// Nearest RFC 6716 Opus-valid frame size at 48 kHz (2.5ms=120, 5ms=240, 10ms=480).
    pub fn opus_samples_48k(self) -> usize {
        match self {
            Self::Samples128 => 120,
            Self::Samples256 => 240,
            Self::Samples512 => 480,
        }
    }

    pub fn duration_ms(self, sample_rate: u32) -> f32 {
        (self.samples() as f32 / sample_rate as f32) * 1000.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PttKey {
    RightAlt,
    CapsLock,
    F9,
    ScrollLock,
    MouseX1,
    MouseX2,
}

impl PttKey {
    pub fn label(self) -> &'static str {
        match self {
            Self::RightAlt => "Right Alt",
            Self::CapsLock => "Caps Lock",
            Self::F9 => "F9",
            Self::ScrollLock => "Scroll Lock",
            Self::MouseX1 => "Mouse Button 4 (Back)",
            Self::MouseX2 => "Mouse Button 5 (Forward)",
        }
    }

    pub const ALL: [PttKey; 6] = [
        PttKey::RightAlt,
        PttKey::CapsLock,
        PttKey::F9,
        PttKey::ScrollLock,
        PttKey::MouseX1,
        PttKey::MouseX2,
    ];

    #[cfg(windows)]
    pub fn win_vk(self) -> i32 {
        match self {
            Self::RightAlt => 0xA5,   // VK_RMENU
            Self::CapsLock => 0x14,   // VK_CAPITAL
            Self::F9 => 0x78,         // VK_F9
            Self::ScrollLock => 0x91, // VK_SCROLL
            Self::MouseX1 => 0x05,    // VK_XBUTTON1
            Self::MouseX2 => 0x06,    // VK_XBUTTON2
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoicePreset {
    Default,
    BroadcastVoice,
    UltraLowLan,
    GamingChat,
    Custom,
}

impl VoicePreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::BroadcastVoice => "Broadcast Voice",
            Self::UltraLowLan => "Ultra-Low LAN",
            Self::GamingChat => "Gaming / Chat",
            Self::Custom => "Custom",
        }
    }

    pub const SELECTABLE: [VoicePreset; 4] = [
        VoicePreset::Default,
        VoicePreset::BroadcastVoice,
        VoicePreset::UltraLowLan,
        VoicePreset::GamingChat,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IpPreference {
    #[default]
    AutoDualStack,
    Ipv6Only,
    Ipv4Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum P2pCallRole {
    #[default]
    Host,
    Join,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScreenResPreset {
    Res720p,
    Res1080p,
    #[default]
    Res1440p,
    ResNative,
}

impl ScreenResPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Res720p => "720p",
            Self::Res1080p => "1080p",
            Self::Res1440p => "1440p",
            Self::ResNative => "Native",
        }
    }

    pub fn max_dimensions(self) -> (u32, u32) {
        match self {
            Self::Res720p => (1280, 720),
            Self::Res1080p => (1920, 1080),
            Self::Res1440p => (2560, 1440),
            Self::ResNative => (3840, 2160),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScreenFpsPreset {
    Fps30,
    #[default]
    Fps60,
    Fps120,
}

impl ScreenFpsPreset {
    pub fn target_fps(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CameraResPreset {
    Res720p,
    #[default]
    Res1080p,
}

impl CameraResPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Res720p => "720p HD",
            Self::Res1080p => "1080p Full HD",
        }
    }

    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Res720p => (1280, 720),
            Self::Res1080p => (1920, 1080),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CameraBgMode {
    #[default]
    None,
    Blur,
    StudioOled,
    StudioBlue,
    StudioWarm,
    StudioLight,
    CustomImage,
}

impl CameraBgMode {
    pub fn is_custom_bg(self) -> bool {
        matches!(
            self,
            Self::StudioOled
                | Self::StudioBlue
                | Self::StudioWarm
                | Self::StudioLight
                | Self::CustomImage
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// Platform key code (Windows VK code: e.g. 0x56 = 'V', 0x05 = Mouse4, 0x06 = Mouse5).
    pub vk: u16,
    /// Human-readable display label (e.g. "V", "Left Alt", "Mouse4").
    pub label: String,
}

impl HotkeyBinding {
    pub fn new(vk: u16, label: impl Into<String>) -> Self {
        Self {
            vk,
            label: label.into(),
        }
    }

    pub fn default_ptt() -> Self {
        Self::new(0x56, "V")
    }

    pub fn default_mute() -> Self {
        Self::new(0x79, "F10")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pCallConfig {
    pub display_name: String,
    pub role: P2pCallRole,
    pub target_address: String,
    pub port: u16,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub use_ptt: bool,
    pub ptt_hotkey: HotkeyBinding,
    pub mute_hotkey: Option<HotkeyBinding>,
    pub ptt_release_ms: u32,
    pub vad_auto: bool,
    pub vad_threshold_db: f32,
    pub mic_volume: f32,
    pub peer_volume: f32,
    pub hpf_enabled: bool,
    pub gate_enabled: bool,
    pub comp_limiter_enabled: bool,
    pub chimes_enabled: bool,
    pub use_opus: bool,
    pub screen_resolution: ScreenResPreset,
    pub screen_fps: ScreenFpsPreset,
    pub screen_show_cursor: bool,
    pub screen_preview_self: bool,
    pub screen_zoom_enhance: bool,
    pub camera_device_index: usize,
    pub camera_resolution: CameraResPreset,
    pub camera_fps: u32,
    pub camera_sharpness: f32,
    pub camera_mirror_self: bool,
    pub camera_bg_mode: CameraBgMode,
    pub camera_bg_blur_strength: f32,
    pub camera_bg_image_path: Option<String>,
}

impl Default for P2pCallConfig {
    fn default() -> Self {
        let default_name = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .ok()
            .map(|s| s.trim().chars().take(24).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "You".to_string());

        Self {
            display_name: default_name,
            role: P2pCallRole::Host,
            target_address: String::new(),
            port: 48001,
            input_device: None,
            output_device: None,
            use_ptt: false,
            ptt_hotkey: HotkeyBinding::default_ptt(),
            mute_hotkey: Some(HotkeyBinding::default_mute()),
            ptt_release_ms: 120,
            vad_auto: true,
            vad_threshold_db: -42.0,
            mic_volume: 1.0,
            peer_volume: 1.0,
            hpf_enabled: true,
            gate_enabled: false,
            comp_limiter_enabled: true,
            chimes_enabled: true,
            use_opus: true,
            screen_resolution: ScreenResPreset::Res1440p,
            screen_fps: ScreenFpsPreset::Fps60,
            screen_show_cursor: true,
            screen_preview_self: true,
            screen_zoom_enhance: true,
            camera_device_index: 0,
            camera_resolution: CameraResPreset::Res1080p,
            camera_fps: 30,
            camera_sharpness: 0.38,
            camera_mirror_self: true,
            camera_bg_mode: CameraBgMode::None,
            camera_bg_blur_strength: 0.65,
            camera_bg_image_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    // General & Theme
    pub mode: AppMode,
    pub ui_mode: UiMode,
    pub theme: ThemeMode,
    pub minimize_to_tray: bool,

    // Connection
    pub target_host: String,
    pub port: u16,
    pub ip_preference: IpPreference,
    pub upnp_enabled: bool,
    pub lan_discovery_enabled: bool,
    pub remember_password: bool,

    // Audio Devices & Transport
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub sample_rate: u32,
    pub stereo: bool,
    pub codec: CodecMode,
    pub frame_size: FrameSize,
    pub jitter_target_packets: usize,
    pub monitor_enabled: bool,

    // Mixer Faders (linear gain: 1.0 = 0 dB)
    pub input_gain: f32,
    pub tx_gain: f32,
    pub output_gain: f32,

    // Voice FX Rack — HPF
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,

    // Voice FX Rack — Noise Gate
    pub gate_enabled: bool,
    pub gate_threshold_db: f32,
    pub gate_release_ms: f32,

    // Voice FX Rack — 3-Band EQ (-12..+12 dB)
    pub eq_enabled: bool,
    pub eq_low_db: f32,
    pub eq_mid_db: f32,
    pub eq_high_db: f32,

    // Voice FX Rack — Compressor & Soft Limiter
    pub comp_enabled: bool,
    pub comp_threshold_db: f32,
    pub comp_ratio: f32,
    pub comp_makeup_db: f32,
    pub limiter_enabled: bool,

    // Controls
    pub ptt_enabled: bool,
    pub ptt_key: PttKey,

    // Active preset label
    pub preset: VoicePreset,

    // Dedicated P2P Call preferences (persisted independently)
    pub p2p_call: P2pCallConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mode: AppMode::Host,
            ui_mode: UiMode::Simple,
            theme: ThemeMode::OledBlack,
            minimize_to_tray: false,

            target_host: "192.168.1.100".to_string(),
            port: 48000,
            ip_preference: IpPreference::AutoDualStack,
            upnp_enabled: true,
            lan_discovery_enabled: true,
            remember_password: false,

            input_device: None,
            output_device: None,
            sample_rate: 48_000,
            stereo: false,
            codec: CodecMode::Pcm16,
            frame_size: FrameSize::Samples128,
            jitter_target_packets: 3,
            monitor_enabled: false,

            input_gain: 1.0,
            tx_gain: 1.0,
            output_gain: 1.0,

            hpf_enabled: true,
            hpf_cutoff_hz: 85.0,

            gate_enabled: false,
            gate_threshold_db: -46.0,
            gate_release_ms: 140.0,

            eq_enabled: false,
            eq_low_db: 0.0,
            eq_mid_db: 0.0,
            eq_high_db: 0.0,

            comp_enabled: false,
            comp_threshold_db: -18.0,
            comp_ratio: 3.0,
            comp_makeup_db: 2.0,
            limiter_enabled: true,

            ptt_enabled: false,
            ptt_key: PttKey::RightAlt,

            preset: VoicePreset::Default,

            p2p_call: P2pCallConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn apply_preset(&mut self, preset: VoicePreset) {
        self.preset = preset;
        match preset {
            VoicePreset::Default => {
                self.hpf_enabled = true;
                self.hpf_cutoff_hz = 85.0;
                self.gate_enabled = false;
                self.eq_enabled = false;
                self.eq_low_db = 0.0;
                self.eq_mid_db = 0.0;
                self.eq_high_db = 0.0;
                self.comp_enabled = false;
                self.limiter_enabled = true;
                self.frame_size = FrameSize::Samples128;
                self.jitter_target_packets = 3;
                self.codec = CodecMode::Pcm16;
            }
            VoicePreset::BroadcastVoice => {
                self.hpf_enabled = true;
                self.hpf_cutoff_hz = 95.0;
                self.gate_enabled = true;
                self.gate_threshold_db = -44.0;
                self.gate_release_ms = 180.0;
                self.eq_enabled = true;
                self.eq_low_db = 2.5;
                self.eq_mid_db = 1.5;
                self.eq_high_db = 3.0;
                self.comp_enabled = true;
                self.comp_threshold_db = -18.0;
                self.comp_ratio = 3.5;
                self.comp_makeup_db = 3.5;
                self.limiter_enabled = true;
                self.frame_size = FrameSize::Samples256;
                self.jitter_target_packets = 3;
                self.codec = CodecMode::Pcm16;
            }
            VoicePreset::UltraLowLan => {
                self.hpf_enabled = true;
                self.hpf_cutoff_hz = 80.0;
                self.gate_enabled = false;
                self.eq_enabled = false;
                self.comp_enabled = false;
                self.limiter_enabled = true;
                self.frame_size = FrameSize::Samples128;
                self.jitter_target_packets = 2;
                self.codec = CodecMode::Pcm16;
            }
            VoicePreset::GamingChat => {
                self.hpf_enabled = true;
                self.hpf_cutoff_hz = 110.0;
                self.gate_enabled = true;
                self.gate_threshold_db = -38.0;
                self.gate_release_ms = 120.0;
                self.eq_enabled = true;
                self.eq_low_db = -1.5;
                self.eq_mid_db = 2.5;
                self.eq_high_db = 2.0;
                self.comp_enabled = true;
                self.comp_threshold_db = -16.0;
                self.comp_ratio = 4.0;
                self.comp_makeup_db = 3.0;
                self.limiter_enabled = true;
                self.frame_size = FrameSize::Samples256;
                self.jitter_target_packets = 4;
                self.codec = CodecMode::Opus;
            }
            VoicePreset::Custom => {}
        }
    }

    pub fn channels(&self) -> u8 {
        if self.stereo {
            2
        } else {
            1
        }
    }

    pub fn effective_frame_samples(&self) -> usize {
        match self.codec {
            CodecMode::Pcm16 => self.frame_size.samples(),
            CodecMode::Opus => self.frame_size.opus_samples_48k(),
        }
    }

    pub fn config_path() -> Option<PathBuf> {
        ProjectDirs::from("io", "voicelink", "VoiceLink")
            .map(|dirs| dirs.config_dir().join("config.toml"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        match fs::read_to_string(&path) {
            Ok(raw) => toml::from_str::<Self>(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = Self::config_path() else {
            return Err("Could not determine OS config directory.".to_string());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create config directory: {e}"))?;
        }
        let encoded = toml::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize configuration: {e}"))?;
        fs::write(&path, encoded).map_err(|e| format!("Failed to write config file: {e}"))
    }
}

/// Load saved passphrase from the OS Credential Manager / Keychain.
pub fn load_saved_password() -> Result<Option<String>, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| format!("Keyring initialization failed: {e}"))?;
    match entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("Could not read saved password: {e}")),
    }
}

/// Store passphrase securely in the OS Credential Manager / Keychain.
pub fn save_password(password: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| format!("Keyring initialization failed: {e}"))?;
    entry
        .set_password(password)
        .map_err(|e| format!("Failed to store password in OS keyring: {e}"))
}

/// Remove stored passphrase from the OS Credential Manager / Keychain.
pub fn delete_saved_password() -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| format!("Keyring initialization failed: {e}"))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("Failed to delete password from OS keyring: {e}")),
    }
}
