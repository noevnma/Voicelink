use crate::audio::{
    build_f32_input_stream, build_f32_output_stream, pick_stream_config,
    resolve_exact_input_device, resolve_physical_output_device, AudioError, LinearResampler,
};
use crate::config::{CodecMode, HotkeyBinding, IpPreference, P2pCallConfig, P2pCallRole};
use crate::crypto::{
    handshake, x25519, AuthRateLimiter, AuthRejectReason, HandshakeAudioConfig, PacketType,
    ReplayCheck, ReplayWindow, SessionCipher, SessionKey, WideReplayWindow, PROTOCOL_MAGIC,
};
use crate::dsp::{
    linear_to_db, soft_limit_tanh, PacketLossConcealer, SharedDspState, VoiceDspProcessor,
};
use crate::network::{
    adapt_target_for_socket, create_low_latency_udp_socket, format_peer, normalize_ip,
    resolve_target_candidates, tune_udp_socket_for_high_throughput, BannerLevel, StatusBanner,
};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::Stream;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Native P2P call audio parameters (48 kHz mono, 10 ms frame = 480 samples).
/// 480 samples is RFC 6716 Opus-valid and fits well inside Tailscale's 1280B MTU even in PCM16.
pub const P2P_SAMPLE_RATE: u32 = 48_000;
pub const P2P_FRAME_SAMPLES: usize = 480;
pub const P2P_CHANNELS: usize = 1;

// Wire flags embedded in Audio & P2pMeta packets.
const FLAG_MUTED: u8 = 1 << 0;
const FLAG_DEAFENED: u8 = 1 << 1;
const FLAG_PTT_MODE: u8 = 1 << 2;
const FLAG_SPEAKING: u8 = 1 << 3;

// ============================================================================
// INVITE LINK FORMATTING & PARSING (`voicelink://<host>:<port>`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInvite {
    pub host: String,
    pub port: Option<u16>,
}

/// Format a shareable P2P invite link: `voicelink://<host>:<port>`.
/// Intentionally omits any hash of the passphrase so shared invite links
/// never expose an offline brute-force oracle for the room secret code.
pub fn build_invite_link(host: &str, port: u16) -> String {
    let trimmed = host.trim().trim_matches(|c| c == '[' || c == ']');
    let formatted_host = if trimmed.contains(':') {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    };
    format!("voicelink://{formatted_host}:{port}")
}

/// Parse an invite link (`voicelink://<host>:<port>` or legacy `voicelink://<host>:<port>/<tag>`)
/// or raw endpoint (`host:port`, `[ipv6]:port`, IP).
pub fn parse_invite_link(input: &str) -> Result<ParsedInvite, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Invite link or address is empty.".to_string());
    }

    let without_scheme = raw
        .strip_prefix("voicelink://")
        .or_else(|| raw.strip_prefix("VOICELINK://"))
        .unwrap_or(raw);

    let authority = match without_scheme.split_once('/') {
        Some((a, _)) => a.trim(),
        None => without_scheme.trim(),
    };

    if authority.is_empty() {
        return Err("Invite link is missing a host address.".to_string());
    }

    // Parse `[ipv6]:port`, `[ipv6]`, bare IPv6, `host:port`, or `host`
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((v6_host, tail)) = rest.split_once(']') else {
            return Err("Invalid IPv6 bracket syntax in address.".to_string());
        };
        let port = if let Some(p_str) = tail.strip_prefix(':') {
            let p = p_str
                .parse::<u16>()
                .map_err(|_| format!("Invalid port '{p_str}' in invite link."))?;
            Some(p)
        } else if tail.is_empty() {
            None
        } else {
            return Err("Unexpected characters after IPv6 address.".to_string());
        };
        return Ok(ParsedInvite {
            host: v6_host.to_string(),
            port,
        });
    }

    // Bare IPv6 literal without port (2+ colons)
    if authority.matches(':').count() >= 2 {
        return Ok(ParsedInvite {
            host: authority.to_string(),
            port: None,
        });
    }

    // IPv4 or hostname with optional `:port`
    if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("Invalid port '{p_str}' in invite link."))?;
        if h.trim().is_empty() {
            return Err("Missing hostname before port.".to_string());
        }
        return Ok(ParsedInvite {
            host: h.trim().to_string(),
            port: Some(p),
        });
    }

    Ok(ParsedInvite {
        host: authority.to_string(),
        port: None,
    })
}

// ============================================================================
// SYNTHESIZED AUDIO CUES (ZERO EXTERNAL ASSETS, ZERO ALLOCATIONS)
// ============================================================================

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCue {
    None = 0,
    PeerJoined = 1,
    PeerLeft = 2,
    Muted = 3,
    Unmuted = 4,
    Deafened = 5,
    Undeafened = 6,
    PttPress = 7,
    PttRelease = 8,
}

impl AudioCue {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::PeerJoined,
            2 => Self::PeerLeft,
            3 => Self::Muted,
            4 => Self::Unmuted,
            5 => Self::Deafened,
            6 => Self::Undeafened,
            7 => Self::PttPress,
            8 => Self::PttRelease,
            _ => Self::None,
        }
    }
}

/// Stack-allocated real-time chime synthesizer mixed directly inside the `cpal` output callback.
struct CueSynth {
    sample_rate: f32,
    active: AudioCue,
    sample_idx: usize,
}

impl CueSynth {
    fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(8000) as f32,
            active: AudioCue::None,
            sample_idx: 0,
        }
    }

    #[inline]
    fn trigger(&mut self, cue: AudioCue) {
        if cue != AudioCue::None {
            self.active = cue;
            self.sample_idx = 0;
        }
    }

    #[inline]
    fn next_sample(&mut self) -> f32 {
        if self.active == AudioCue::None {
            return 0.0;
        }
        let t = self.sample_idx as f32 / self.sample_rate;
        self.sample_idx = self.sample_idx.saturating_add(1);

        let (val, total_s) = match self.active {
            AudioCue::PeerJoined => {
                // Warm ascending two-note chime (C5 523 Hz -> G5 784 Hz)
                let split = 0.095;
                let s = if t < split {
                    let env = (t / 0.008).min(1.0) * (-t * 14.0).exp();
                    (2.0 * PI * 523.25 * t).sin() * env * 0.24
                } else {
                    let lt = t - split;
                    let env = (lt / 0.008).min(1.0) * (-lt * 10.0).exp();
                    ((2.0 * PI * 783.99 * lt).sin() + 0.25 * (2.0 * PI * 1567.98 * lt).sin())
                        * env
                        * 0.24
                };
                (s, 0.34)
            }
            AudioCue::PeerLeft => {
                // Gentle descending two-note chime (G5 -> C5)
                let split = 0.095;
                let s = if t < split {
                    let env = (t / 0.008).min(1.0) * (-t * 14.0).exp();
                    (2.0 * PI * 783.99 * t).sin() * env * 0.22
                } else {
                    let lt = t - split;
                    let env = (lt / 0.008).min(1.0) * (-lt * 11.0).exp();
                    (2.0 * PI * 523.25 * lt).sin() * env * 0.22
                };
                (s, 0.32)
            }
            AudioCue::Muted => {
                // Short soft downward pip (460 Hz -> 330 Hz)
                let freq = 460.0 - (t / 0.11).min(1.0) * 130.0;
                let env = (t / 0.006).min(1.0) * (-t * 24.0).exp();
                ((2.0 * PI * freq * t).sin() * env * 0.20, 0.12)
            }
            AudioCue::Unmuted => {
                // Crisp rising pip (440 Hz -> 660 Hz)
                let freq = 440.0 + (t / 0.10).min(1.0) * 220.0;
                let env = (t / 0.005).min(1.0) * (-t * 24.0).exp();
                ((2.0 * PI * freq * t).sin() * env * 0.20, 0.11)
            }
            AudioCue::Deafened => {
                // Soft low double-drop
                let split = 0.075;
                let s = if t < split {
                    let env = (t / 0.006).min(1.0) * (-t * 18.0).exp();
                    (2.0 * PI * 392.0 * t).sin() * env * 0.22
                } else {
                    let lt = t - split;
                    let env = (lt / 0.006).min(1.0) * (-lt * 16.0).exp();
                    (2.0 * PI * 261.63 * lt).sin() * env * 0.22
                };
                (s, 0.22)
            }
            AudioCue::Undeafened => {
                // Soft low-to-mid rise
                let split = 0.075;
                let s = if t < split {
                    let env = (t / 0.006).min(1.0) * (-t * 18.0).exp();
                    (2.0 * PI * 261.63 * t).sin() * env * 0.22
                } else {
                    let lt = t - split;
                    let env = (lt / 0.006).min(1.0) * (-lt * 16.0).exp();
                    (2.0 * PI * 392.0 * lt).sin() * env * 0.22
                };
                (s, 0.22)
            }
            AudioCue::PttPress => {
                // Subtle short high-tech chirp
                let env = (t / 0.003).min(1.0) * (-t * 48.0).exp();
                ((2.0 * PI * 980.0 * t).sin() * env * 0.14, 0.055)
            }
            AudioCue::PttRelease => {
                // Softer low release click
                let env = (t / 0.003).min(1.0) * (-t * 52.0).exp();
                ((2.0 * PI * 640.0 * t).sin() * env * 0.11, 0.045)
            }
            AudioCue::None => (0.0, 0.0),
        };

        if t >= total_s {
            self.active = AudioCue::None;
            self.sample_idx = 0;
        }
        val
    }
}

// ============================================================================
// LOCK-FREE LIVE AUDIO BRIDGE (ZERO LOCKS IN `cpal` CALLBACKS)
// ============================================================================

/// Lock-free atomic state shared between UI, global hotkey poller, network loop, and `cpal` callbacks.
pub struct P2pLiveState {
    pub screen: Arc<crate::screen::ScreenShare>,
    pub camera: Arc<crate::camera::CameraShare>,
    pub muted: AtomicBool,
    pub deafened: AtomicBool,
    pub mic_muted_before_deafen: AtomicBool,
    pub use_ptt: AtomicBool,
    pub ptt_key_held: AtomicBool,
    pub ptt_release_ms: AtomicU32,
    pub vad_auto: AtomicBool,
    vad_threshold_db_bits: AtomicU32,
    vad_effective_db_bits: AtomicU32,
    mic_volume_bits: AtomicU32,
    peer_volume_bits: AtomicU32,
    pub chimes_enabled: AtomicBool,

    // Real-time meters & speaking state
    local_level_db_bits: AtomicU32,
    local_vu_bits: AtomicU32,
    pub local_speaking: AtomicBool,
    peer_vu_bits: AtomicU32,
    pub peer_speaking: AtomicBool,

    // Synthesized chime cue slot
    pending_cue: AtomicU8,

    // Dedicated Voice FX DSP state (reuses `dsp.rs` independently of Host/Client mixer)
    pub dsp: Arc<SharedDspState>,
}

impl Default for P2pLiveState {
    fn default() -> Self {
        let dsp = Arc::new(SharedDspState::default());
        dsp.hpf_enabled.store(true, Ordering::Relaxed);
        dsp.set_hpf_cutoff_hz(80.0);
        dsp.gate_enabled.store(false, Ordering::Relaxed);
        dsp.set_gate_threshold_db(-48.0);
        dsp.set_gate_release_ms(140.0);
        dsp.comp_enabled.store(true, Ordering::Relaxed);
        dsp.set_comp_threshold_db(-18.0);
        dsp.set_comp_ratio(3.0);
        dsp.set_comp_makeup_db(1.5);
        dsp.limiter_enabled.store(true, Ordering::Relaxed);

        Self {
            screen: Default::default(),
            camera: Default::default(),
            muted: AtomicBool::new(false),
            deafened: AtomicBool::new(false),
            mic_muted_before_deafen: AtomicBool::new(false),
            use_ptt: AtomicBool::new(false),
            ptt_key_held: AtomicBool::new(false),
            ptt_release_ms: AtomicU32::new(120),
            vad_auto: AtomicBool::new(true),
            vad_threshold_db_bits: AtomicU32::new((-42.0f32).to_bits()),
            vad_effective_db_bits: AtomicU32::new((-42.0f32).to_bits()),
            mic_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            peer_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            chimes_enabled: AtomicBool::new(true),

            local_level_db_bits: AtomicU32::new((-60.0f32).to_bits()),
            local_vu_bits: AtomicU32::new(0.0f32.to_bits()),
            local_speaking: AtomicBool::new(false),
            peer_vu_bits: AtomicU32::new(0.0f32.to_bits()),
            peer_speaking: AtomicBool::new(false),

            pending_cue: AtomicU8::new(0),
            dsp,
        }
    }
}

impl P2pLiveState {
    pub fn sync_from_config(&self, cfg: &P2pCallConfig) {
        self.use_ptt.store(cfg.use_ptt, Ordering::Relaxed);
        self.ptt_release_ms
            .store(cfg.ptt_release_ms.min(500), Ordering::Relaxed);
        self.vad_auto.store(cfg.vad_auto, Ordering::Relaxed);
        self.set_vad_threshold_db(cfg.vad_threshold_db);
        self.set_mic_volume(cfg.mic_volume);
        self.set_peer_volume(cfg.peer_volume);
        self.chimes_enabled
            .store(cfg.chimes_enabled, Ordering::Relaxed);

        self.dsp
            .hpf_enabled
            .store(cfg.hpf_enabled, Ordering::Relaxed);
        self.dsp.set_hpf_cutoff_hz(80.0);
        self.dsp
            .gate_enabled
            .store(cfg.gate_enabled, Ordering::Relaxed);
        self.dsp
            .comp_enabled
            .store(cfg.comp_limiter_enabled, Ordering::Relaxed);
        self.dsp
            .limiter_enabled
            .store(cfg.comp_limiter_enabled, Ordering::Relaxed);
    }

    pub fn set_vad_threshold_db(&self, db: f32) {
        self.vad_threshold_db_bits
            .store(db.clamp(-60.0, -10.0).to_bits(), Ordering::Relaxed);
    }
    pub fn vad_threshold_db(&self) -> f32 {
        f32::from_bits(self.vad_threshold_db_bits.load(Ordering::Relaxed))
    }

    pub fn set_vad_effective_db(&self, db: f32) {
        self.vad_effective_db_bits
            .store(db.clamp(-60.0, -10.0).to_bits(), Ordering::Relaxed);
    }
    pub fn vad_effective_db(&self) -> f32 {
        f32::from_bits(self.vad_effective_db_bits.load(Ordering::Relaxed))
    }

    pub fn set_mic_volume(&self, vol: f32) {
        let clamped = vol.clamp(0.0, 2.0);
        self.mic_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
        self.dsp.set_gain(clamped);
    }

    pub fn set_peer_volume(&self, vol: f32) {
        self.peer_volume_bits
            .store(vol.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
    pub fn peer_volume(&self) -> f32 {
        f32::from_bits(self.peer_volume_bits.load(Ordering::Relaxed))
    }

    pub fn local_level_db(&self) -> f32 {
        f32::from_bits(self.local_level_db_bits.load(Ordering::Relaxed))
    }
    pub fn local_vu(&self) -> f32 {
        f32::from_bits(self.local_vu_bits.load(Ordering::Relaxed))
    }
    pub fn peer_vu(&self) -> f32 {
        f32::from_bits(self.peer_vu_bits.load(Ordering::Relaxed))
    }

    pub fn play_cue(&self, cue: AudioCue) {
        if self.chimes_enabled.load(Ordering::Relaxed) {
            self.pending_cue.store(cue as u8, Ordering::Relaxed);
        }
    }

    /// Toggle Mute Mic with clickless ramp + optional synthesized cue.
    /// If currently deafened, unmuting also undeafens cleanly.
    pub fn toggle_mute(&self) -> bool {
        if self.deafened.load(Ordering::Relaxed) {
            self.deafened.store(false, Ordering::Relaxed);
            self.muted.store(false, Ordering::Relaxed);
            self.play_cue(AudioCue::Unmuted);
            return false;
        }
        let next = !self.muted.load(Ordering::Relaxed);
        self.muted.store(next, Ordering::Relaxed);
        self.play_cue(if next {
            AudioCue::Muted
        } else {
            AudioCue::Unmuted
        });
        next
    }

    /// Toggle Deafen: mutes incoming audio AND auto-mutes mic, restoring previous mute state on undeafen.
    pub fn toggle_deafen(&self) -> bool {
        let was_deafened = self.deafened.load(Ordering::Relaxed);
        if !was_deafened {
            let prev_muted = self.muted.load(Ordering::Relaxed);
            self.mic_muted_before_deafen
                .store(prev_muted, Ordering::Relaxed);
            self.muted.store(true, Ordering::Relaxed);
            self.deafened.store(true, Ordering::Relaxed);
            self.play_cue(AudioCue::Deafened);
            true
        } else {
            self.deafened.store(false, Ordering::Relaxed);
            let restore_muted = self.mic_muted_before_deafen.load(Ordering::Relaxed);
            self.muted.store(restore_muted, Ordering::Relaxed);
            self.play_cue(AudioCue::Undeafened);
            false
        }
    }

    pub fn is_mic_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed) || self.deafened.load(Ordering::Relaxed)
    }

    pub fn local_flags(&self) -> u8 {
        let mut f = 0u8;
        if self.is_mic_muted() {
            f |= FLAG_MUTED;
        }
        if self.deafened.load(Ordering::Relaxed) {
            f |= FLAG_DEAFENED;
        }
        if self.use_ptt.load(Ordering::Relaxed) {
            f |= FLAG_PTT_MODE;
        }
        if self.local_speaking.load(Ordering::Relaxed) {
            f |= FLAG_SPEAKING;
        }
        f
    }

    pub fn reset_meters(&self) {
        self.local_level_db_bits
            .store((-60.0f32).to_bits(), Ordering::Relaxed);
        self.local_vu_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.local_speaking.store(false, Ordering::Relaxed);
        self.peer_vu_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.peer_speaking.store(false, Ordering::Relaxed);
        self.dsp.reset_meters();
    }
}

// ============================================================================
// P2P CALL STATE, NETWORK HEALTH & CHAT DATA STRUCTURES
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalQuality {
    Good,
    Fair,
    Poor,
}

impl SignalQuality {
    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Fair => "Fair",
            Self::Poor => "Poor",
        }
    }

    pub fn bars(self) -> u8 {
        match self {
            Self::Good => 3,
            Self::Fair => 2,
            Self::Poor => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pCallState {
    Idle,
    Starting,
    WaitingForPeer {
        port: u16,
        dual_stack: bool,
    },
    Connecting {
        detail: String,
    },
    InCall {
        peer_addr: String,
        fingerprint: String,
        codec: CodecMode,
    },
}

#[derive(Debug, Clone, Default)]
pub struct PeerStatus {
    pub display_name: String,
    pub muted: bool,
    pub deafened: bool,
    pub ptt_mode: bool,
    pub remote_speaking_flag: bool,
}

pub struct P2pTelemetry {
    pub rtt_us: AtomicU64,
    pub packets_sent: AtomicU64,
    pub packets_received: AtomicU64,
    pub packets_lost: AtomicU64,
    pub underruns: AtomicU64,
    pub pfs_active: AtomicBool,
}

impl Default for P2pTelemetry {
    fn default() -> Self {
        Self {
            rtt_us: AtomicU64::new(0),
            packets_sent: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            packets_lost: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            pfs_active: AtomicBool::new(false),
        }
    }
}

impl P2pTelemetry {
    pub fn reset(&self) {
        self.rtt_us.store(0, Ordering::Relaxed);
        self.packets_sent.store(0, Ordering::Relaxed);
        self.packets_received.store(0, Ordering::Relaxed);
        self.packets_lost.store(0, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
        self.pfs_active.store(false, Ordering::Relaxed);
    }

    pub fn rtt_ms(&self) -> f32 {
        self.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn packet_loss_pct(&self) -> f32 {
        let rx = self.packets_received.load(Ordering::Relaxed);
        let lost = self.packets_lost.load(Ordering::Relaxed);
        let total = rx.saturating_add(lost);
        if total == 0 {
            0.0
        } else {
            (lost as f32 / total as f32) * 100.0
        }
    }

    pub fn signal_quality(&self) -> SignalQuality {
        let rtt = self.rtt_ms();
        let loss = self.packet_loss_pct();
        if rtt <= 80.0 && loss < 1.5 {
            SignalQuality::Good
        } else if rtt <= 180.0 && loss < 5.0 {
            SignalQuality::Fair
        } else {
            SignalQuality::Poor
        }
    }
}

enum CallCommand {
    SwapInput(Option<String>),
    SwapOutput(Option<String>),
}

// ============================================================================
// ZERO-ALLOCATION P2P AUDIO CAPTURE & PLAYBACK STREAMS (HOT-SWAPPABLE)
// ============================================================================

struct P2pCaptureHandle {
    _stream: Stream,
    device_name: String,
    device_disconnected: Arc<AtomicBool>,
}

struct P2pPlaybackHandle {
    _stream: Stream,
    device_name: String,
    device_disconnected: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    skip_samples: Arc<AtomicUsize>,
}

/// Start a dedicated zero-allocation P2P microphone capture stream.
/// Performs HPF/Gate/Compressor/Limiter via `VoiceDspProcessor`, live VAD (Auto or Manual),
/// PTT release delay (0–500 ms), and clickless mute ramping strictly with atomics + stack buffers.
fn start_p2p_capture(
    preferred_device: Option<&str>,
    live: Arc<P2pLiveState>,
) -> Result<(P2pCaptureHandle, HeapCons<f32>), AudioError> {
    let device = resolve_exact_input_device(preferred_device)?;
    let device_name = device
        .name()
        .unwrap_or_else(|_| "Default Microphone".to_string());

    let (config, sample_format) = pick_stream_config(
        &device,
        true,
        P2P_SAMPLE_RATE,
        P2P_CHANNELS as u16,
        P2P_FRAME_SAMPLES as u32,
    )?;

    let hw_rate = config.sample_rate.0;
    let hw_ch = (config.channels as usize).max(1);

    let rb_cap = P2P_FRAME_SAMPLES * 16; // ~160 ms lock-free ring buffer
    let rb = HeapRb::<f32>::new(rb_cap);
    let (mut prod, cons) = rb.split();

    let device_disconnected = Arc::new(AtomicBool::new(false));
    let disc_flag = Arc::clone(&device_disconnected);
    let err_fn = move |_err: cpal::StreamError| {
        disc_flag.store(true, Ordering::Relaxed);
    };

    let mut dsp = VoiceDspProcessor::new(P2P_SAMPLE_RATE, P2P_CHANNELS);
    let mut resampler = if hw_rate != P2P_SAMPLE_RATE {
        Some(LinearResampler::new(hw_rate, P2P_SAMPLE_RATE, P2P_CHANNELS))
    } else {
        None
    };

    // Real-time VAD / PTT release / clickless ramp state (stack-only)
    let sr_f = P2P_SAMPLE_RATE as f32;
    let ramp_step = 1.0 / (sr_f * 0.005).max(1.0); // 5 ms clickless ramp
    let vad_hold_limit = (sr_f * 0.220) as u32; // 220 ms syllable hold
    let mut tx_ramp: f32 = 0.0;
    let mut ptt_hold_rem: u32 = 0;
    let mut vad_open: bool = false;
    let mut vad_hold_rem: u32 = 0;
    let mut noise_floor_db: f32 = -56.0;
    let mut env_peak: f32 = 0.0;
    let env_decay = (-1.0 / (sr_f * 0.045)).exp();

    let mut process_mono_48k = move |samples: &mut [f32]| {
        if samples.is_empty() {
            return;
        }
        // 1. Run Voice FX DSP (HPF 80 Hz, optional Noise Gate, optional Compressor/Limiter, mic volume)
        dsp.process_in_place(samples, &live.dsp);

        // 2. Measure pre-gate signal envelope for live VAD sensitivity bar
        let mut chunk_peak = 0.0f32;
        for &s in samples.iter() {
            let a = s.abs();
            if a > env_peak {
                env_peak = a;
            } else {
                env_peak = env_peak * env_decay + a * (1.0 - env_decay);
            }
            if a > chunk_peak {
                chunk_peak = a;
            }
        }
        let level_db = linear_to_db(env_peak.max(chunk_peak * 0.65)).clamp(-60.0, 0.0);
        live.local_level_db_bits
            .store(level_db.to_bits(), Ordering::Relaxed);

        // 3. Adaptive noise floor estimator for Auto VAD
        let vad_auto = live.vad_auto.load(Ordering::Relaxed);
        if level_db < noise_floor_db + 6.0 {
            noise_floor_db = noise_floor_db * 0.992 + level_db * 0.008;
        } else {
            noise_floor_db = (noise_floor_db + 0.015).min(-28.0);
        }
        noise_floor_db = noise_floor_db.clamp(-60.0, -28.0);

        let effective_thresh = if vad_auto {
            (noise_floor_db + 9.5).clamp(-50.0, -24.0)
        } else {
            live.vad_threshold_db()
        };
        live.set_vad_effective_db(effective_thresh);

        // 4. Determine live TX gate (Mute/Deafen -> PTT+Release -> VAD)
        let mic_muted = live.is_mic_muted();
        let use_ptt = live.use_ptt.load(Ordering::Relaxed);
        let ptt_held = live.ptt_key_held.load(Ordering::Relaxed);
        let release_samples =
            (live.ptt_release_ms.load(Ordering::Relaxed).min(500) as f32 * 0.001 * sr_f) as u32;

        let n_smp = samples.len() as u32;
        let tx_open = if mic_muted {
            ptt_hold_rem = 0;
            vad_open = false;
            vad_hold_rem = 0;
            false
        } else if use_ptt {
            if ptt_held {
                ptt_hold_rem = release_samples;
                true
            } else if ptt_hold_rem > 0 {
                ptt_hold_rem = ptt_hold_rem.saturating_sub(n_smp);
                true
            } else {
                false
            }
        } else {
            if level_db >= effective_thresh {
                vad_open = true;
                vad_hold_rem = vad_hold_limit;
            } else if level_db < effective_thresh - 3.0 {
                if vad_hold_rem > 0 {
                    vad_hold_rem = vad_hold_rem.saturating_sub(n_smp);
                } else {
                    vad_open = false;
                }
            }
            vad_open
        };

        // 5. Clickless ramp + post-gate VU & speaking detection
        let mut post_sum_sq = 0.0f32;
        let mut post_peak = 0.0f32;
        for s in samples.iter_mut() {
            if tx_open {
                tx_ramp = (tx_ramp + ramp_step).min(1.0);
            } else {
                tx_ramp = (tx_ramp - ramp_step).max(0.0);
            }
            let out = *s * tx_ramp;
            *s = out;
            let a = out.abs();
            if a > post_peak {
                post_peak = a;
            }
            post_sum_sq += out * out;
        }

        let rms = (post_sum_sq / samples.len().max(1) as f32).sqrt();
        let vu = ((linear_to_db(rms.max(post_peak * 0.5)) + 60.0) / 60.0).clamp(0.0, 1.0);
        live.local_vu_bits.store(vu.to_bits(), Ordering::Relaxed);
        let speaking = tx_open && (post_peak > 0.010 || rms > 0.004);
        live.local_speaking.store(speaking, Ordering::Relaxed);

        let _ = prod.push_slice(samples);
    };

    let process_hw_f32 = move |hw_samples: &[f32]| {
        const CHUNK_FRAMES: usize = 256;
        let mut mono_buf = [0.0f32; CHUNK_FRAMES];

        let total_frames = hw_samples.len() / hw_ch;
        let mut offset = 0;
        while offset < total_frames {
            let n = (total_frames - offset).min(CHUNK_FRAMES);
            for (i, slot) in mono_buf.iter_mut().enumerate().take(n) {
                let base = (offset + i) * hw_ch;
                let mut sum = 0.0f32;
                for c in 0..hw_ch {
                    sum += hw_samples[base + c];
                }
                *slot = sum / hw_ch as f32;
            }
            if let Some(ref mut rs) = resampler {
                rs.process_chunked(&mono_buf[..n], |chunk| {
                    process_mono_48k(chunk);
                });
            } else {
                process_mono_48k(&mut mono_buf[..n]);
            }
            offset += n;
        }
    };

    let stream = build_f32_input_stream(&device, &config, sample_format, process_hw_f32, err_fn)?;

    stream
        .play()
        .map_err(|e| AudioError::Stream(format!("Failed to start microphone stream: {e}")))?;

    Ok((
        P2pCaptureHandle {
            _stream: stream,
            device_name,
            device_disconnected,
        },
        cons,
    ))
}

/// Start a dedicated zero-allocation P2P playback stream (strictly isolated from capture for echo safety).
/// Plays remote peer audio with PLC, clickless deafen ramp, peer volume (0–200%), and synthesized cues.
fn start_p2p_playback(
    preferred_device: Option<&str>,
    live: Arc<P2pLiveState>,
) -> Result<(P2pPlaybackHandle, HeapProd<f32>), AudioError> {
    let device = resolve_physical_output_device(preferred_device)?;
    let device_name = device
        .name()
        .unwrap_or_else(|_| "Default Output".to_string());

    let (config, sample_format) = pick_stream_config(
        &device,
        false,
        P2P_SAMPLE_RATE,
        2, // Stereo hardware output; mono peer voice is centered cleanly
        P2P_FRAME_SAMPLES as u32,
    )?;

    let hw_rate = config.sample_rate.0;
    let hw_ch = (config.channels as usize).max(1);

    let rb_cap = P2P_FRAME_SAMPLES * 24; // ~240 ms lock-free ring buffer
    let rb = HeapRb::<f32>::new(rb_cap);
    let (prod, mut cons) = rb.split();

    let target_prime_samples = P2P_FRAME_SAMPLES * 3; // 30 ms jitter prime
    let primed_cb = Arc::new(AtomicBool::new(false));
    let skip_samples = Arc::new(AtomicUsize::new(0));
    let skip_cb = Arc::clone(&skip_samples);
    let underruns = Arc::new(AtomicU64::new(0));
    let underruns_cb = Arc::clone(&underruns);

    let device_disconnected = Arc::new(AtomicBool::new(false));
    let disc_flag = Arc::clone(&device_disconnected);
    let err_fn = move |_err: cpal::StreamError| {
        disc_flag.store(true, Ordering::Relaxed);
    };

    let mut plc = PacketLossConcealer::new(P2P_SAMPLE_RATE);
    let mut cue_synth = CueSynth::new(hw_rate);
    let rate_step = (P2P_SAMPLE_RATE as f64) / (hw_rate.max(8000) as f64);
    let mut frac = 0.0f64;
    let mut cur_s = 0.0f32;
    let mut next_s = 0.0f32;
    let mut have_next = false;
    let mut consec_underruns: usize = 0;

    let ramp_step = 1.0 / ((hw_rate.max(8000) as f32) * 0.005).max(1.0);
    let mut deafen_ramp = 1.0f32;
    let mut peer_speak_hold: u32 = 0;
    let peer_hold_limit = (hw_rate.max(8000) as f32 * 0.180) as u32;

    let fill_out = move |out_buf: &mut [f32]| {
        // Apply overflow drop request once per callback (not per sample frame!)
        let to_skip = skip_cb.swap(0, Ordering::Relaxed);
        if to_skip > 0 {
            let _ = cons.skip(to_skip);
        }

        let pending = live.pending_cue.swap(0, Ordering::Relaxed);
        if pending != 0 {
            cue_synth.trigger(AudioCue::from_u8(pending));
        }

        let deafened = live.deafened.load(Ordering::Relaxed);
        let peer_vol = live.peer_volume();
        let frames = out_buf.len() / hw_ch;

        let mut had_underrun = false;
        let mut peer_sum_sq = 0.0f32;
        let mut peer_peak = 0.0f32;

        let mut pull_peer_sample = |had_underrun: &mut bool| -> f32 {
            let avail = cons.occupied_len();
            if !primed_cb.load(Ordering::Relaxed) {
                if avail >= target_prime_samples {
                    primed_cb.store(true, Ordering::Relaxed);
                } else {
                    return plc.on_underrun(0);
                }
            }

            if let Some(s) = cons.try_pop() {
                consec_underruns = 0;
                plc.on_sample(0, s)
            } else {
                *had_underrun = true;
                consec_underruns = consec_underruns.saturating_add(1);
                if consec_underruns > P2P_FRAME_SAMPLES {
                    primed_cb.store(false, Ordering::Relaxed);
                    consec_underruns = 0;
                }
                plc.on_underrun(0)
            }
        };

        for f in 0..frames {
            let raw_peer = if hw_rate == P2P_SAMPLE_RATE {
                pull_peer_sample(&mut had_underrun)
            } else {
                if !have_next {
                    cur_s = pull_peer_sample(&mut had_underrun);
                    next_s = pull_peer_sample(&mut had_underrun);
                    have_next = true;
                }
                while frac >= 1.0 {
                    cur_s = next_s;
                    next_s = pull_peer_sample(&mut had_underrun);
                    frac -= 1.0;
                }
                let val = cur_s + (next_s - cur_s) * frac as f32;
                frac += rate_step;
                val
            };

            if deafened {
                deafen_ramp = (deafen_ramp - ramp_step).max(0.0);
            } else {
                deafen_ramp = (deafen_ramp + ramp_step).min(1.0);
            }

            let peer_out = raw_peer * peer_vol * deafen_ramp;
            let pa = peer_out.abs();
            if pa > peer_peak {
                peer_peak = pa;
            }
            peer_sum_sq += peer_out * peer_out;

            let cue = cue_synth.next_sample();
            let mixed = soft_limit_tanh(peer_out + cue);

            let base = f * hw_ch;
            for c in 0..hw_ch {
                out_buf[base + c] = mixed;
            }
        }

        if had_underrun {
            underruns_cb.fetch_add(1, Ordering::Relaxed);
        }

        let rms = (peer_sum_sq / frames.max(1) as f32).sqrt();
        let vu = ((linear_to_db(rms.max(peer_peak * 0.5)) + 60.0) / 60.0).clamp(0.0, 1.0);
        live.peer_vu_bits.store(vu.to_bits(), Ordering::Relaxed);

        if !deafened && (peer_peak > 0.012 || rms > 0.005) {
            peer_speak_hold = peer_hold_limit;
            live.peer_speaking.store(true, Ordering::Relaxed);
        } else if peer_speak_hold > 0 {
            peer_speak_hold = peer_speak_hold.saturating_sub(frames as u32);
            if peer_speak_hold == 0 {
                live.peer_speaking.store(false, Ordering::Relaxed);
            }
        } else {
            live.peer_speaking.store(false, Ordering::Relaxed);
        }
    };

    let stream = build_f32_output_stream(&device, &config, sample_format, fill_out, err_fn)?;

    stream
        .play()
        .map_err(|e| AudioError::Stream(format!("Failed to start output stream: {e}")))?;

    Ok((
        P2pPlaybackHandle {
            _stream: stream,
            device_name,
            device_disconnected,
            underruns,
            skip_samples,
        },
        prod,
    ))
}

// ============================================================================
// PRE-CALL LOBBY MIC TEST (WITH OPTIONAL LOOPBACK MONITOR)
// ============================================================================

pub struct P2pMicTest {
    stop_flag: Arc<AtomicBool>,
    loopback_enabled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    input_device: Option<String>,
    output_device: Option<String>,
}

impl Default for P2pMicTest {
    fn default() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            loopback_enabled: Arc::new(AtomicBool::new(false)),
            worker: None,
            input_device: None,
            output_device: None,
        }
    }
}

impl P2pMicTest {
    pub fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    pub fn loopback(&self) -> bool {
        self.loopback_enabled.load(Ordering::Relaxed)
    }

    pub fn set_loopback(&self, on: bool) {
        self.loopback_enabled.store(on, Ordering::Relaxed);
    }

    pub fn start(
        &mut self,
        input_device: Option<String>,
        output_device: Option<String>,
        live: Arc<P2pLiveState>,
    ) -> Result<(), String> {
        self.stop();
        self.stop_flag.store(false, Ordering::SeqCst);
        self.input_device = input_device.clone();
        self.output_device = output_device.clone();

        let stop = Arc::clone(&self.stop_flag);
        let loopback = Arc::clone(&self.loopback_enabled);
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        let handle = thread::spawn(move || {
            let (cap, mut cons) =
                match start_p2p_capture(input_device.as_deref(), Arc::clone(&live)) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = init_tx.send(Err(e.to_string()));
                        return;
                    }
                };
            let mut pb = start_p2p_playback(output_device.as_deref(), Arc::clone(&live)).ok();
            let _ = init_tx.send(Ok(()));

            let mut buf = [0.0f32; P2P_FRAME_SAMPLES];
            while !stop.load(Ordering::Relaxed) {
                if cap.device_disconnected.load(Ordering::Relaxed) {
                    break;
                }
                if cons.occupied_len() >= P2P_FRAME_SAMPLES {
                    let n = cons.pop_slice(&mut buf);
                    if loopback.load(Ordering::Relaxed) {
                        if let Some((ref h, ref mut prod)) = pb {
                            if prod.occupied_len() > P2P_FRAME_SAMPLES * 8 {
                                h.skip_samples
                                    .fetch_add(P2P_FRAME_SAMPLES * 4, Ordering::Relaxed);
                            }
                            let _ = prod.push_slice(&buf[..n]);
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            drop(pb);
            drop(cap);
            live.reset_meters();
        });

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {
                self.worker = Some(handle);
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                self.stop_flag.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err("Timed out opening microphone for test.".to_string())
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }

    /// Hot-restart mic test if user changes devices while test is running.
    pub fn restart_if_devices_changed(
        &mut self,
        input_device: &Option<String>,
        output_device: &Option<String>,
        live: Arc<P2pLiveState>,
    ) -> Result<(), String> {
        if self.is_running()
            && (self.input_device != *input_device || self.output_device != *output_device)
        {
            self.start(input_device.clone(), output_device.clone(), live)?;
        }
        Ok(())
    }
}

impl Drop for P2pMicTest {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// DIRECTIONAL NONCE & METADATA PAYLOAD HELPERS
// ============================================================================

/// Construct directional non-overlapping nonce prefixes for full-duplex ChaCha20-Poly1305.
/// Guarantees zero nonce reuse across both audio AND control domains.
pub fn directional_nonce_prefixes(base: [u8; 4]) -> ([u8; 4], [u8; 4]) {
    let mut host_prefix = base;
    host_prefix[0] &= 0x3F; // bit 7 = 0 (audio domain), bit 6 = 0 (Host->Joiner)
    host_prefix[1] &= 0x7F; // bit 7 = 0 (Host->Joiner control domain)

    let mut joiner_prefix = host_prefix;
    joiner_prefix[0] |= 0x40; // bit 6 = 1 (Joiner->Host audio)
    joiner_prefix[1] |= 0x80; // bit 7 = 1 (Joiner->Host control)

    (host_prefix, joiner_prefix)
}

fn encode_meta_payload(flags: u8, display_name: &str) -> Vec<u8> {
    // Truncate cleanly on a UTF-8 character boundary <= 64 bytes
    let mut end = display_name.len().min(64);
    while end > 0 && !display_name.is_char_boundary(end) {
        end -= 1;
    }
    let name_bytes = &display_name.as_bytes()[..end];
    let mut out = Vec::with_capacity(2 + name_bytes.len());
    out.push(flags);
    out.push(name_bytes.len() as u8);
    out.extend_from_slice(name_bytes);
    out
}

fn decode_meta_payload(pt: &[u8]) -> Option<(u8, String)> {
    if pt.len() < 2 {
        return None;
    }
    let flags = pt[0];
    let len = (pt[1] as usize).min(pt.len().saturating_sub(2)).min(64);
    let name = String::from_utf8_lossy(&pt[2..2 + len]).trim().to_string();
    Some((flags, name))
}

// ============================================================================
// P2P CALL MANAGER (PUBLIC API FOR UI)
// ============================================================================

pub struct P2pCallManager {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    cmd_tx: Option<Sender<CallCommand>>,
    state: Arc<Mutex<P2pCallState>>,
    banner: Arc<Mutex<Option<StatusBanner>>>,
    peer_status: Arc<Mutex<PeerStatus>>,
    connected_since: Arc<Mutex<Option<Instant>>>,
    active_input_name: Arc<Mutex<String>>,
    active_output_name: Arc<Mutex<String>>,

    pub live: Arc<P2pLiveState>,
    pub telemetry: Arc<P2pTelemetry>,
    pub mic_test: P2pMicTest,
}

impl Default for P2pCallManager {
    fn default() -> Self {
        Self::new()
    }
}

impl P2pCallManager {
    pub fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
            cmd_tx: None,
            state: Arc::new(Mutex::new(P2pCallState::Idle)),
            banner: Arc::new(Mutex::new(None)),
            peer_status: Arc::new(Mutex::new(PeerStatus::default())),
            connected_since: Arc::new(Mutex::new(None)),
            active_input_name: Arc::new(Mutex::new(String::new())),
            active_output_name: Arc::new(Mutex::new(String::new())),
            live: Arc::new(P2pLiveState::default()),
            telemetry: Arc::new(P2pTelemetry::default()),
            mic_test: P2pMicTest::default(),
        }
    }

    pub fn state(&self) -> P2pCallState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or(P2pCallState::Idle)
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state(), P2pCallState::Idle)
    }

    pub fn banner(&self) -> Option<StatusBanner> {
        self.banner.lock().ok().and_then(|b| b.clone())
    }

    pub fn set_banner(&self, level: BannerLevel, msg: impl Into<String>) {
        if let Ok(mut b) = self.banner.lock() {
            *b = Some(StatusBanner {
                level,
                message: msg.into(),
            });
        }
    }

    pub fn clear_banner(&self) {
        if let Ok(mut b) = self.banner.lock() {
            *b = None;
        }
    }

    pub fn peer_status(&self) -> PeerStatus {
        self.peer_status
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    pub fn active_input_name(&self) -> String {
        self.active_input_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn active_output_name(&self) -> String {
        self.active_output_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn call_elapsed(&self) -> Option<Duration> {
        self.connected_since
            .lock()
            .ok()
            .and_then(|opt| opt.map(|t| t.elapsed()))
    }

    /// Hot-swap microphone mid-call without dropping the encrypted session.
    pub fn swap_input_device(&self, device: Option<String>) {
        if let Some(ref tx) = self.cmd_tx {
            let _ = tx.send(CallCommand::SwapInput(device));
        }
    }

    /// Hot-swap speakers/headphones mid-call without dropping the encrypted session.
    pub fn swap_output_device(&self, device: Option<String>) {
        if let Some(ref tx) = self.cmd_tx {
            let _ = tx.send(CallCommand::SwapOutput(device));
        }
    }

    /// Start Hosting or Joining an encrypted full-duplex P2P call.
    pub fn start_call(&mut self, cfg: P2pCallConfig, passphrase: String) {
        self.mic_test.stop();
        self.leave_call();

        if passphrase.trim().len() < 4 {
            self.set_banner(
                BannerLevel::Error,
                "Enter a shared Room Code / Passphrase (at least 4 characters) before starting.",
            );
            return;
        }

        if cfg.role == P2pCallRole::Join && cfg.target_address.trim().is_empty() {
            self.set_banner(
                BannerLevel::Error,
                "Enter a Peer IP, Tailscale address, IPv6 address, or paste an Invite Link to join.",
            );
            return;
        }

        self.clear_banner();
        if passphrase.trim().len() < 10 {
            self.set_banner(
                BannerLevel::Warning,
                "Short room code (<10 chars) is vulnerable to offline guessing. Use Generate for a stronger secret.",
            );
        }
        self.live.sync_from_config(&cfg);
        self.live.reset_meters();
        self.telemetry.reset();
        if let Ok(mut ps) = self.peer_status.lock() {
            *ps = PeerStatus::default();
        }
        if let Ok(mut cs) = self.connected_since.lock() {
            *cs = None;
        }

        self.stop_flag.store(false, Ordering::SeqCst);
        set_p2p_state(&self.state, P2pCallState::Starting);

        let (cmd_tx, cmd_rx) = mpsc::channel();
        self.cmd_tx = Some(cmd_tx);

        let stop = Arc::clone(&self.stop_flag);
        let state = Arc::clone(&self.state);
        let banner = Arc::clone(&self.banner);
        let peer_status = Arc::clone(&self.peer_status);
        let connected_since = Arc::clone(&self.connected_since);
        let active_in = Arc::clone(&self.active_input_name);
        let active_out = Arc::clone(&self.active_output_name);
        let live = Arc::clone(&self.live);
        let telemetry = Arc::clone(&self.telemetry);
        let secret = Zeroizing::new(passphrase);

        let handle = thread::spawn(move || {
            let ctx = WorkerCtx {
                cfg,
                passphrase: secret,
                stop,
                cmd_rx,
                state,
                banner,
                peer_status,
                connected_since,
                active_in,
                active_out,
                live,
                telemetry,
            };
            match ctx.cfg.role {
                P2pCallRole::Host => run_host_call(ctx),
                P2pCallRole::Join => run_join_call(ctx),
            }
        });

        self.worker = Some(handle);
    }

    /// Cleanly leave the call, stop audio streams, join background threads, and zeroize keys.
    pub fn leave_call(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.cmd_tx = None;
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        set_p2p_state(&self.state, P2pCallState::Idle);
        if let Ok(mut cs) = self.connected_since.lock() {
            *cs = None;
        }
        self.live.reset_meters();
    }
}

impl Drop for P2pCallManager {
    fn drop(&mut self) {
        self.mic_test.stop();
        self.leave_call();
    }
}

struct WorkerCtx {
    cfg: P2pCallConfig,
    passphrase: Zeroizing<String>,
    stop: Arc<AtomicBool>,
    cmd_rx: Receiver<CallCommand>,
    state: Arc<Mutex<P2pCallState>>,
    banner: Arc<Mutex<Option<StatusBanner>>>,
    peer_status: Arc<Mutex<PeerStatus>>,
    connected_since: Arc<Mutex<Option<Instant>>>,
    active_in: Arc<Mutex<String>>,
    active_out: Arc<Mutex<String>>,
    live: Arc<P2pLiveState>,
    telemetry: Arc<P2pTelemetry>,
}

fn set_p2p_state(slot: &Arc<Mutex<P2pCallState>>, next: P2pCallState) {
    if let Ok(mut g) = slot.lock() {
        *g = next;
    }
}

fn emit_p2p_banner(
    slot: &Arc<Mutex<Option<StatusBanner>>>,
    level: BannerLevel,
    msg: impl Into<String>,
) {
    if let Ok(mut g) = slot.lock() {
        *g = Some(StatusBanner {
            level,
            message: msg.into(),
        });
    }
}

// ============================================================================
// HOST WORKER (BINDS DUAL-STACK `[::]:<port>`, WAITS FOR PEER, FULL-DUPLEX)
// ============================================================================

struct PendingP2pChallenge {
    host_nonce: [u8; 16],
    server_challenge: [u8; 16],
    nonce_prefix: [u8; 4],
    created: Instant,
}

fn run_host_call(mut ctx: WorkerCtx) {
    let (socket, _is_v6, dual_stack) =
        match create_low_latency_udp_socket(ctx.cfg.port, IpPreference::AutoDualStack) {
            Ok(s) => s,
            Err(e) => {
                emit_p2p_banner(&ctx.banner, BannerLevel::Error, e);
                set_p2p_state(&ctx.state, P2pCallState::Idle);
                return;
            }
        };
    tune_udp_socket_for_high_throughput(&socket);

    set_p2p_state(
        &ctx.state,
        P2pCallState::Connecting {
            detail: "Deriving Argon2id room key...".to_string(),
        },
    );

    let mut session_salt = handshake::random_bytes_16();
    let mut listen_key = match SessionKey::derive(ctx.passphrase.as_str(), &session_salt) {
        Ok(k) => k,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Key derivation failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };

    // Open local audio streams immediately so mute/deafen chimes and hot-swap work even while waiting
    let (mut capture_opt, mut playback_opt) = open_initial_audio_streams(&ctx);

    const MAX_PENDING_HANDSHAKES: usize = 256;
    const MAX_PENDING_PER_IP: usize = 4;
    let mut rate_limiter = AuthRateLimiter::default();
    let mut pending: HashMap<SocketAddr, PendingP2pChallenge> = HashMap::new();
    let mut last_pending_prune = Instant::now();
    let mut recv_buf = [0u8; 4096];

    set_p2p_state(
        &ctx.state,
        P2pCallState::WaitingForPeer {
            port: ctx.cfg.port,
            dual_stack,
        },
    );

    while !ctx.stop.load(Ordering::Relaxed) {
        // Handle device hot-swap commands even while waiting in the room
        drain_waiting_commands(&mut ctx, &mut capture_opt, &mut playback_opt);

        if last_pending_prune.elapsed() >= Duration::from_secs(1) {
            pending.retain(|_, p| p.created.elapsed() < Duration::from_secs(10));
            last_pending_prune = Instant::now();
        }

        let Ok((len, src)) = socket.recv_from(&mut recv_buf) else {
            continue;
        };

        let pkt = &recv_buf[..len];
        if pkt.len() < 5 || pkt[0..4] != PROTOCOL_MAGIC {
            continue;
        }

        let norm_ip = normalize_ip(src.ip());
        match PacketType::from_u8(pkt[4]) {
            Some(PacketType::Hello) => {
                let Ok(host_nonce) = handshake::parse_hello(pkt) else {
                    continue;
                };
                if !rate_limiter.is_allowed(norm_ip) {
                    let rej =
                        handshake::build_auth_reject(&host_nonce, AuthRejectReason::RateLimited);
                    let _ = socket.send_to(&rej, src);
                    continue;
                }
                if !pending.contains_key(&src) {
                    if pending.len() >= MAX_PENDING_HANDSHAKES {
                        pending.retain(|_, p| p.created.elapsed() < Duration::from_secs(10));
                        if pending.len() >= MAX_PENDING_HANDSHAKES {
                            continue;
                        }
                    }
                    let same_ip_count = pending
                        .keys()
                        .filter(|addr| addr.ip() == src.ip())
                        .count();
                    if same_ip_count >= MAX_PENDING_PER_IP {
                        continue;
                    }
                }
                let entry = pending.entry(src).or_insert_with(|| PendingP2pChallenge {
                    host_nonce,
                    server_challenge: handshake::random_bytes_16(),
                    nonce_prefix: handshake::random_nonce_prefix(),
                    created: Instant::now(),
                });
                if entry.host_nonce != host_nonce {
                    entry.host_nonce = host_nonce;
                    entry.server_challenge = handshake::random_bytes_16();
                    entry.nonce_prefix = handshake::random_nonce_prefix();
                    entry.created = Instant::now();
                }
                let ch_pkt = handshake::build_challenge(
                    &entry.host_nonce,
                    &session_salt,
                    &entry.server_challenge,
                    &entry.nonce_prefix,
                );
                let _ = socket.send_to(&ch_pkt, src);
            }
            Some(PacketType::AuthResponse) => {
                if !rate_limiter.is_allowed(norm_ip) {
                    if pkt.len() >= 21 {
                        let mut hn = [0u8; 16];
                        hn.copy_from_slice(&pkt[5..21]);
                        let rej = handshake::build_auth_reject(&hn, AuthRejectReason::RateLimited);
                        let _ = socket.send_to(&rej, src);
                    }
                    continue;
                }

                let Some(pend) = pending.get(&src) else {
                    continue;
                };

                match handshake::verify_auth_response(
                    &listen_key,
                    pkt,
                    &pend.host_nonce,
                    &pend.server_challenge,
                ) {
                    Ok(audio_cfg) => {
                        rate_limiter.record_success(norm_ip);
                        let nonce_prefix = pend.nonce_prefix;
                        let host_nonce = pend.host_nonce;
                        let server_challenge = pend.server_challenge;
                        pending.remove(&src);

                        let ok_pkt = handshake::build_auth_ok(
                            &listen_key,
                            &host_nonce,
                            &server_challenge,
                            &nonce_prefix,
                        )
                        .ok();
                        if let Some(ref ok_bytes) = ok_pkt {
                            for _ in 0..3 {
                                let _ = socket.send_to(ok_bytes, src);
                            }
                        }

                        // Derive a unique per-session subkey bound to this handshake transcript
                        let Ok(stream_key) = listen_key.derive_session_subkey(
                            &host_nonce,
                            &server_challenge,
                            &nonce_prefix,
                        ) else {
                            continue;
                        };
                        let (host_prefix, joiner_prefix) = directional_nonce_prefixes(nonce_prefix);
                        let Ok(video_key) = stream_key.derive_video_subkey(&nonce_prefix) else {
                            continue;
                        };
                        let Ok(camera_key) = stream_key.derive_camera_subkey(&nonce_prefix) else {
                            continue;
                        };
                        let tx_cipher = SessionCipher::new(stream_key.clone_key(), host_prefix);
                        let rx_cipher = SessionCipher::new(stream_key.clone_key(), joiner_prefix);
                        let tx_video_cipher =
                            SessionCipher::new(video_key.clone_key(), host_prefix);
                        let rx_video_cipher = SessionCipher::new(video_key, joiner_prefix);
                        let tx_camera_cipher =
                            SessionCipher::new(camera_key.clone_key(), host_prefix);
                        let rx_camera_cipher = SessionCipher::new(camera_key, joiner_prefix);

                        let codec = CodecMode::from_id(audio_cfg.codec_id);
                        run_active_full_duplex(
                            &socket,
                            src,
                            stream_key,
                            host_prefix,
                            joiner_prefix,
                            true,
                            tx_cipher,
                            rx_cipher,
                            tx_video_cipher,
                            rx_video_cipher,
                            tx_camera_cipher,
                            rx_camera_cipher,
                            codec,
                            ok_pkt.as_deref(),
                            &mut ctx,
                            &mut capture_opt,
                            &mut playback_opt,
                        );

                        // Restore blocking read timeout for listening loop if still hosting
                        let _ = socket.set_nonblocking(false);
                        let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));

                        if !ctx.stop.load(Ordering::Relaxed) {
                            ctx.live.play_cue(AudioCue::PeerLeft);
                            if let Ok(mut cs) = ctx.connected_since.lock() {
                                *cs = None;
                            }
                            if let Ok(mut ps) = ctx.peer_status.lock() {
                                *ps = PeerStatus::default();
                            }
                            // Rotate per-session salt for the next caller
                            let next_salt = handshake::random_bytes_16();
                            if let Ok(next_key) =
                                SessionKey::derive(ctx.passphrase.as_str(), &next_salt)
                            {
                                session_salt = next_salt;
                                listen_key = next_key;
                                pending.clear();
                            }
                            set_p2p_state(
                                &ctx.state,
                                P2pCallState::WaitingForPeer {
                                    port: ctx.cfg.port,
                                    dual_stack,
                                },
                            );
                        }
                    }
                    Err(_) => {
                        let locked = rate_limiter.record_failure(norm_ip);
                        let reason = if locked {
                            AuthRejectReason::RateLimited
                        } else {
                            AuthRejectReason::WrongPassword
                        };
                        let rej = handshake::build_auth_reject(&pend.host_nonce, reason);
                        let _ = socket.send_to(&rej, src);
                        emit_p2p_banner(
                            &ctx.banner,
                            BannerLevel::Warning,
                            format!(
                                "Rejected join attempt from {norm_ip}: incorrect room passphrase{}",
                                if locked { " (rate-limited 30s)" } else { "" }
                            ),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    drop(capture_opt);
    drop(playback_opt);
    drop(listen_key);
    ctx.live.reset_meters();
    set_p2p_state(&ctx.state, P2pCallState::Idle);
}

// ============================================================================
// JOINER WORKER (RESOLVES LAN / IPv4 / IPv6 / DDNS / TAILSCALE, HANDSHAKES)
// ============================================================================

fn run_join_call(mut ctx: WorkerCtx) {
    let target_input = ctx.cfg.target_address.trim().to_string();
    let (host_str, port_eff) = match parse_invite_link(&target_input) {
        Ok(parsed) => (parsed.host, parsed.port.unwrap_or(ctx.cfg.port)),
        Err(e) => {
            emit_p2p_banner(&ctx.banner, BannerLevel::Error, e);
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };

    set_p2p_state(
        &ctx.state,
        P2pCallState::Connecting {
            detail: format!("Resolving {host_str}:{port_eff}..."),
        },
    );

    let candidates =
        match resolve_target_candidates(&host_str, port_eff, IpPreference::AutoDualStack) {
            Ok(list) => list,
            Err(e) => {
                emit_p2p_banner(&ctx.banner, BannerLevel::Error, e);
                set_p2p_state(&ctx.state, P2pCallState::Idle);
                return;
            }
        };

    let (socket, socket_is_v6, _) =
        match create_low_latency_udp_socket(0, IpPreference::AutoDualStack) {
            Ok(s) => s,
            Err(e) => {
                emit_p2p_banner(&ctx.banner, BannerLevel::Error, e);
                set_p2p_state(&ctx.state, P2pCallState::Idle);
                return;
            }
        };
    tune_udp_socket_for_high_throughput(&socket);

    let probe_targets: Vec<SocketAddr> = candidates
        .iter()
        .filter_map(|&a| adapt_target_for_socket(a, socket_is_v6))
        .collect();

    if probe_targets.is_empty() {
        emit_p2p_banner(
            &ctx.banner,
            BannerLevel::Error,
            "Target requires IPv6, but IPv6 networking is unavailable on this machine.",
        );
        set_p2p_state(&ctx.state, P2pCallState::Idle);
        return;
    }

    let primary_display = format_peer(probe_targets[0]);
    set_p2p_state(
        &ctx.state,
        P2pCallState::Connecting {
            detail: format!("Calling {primary_display}..."),
        },
    );

    let host_nonce = handshake::random_bytes_16();
    let hello_pkt = handshake::build_hello(&host_nonce);
    let mut recv_buf = [0u8; 4096];

    let mut challenge_opt = None;
    let mut active_target = None;
    let start_t = Instant::now();
    let deadline = start_t + Duration::from_secs(7);
    let mut last_send = Instant::now() - Duration::from_secs(1);

    while !ctx.stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        if last_send.elapsed() >= Duration::from_millis(300) {
            let count = if start_t.elapsed() < Duration::from_millis(150) {
                1
            } else {
                probe_targets.len().min(4)
            };
            for &dst in &probe_targets[..count] {
                let _ = socket.send_to(&hello_pkt, dst);
            }
            last_send = Instant::now();
        }
        if let Ok((len, from)) = socket.recv_from(&mut recv_buf) {
            if !probe_targets.contains(&from) {
                continue;
            }
            if let Ok((rx_nonce, reason)) = handshake::parse_auth_reject(&recv_buf[..len]) {
                if rx_nonce == host_nonce {
                    emit_p2p_banner(&ctx.banner, BannerLevel::Error, reason.message());
                    set_p2p_state(&ctx.state, P2pCallState::Idle);
                    return;
                }
            }
            if let Ok(ch) = handshake::parse_challenge(&recv_buf[..len]) {
                if ch.host_nonce == host_nonce {
                    challenge_opt = Some(ch);
                    active_target = Some(from);
                    break;
                }
            }
        }
    }

    if ctx.stop.load(Ordering::Relaxed) {
        set_p2p_state(&ctx.state, P2pCallState::Idle);
        return;
    }

    let (Some(challenge), Some(target_addr)) = (challenge_opt, active_target) else {
        emit_p2p_banner(
            &ctx.banner,
            BannerLevel::Error,
            format!(
                "Peer unreachable at {primary_display}. Ensure the Host started the call and UDP port {port_eff} is reachable (LAN / Tailscale / IPv6 / port-forwarded)."
            ),
        );
        set_p2p_state(&ctx.state, P2pCallState::Idle);
        return;
    };

    set_p2p_state(
        &ctx.state,
        P2pCallState::Connecting {
            detail: "Deriving Argon2id session key...".to_string(),
        },
    );

    let session_key = match SessionKey::derive(ctx.passphrase.as_str(), &challenge.salt) {
        Ok(k) => k,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Key derivation failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };

    let desired_codec = if ctx.cfg.use_opus {
        CodecMode::Opus
    } else {
        CodecMode::Pcm16
    };
    let audio_cfg = HandshakeAudioConfig {
        sample_rate: P2P_SAMPLE_RATE,
        channels: P2P_CHANNELS as u8,
        frame_size: P2P_FRAME_SAMPLES as u16,
        codec_id: desired_codec.id(),
    };

    let auth_req = match handshake::build_auth_response(
        &session_key,
        &host_nonce,
        &challenge.server_challenge,
        audio_cfg,
    ) {
        Ok(p) => p,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Auth packet build failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };

    let auth_deadline = Instant::now() + Duration::from_secs(5);
    let mut last_auth_send = Instant::now() - Duration::from_secs(1);
    let mut authenticated = false;

    while !ctx.stop.load(Ordering::Relaxed) && Instant::now() < auth_deadline {
        if last_auth_send.elapsed() >= Duration::from_millis(300) {
            let _ = socket.send_to(&auth_req, target_addr);
            last_auth_send = Instant::now();
        }
        if let Ok((len, from)) = socket.recv_from(&mut recv_buf) {
            if from != target_addr {
                continue;
            }
            if let Ok((rx_nonce, reason)) = handshake::parse_auth_reject(&recv_buf[..len]) {
                if rx_nonce == host_nonce {
                    emit_p2p_banner(&ctx.banner, BannerLevel::Error, reason.message());
                    set_p2p_state(&ctx.state, P2pCallState::Idle);
                    return;
                }
            }
            if handshake::verify_auth_ok(
                &session_key,
                &recv_buf[..len],
                &host_nonce,
                &challenge.server_challenge,
                &challenge.nonce_prefix,
            )
            .is_ok()
            {
                authenticated = true;
                break;
            }
        }
    }

    if !authenticated {
        if !ctx.stop.load(Ordering::Relaxed) {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                "Wrong passphrase or handshake timed out.",
            );
        }
        set_p2p_state(&ctx.state, P2pCallState::Idle);
        return;
    }

    let stream_key = match session_key.derive_session_subkey(
        &host_nonce,
        &challenge.server_challenge,
        &challenge.nonce_prefix,
    ) {
        Ok(k) => k,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Session key derivation failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };
    let (host_prefix, joiner_prefix) = directional_nonce_prefixes(challenge.nonce_prefix);
    let video_key = match stream_key.derive_video_subkey(&challenge.nonce_prefix) {
        Ok(k) => k,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Video key derivation failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };
    let camera_key = match stream_key.derive_camera_subkey(&challenge.nonce_prefix) {
        Ok(k) => k,
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Camera key derivation failed: {e}"),
            );
            set_p2p_state(&ctx.state, P2pCallState::Idle);
            return;
        }
    };
    let tx_cipher = SessionCipher::new(stream_key.clone_key(), joiner_prefix);
    let rx_cipher = SessionCipher::new(stream_key.clone_key(), host_prefix);
    let tx_video_cipher = SessionCipher::new(video_key.clone_key(), joiner_prefix);
    let rx_video_cipher = SessionCipher::new(video_key, host_prefix);
    let tx_camera_cipher = SessionCipher::new(camera_key.clone_key(), joiner_prefix);
    let rx_camera_cipher = SessionCipher::new(camera_key, host_prefix);

    let (mut capture_opt, mut playback_opt) = open_initial_audio_streams(&ctx);

    run_active_full_duplex(
        &socket,
        target_addr,
        stream_key,
        joiner_prefix,
        host_prefix,
        false,
        tx_cipher,
        rx_cipher,
        tx_video_cipher,
        rx_video_cipher,
        tx_camera_cipher,
        rx_camera_cipher,
        desired_codec,
        None,
        &mut ctx,
        &mut capture_opt,
        &mut playback_opt,
    );

    if !ctx.stop.load(Ordering::Relaxed) {
        ctx.live.play_cue(AudioCue::PeerLeft);
        thread::sleep(Duration::from_millis(280));
    }

    drop(capture_opt);
    drop(playback_opt);
    ctx.live.reset_meters();
    set_p2p_state(&ctx.state, P2pCallState::Idle);
}

// ============================================================================
// AUDIO STREAM OPENING & LIVE MID-CALL HOT-SWAP HELPERS
// ============================================================================

type OptCaptureStream = Option<(P2pCaptureHandle, HeapCons<f32>)>;
type OptPlaybackStream = Option<(P2pPlaybackHandle, HeapProd<f32>)>;

fn open_initial_audio_streams(ctx: &WorkerCtx) -> (OptCaptureStream, OptPlaybackStream) {
    let cap = match start_p2p_capture(ctx.cfg.input_device.as_deref(), Arc::clone(&ctx.live)) {
        Ok(pair) => {
            if let Ok(mut n) = ctx.active_in.lock() {
                *n = pair.0.device_name.clone();
            }
            Some(pair)
        }
        Err(e) => {
            // Try system default gracefully if preferred device was unplugged
            if ctx.cfg.input_device.is_some() {
                if let Ok(pair) = start_p2p_capture(None, Arc::clone(&ctx.live)) {
                    emit_p2p_banner(
                        &ctx.banner,
                        BannerLevel::Warning,
                        format!("{e} Switched to '{}'.", pair.0.device_name),
                    );
                    if let Ok(mut n) = ctx.active_in.lock() {
                        *n = pair.0.device_name.clone();
                    }
                    Some(pair)
                } else {
                    emit_p2p_banner(&ctx.banner, BannerLevel::Error, e.to_string());
                    None
                }
            } else {
                emit_p2p_banner(&ctx.banner, BannerLevel::Error, e.to_string());
                None
            }
        }
    };

    let pb = match start_p2p_playback(ctx.cfg.output_device.as_deref(), Arc::clone(&ctx.live)) {
        Ok(pair) => {
            if let Ok(mut n) = ctx.active_out.lock() {
                *n = pair.0.device_name.clone();
            }
            Some(pair)
        }
        Err(e) => {
            if ctx.cfg.output_device.is_some() {
                if let Ok(pair) = start_p2p_playback(None, Arc::clone(&ctx.live)) {
                    emit_p2p_banner(
                        &ctx.banner,
                        BannerLevel::Warning,
                        format!("{e} Switched to '{}'.", pair.0.device_name),
                    );
                    if let Ok(mut n) = ctx.active_out.lock() {
                        *n = pair.0.device_name.clone();
                    }
                    Some(pair)
                } else {
                    emit_p2p_banner(&ctx.banner, BannerLevel::Error, e.to_string());
                    None
                }
            } else {
                emit_p2p_banner(&ctx.banner, BannerLevel::Error, e.to_string());
                None
            }
        }
    };

    (cap, pb)
}

fn swap_input_live(
    ctx: &mut WorkerCtx,
    requested: Option<String>,
    capture_opt: &mut Option<(P2pCaptureHandle, HeapCons<f32>)>,
) {
    // Drop existing capture stream cleanly before opening the replacement
    *capture_opt = None;
    ctx.cfg.input_device = requested.clone();
    match start_p2p_capture(requested.as_deref(), Arc::clone(&ctx.live)) {
        Ok(pair) => {
            let name = pair.0.device_name.clone();
            if let Ok(mut n) = ctx.active_in.lock() {
                *n = name.clone();
            }
            *capture_opt = Some(pair);
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Info,
                format!("Switched microphone to '{name}' (live)."),
            );
        }
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Microphone switch failed: {e}"),
            );
            // Attempt automatic fallback to default microphone so call never dies
            if requested.is_some() {
                if let Ok(pair) = start_p2p_capture(None, Arc::clone(&ctx.live)) {
                    if let Ok(mut n) = ctx.active_in.lock() {
                        *n = pair.0.device_name.clone();
                    }
                    *capture_opt = Some(pair);
                }
            }
        }
    }
}

fn swap_output_live(
    ctx: &mut WorkerCtx,
    requested: Option<String>,
    playback_opt: &mut Option<(P2pPlaybackHandle, HeapProd<f32>)>,
) {
    *playback_opt = None;
    ctx.cfg.output_device = requested.clone();
    match start_p2p_playback(requested.as_deref(), Arc::clone(&ctx.live)) {
        Ok(pair) => {
            let name = pair.0.device_name.clone();
            if let Ok(mut n) = ctx.active_out.lock() {
                *n = name.clone();
            }
            *playback_opt = Some(pair);
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Info,
                format!("Switched output device to '{name}' (live)."),
            );
        }
        Err(e) => {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Error,
                format!("Output switch failed: {e}"),
            );
            if requested.is_some() {
                if let Ok(pair) = start_p2p_playback(None, Arc::clone(&ctx.live)) {
                    if let Ok(mut n) = ctx.active_out.lock() {
                        *n = pair.0.device_name.clone();
                    }
                    *playback_opt = Some(pair);
                }
            }
        }
    }
}

fn drain_waiting_commands(
    ctx: &mut WorkerCtx,
    capture_opt: &mut Option<(P2pCaptureHandle, HeapCons<f32>)>,
    playback_opt: &mut Option<(P2pPlaybackHandle, HeapProd<f32>)>,
) {
    let mut cmds = Vec::new();
    while let Ok(cmd) = ctx.cmd_rx.try_recv() {
        cmds.push(cmd);
    }
    for cmd in cmds {
        match cmd {
            CallCommand::SwapInput(dev) => swap_input_live(ctx, dev, capture_opt),
            CallCommand::SwapOutput(dev) => swap_output_live(ctx, dev, playback_opt),
        }
    }
}

// ============================================================================
// FULL-DUPLEX ENCRYPTED CALL LOOP (ZERO-DROP HOT-SWAP + RTT + METADATA)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn run_active_full_duplex(
    socket: &UdpSocket,
    peer: SocketAddr,
    base_stream_key: SessionKey,
    my_prefix: [u8; 4],
    peer_prefix: [u8; 4],
    is_host: bool,
    mut tx_cipher: SessionCipher,
    mut rx_cipher: SessionCipher,
    mut tx_video_cipher: SessionCipher,
    mut rx_video_cipher: SessionCipher,
    mut tx_camera_cipher: SessionCipher,
    mut rx_camera_cipher: SessionCipher,
    desired_codec: CodecMode,
    auth_ok_resend: Option<&[u8]>,
    ctx: &mut WorkerCtx,
    capture_opt: &mut Option<(P2pCaptureHandle, HeapCons<f32>)>,
    playback_opt: &mut Option<(P2pPlaybackHandle, HeapProd<f32>)>,
) {
    let _ = socket.set_nonblocking(true);

    let mut opus_enc = if desired_codec == CodecMode::Opus {
        match OpusEncoder::new(P2P_SAMPLE_RATE as i32, P2P_CHANNELS, Application::Voip) {
            Ok(mut enc) => {
                enc.bitrate_bps = 48_000;
                Some(enc)
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let mut opus_dec = OpusDecoder::new(P2P_SAMPLE_RATE as i32, P2P_CHANNELS).ok();

    let mut active_codec = if opus_enc.is_some() {
        CodecMode::Opus
    } else {
        CodecMode::Pcm16
    };

    let peer_display = format_peer(peer);
    let fingerprint = tx_cipher.fingerprint().to_string();

    ctx.telemetry.reset();
    if let Ok(mut cs) = ctx.connected_since.lock() {
        *cs = Some(Instant::now());
    }
    if let Ok(mut ps) = ctx.peer_status.lock() {
        ps.display_name = "Peer".to_string();
    }

    set_p2p_state(
        &ctx.state,
        P2pCallState::InCall {
            peer_addr: peer_display.clone(),
            fingerprint: fingerprint.clone(),
            codec: active_codec,
        },
    );
    ctx.live.play_cue(AudioCue::PeerJoined);

    // Post-handshake ephemeral X25519 forward-secrecy ratchet state (backward-compatible with VLK1 mobile)
    let (eph_secret, my_eph_pub) = x25519::EphemeralSecret::generate();
    let mut eph_secret_opt = Some(eph_secret);
    let mut base_key_opt = Some(base_stream_key);
    let mut initial_ratchet_tx_opt = Some(SessionCipher::new(
        base_key_opt.as_ref().unwrap().clone_key(),
        my_prefix,
    ));
    let mut initial_ratchet_rx_opt = Some(SessionCipher::new(
        base_key_opt.as_ref().unwrap().clone_key(),
        peer_prefix,
    ));
    let mut initial_ratchet_tx_seq: u64 = 10_000_000;
    let mut last_ratchet_rx_seq: u64 = 0;
    let mut last_ratchet_offer = Instant::now() - Duration::from_secs(1);
    let mut pending_pfs_tx: Option<(SessionCipher, SessionCipher, SessionCipher)> = None;
    let mut pending_pfs_rx: Option<(SessionCipher, SessionCipher, SessionCipher)> = None;
    let mut tx_pfs_promoted = false;
    let mut rx_pfs_promoted = false;

    let mut replay_window = ReplayWindow::new();
    let mut video_replay_window = WideReplayWindow::new();
    let mut cam_replay_window = WideReplayWindow::new();
    let mut pfs_audio_replay = ReplayWindow::new();
    let mut pfs_video_replay = WideReplayWindow::new();
    let mut pfs_cam_replay = WideReplayWindow::new();
    let mut expected_rx_seq: Option<u64> = None;

    let mut tx_audio_seq: u64 = 1;
    let mut tx_ctrl_seq: u64 = 1;
    let mut last_ping_rx_seq: u64 = 0;
    let mut last_pong_rx_seq: u64 = 0;
    let mut last_meta_rx_seq: u64 = 0;
    let mut pending_ping_ts: [u64; 4] = [0; 4];
    let mut pending_ping_idx: usize = 0;

    let mut frame_f32 = [0.0f32; P2P_FRAME_SAMPLES];
    let mut payload_buf = [0u8; P2P_FRAME_SAMPLES * 2 + 64];
    let mut wire_buf = Vec::with_capacity(P2P_FRAME_SAMPLES * 2 + 96);
    let mut video_wire_buf = Vec::with_capacity(1400);
    let mut recv_buf = [0u8; 4096];
    let mut plaintext_buf = Vec::with_capacity(4096);
    let mut decode_f32 = [0.0f32; P2P_FRAME_SAMPLES * 2];

    let session_start = Instant::now();
    let mut last_ping_sent = Instant::now() - Duration::from_secs(2);
    let mut last_meta_sent = Instant::now() - Duration::from_secs(2);
    let mut last_net_feed = Instant::now() - Duration::from_secs(1);
    let mut last_peer_activity = Instant::now();
    let mut last_busy_reply = Instant::now() - Duration::from_secs(1);
    let mut last_sent_flags: u8 = u8::MAX;

    let mut video_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut video_frame: u32 = 0;
    let mut tx_video_seq: u64 = 1; // monotonic within active video key
    let mut tx_video_bytes_win: u64 = 0;
    let mut tx_video_rate_at = Instant::now();
    let mut cam_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut cam_frame: u32 = 0;
    let mut tx_cam_seq: u64 = 1; // monotonic within active camera key
    let mut tx_cam_bytes_win: u64 = 0;
    let mut tx_cam_rate_at = Instant::now();
    let mut cam_wire_buf = Vec::with_capacity(1400);
    let mut high_res_timer: Option<crate::screen::HighResTimerGuard> = None;
    ctx.live.screen.set_in_call(true);
    ctx.live.camera.set_in_call(true);

    while !ctx.stop.load(Ordering::Relaxed) {
        // 1. Handle live UI commands (hot-swap input/output)
        let mut cmds = Vec::new();
        while let Ok(cmd) = ctx.cmd_rx.try_recv() {
            cmds.push(cmd);
        }
        for cmd in cmds {
            match cmd {
                CallCommand::SwapInput(dev) => swap_input_live(ctx, dev, capture_opt),
                CallCommand::SwapOutput(dev) => swap_output_live(ctx, dev, playback_opt),
            }
        }

        // 2. Graceful mid-call unplugged device detection & fallback (NEVER drops the call!)
        let input_unplugged = capture_opt
            .as_ref()
            .is_some_and(|(h, _)| h.device_disconnected.load(Ordering::Relaxed));
        if input_unplugged {
            let old_name = capture_opt
                .as_ref()
                .map(|(h, _)| h.device_name.clone())
                .unwrap_or_else(|| "Microphone".to_string());
            *capture_opt = None;
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                format!(
                    "Microphone '{old_name}' was unplugged. Attempting fallback to default mic (call stays live)..."
                ),
            );
            thread::sleep(Duration::from_millis(120));
            if let Ok(pair) = start_p2p_capture(None, Arc::clone(&ctx.live)) {
                let new_name = pair.0.device_name.clone();
                if let Ok(mut n) = ctx.active_in.lock() {
                    *n = new_name.clone();
                }
                *capture_opt = Some(pair);
                emit_p2p_banner(
                    &ctx.banner,
                    BannerLevel::Info,
                    format!("Fallback microphone active: '{new_name}'."),
                );
            } else {
                emit_p2p_banner(
                    &ctx.banner,
                    BannerLevel::Error,
                    "No microphone available. Reconnect a headset and select it from the Mute chevron menu.",
                );
            }
        }

        let output_unplugged = playback_opt
            .as_ref()
            .is_some_and(|(h, _)| h.device_disconnected.load(Ordering::Relaxed));
        if output_unplugged {
            let old_name = playback_opt
                .as_ref()
                .map(|(h, _)| h.device_name.clone())
                .unwrap_or_else(|| "Output".to_string());
            *playback_opt = None;
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                format!(
                    "Output device '{old_name}' was unplugged. Attempting fallback to default speakers..."
                ),
            );
            thread::sleep(Duration::from_millis(120));
            if let Ok(pair) = start_p2p_playback(None, Arc::clone(&ctx.live)) {
                let new_name = pair.0.device_name.clone();
                if let Ok(mut n) = ctx.active_out.lock() {
                    *n = new_name.clone();
                }
                *playback_opt = Some(pair);
                emit_p2p_banner(
                    &ctx.banner,
                    BannerLevel::Info,
                    format!("Fallback output active: '{new_name}'."),
                );
            } else {
                emit_p2p_banner(
                    &ctx.banner,
                    BannerLevel::Error,
                    "No audio output available. Reconnect headphones and select them from the Deafen chevron menu.",
                );
            }
        }

        // Sync underrun counter
        if let Some((ref pb, _)) = playback_opt {
            ctx.telemetry
                .underruns
                .store(pb.underruns.load(Ordering::Relaxed), Ordering::Relaxed);
        }

        // 3. Receive incoming packets (generous burst for 1440p 60/120fps streams while remaining bounded)
        let mut peer_disconnected = false;
        for _ in 0..192 {
            let Ok((len, from)) = socket.recv_from(&mut recv_buf) else {
                break;
            };
            let pkt = &recv_buf[..len];
            if pkt.len() < 5 || pkt[0..4] != PROTOCOL_MAGIC {
                continue;
            }
            if from != peer {
                if auth_ok_resend.is_some()
                    && pkt[4] == PacketType::Hello as u8
                    && last_busy_reply.elapsed() >= Duration::from_millis(250)
                {
                    if let Ok(hn) = handshake::parse_hello(pkt) {
                        let rej = handshake::build_auth_reject(&hn, AuthRejectReason::SessionBusy);
                        let _ = socket.send_to(&rej, from);
                        last_busy_reply = Instant::now();
                    }
                }
                continue;
            }

            match PacketType::from_u8(pkt[4]) {
                Some(PacketType::AuthResponse) => {
                    // Retransmit AuthOk if initial UDP AuthOk burst was lost during handshake
                    if session_start.elapsed() <= Duration::from_secs(4) {
                        if let Some(ok_bytes) = auth_ok_resend {
                            let _ = socket.send_to(ok_bytes, peer);
                        }
                    }
                }
                Some(PacketType::KeyRatchet) => {
                    let dec = initial_ratchet_rx_opt
                        .as_ref()
                        .and_then(|c| c.decrypt_control(pkt).ok())
                        .or_else(|| rx_cipher.decrypt_control(pkt).ok());
                    let Some((PacketType::KeyRatchet, rseq, pt)) = dec else {
                        continue;
                    };
                    if rseq <= last_ratchet_rx_seq || pt.len() != 33 {
                        continue;
                    }
                    last_ratchet_rx_seq = rseq;
                    last_peer_activity = Instant::now();
                    let peer_stage = pt[0];
                    let mut peer_eph_pub = [0u8; 32];
                    peer_eph_pub.copy_from_slice(&pt[1..33]);

                    // Derive PFS subkeys once on receiving peer's authenticated X25519 public key
                    if let (Some(eph), Some(base_sk)) = (eph_secret_opt.take(), base_key_opt.take())
                    {
                        if let Ok(shared) = eph.diffie_hellman(&peer_eph_pub) {
                            let (h_pub, j_pub) = if is_host {
                                (&my_eph_pub, &peer_eph_pub)
                            } else {
                                (&peer_eph_pub, &my_eph_pub)
                            };
                            if let (Ok((pfs_aud, pfs_vid)), Ok(pfs_cam)) = (
                                base_sk.derive_pfs_subkeys(&shared, h_pub, j_pub),
                                base_sk.derive_pfs_camera_subkey(&shared, h_pub, j_pub),
                            ) {
                                pending_pfs_tx = Some((
                                    SessionCipher::new(pfs_aud.clone_key(), my_prefix),
                                    SessionCipher::new(pfs_vid.clone_key(), my_prefix),
                                    SessionCipher::new(pfs_cam.clone_key(), my_prefix),
                                ));
                                pending_pfs_rx = Some((
                                    SessionCipher::new(pfs_aud, peer_prefix),
                                    SessionCipher::new(pfs_vid, peer_prefix),
                                    SessionCipher::new(pfs_cam, peer_prefix),
                                ));
                            }
                        }
                    }

                    // Reply Ready (stage = 1) once our candidate PFS RX ciphers are armed
                    if (pending_pfs_rx.is_some() || rx_pfs_promoted) && peer_stage == 0 {
                        if let Some(ref init_tx) = initial_ratchet_tx_opt {
                            let mut ack = [0u8; 33];
                            ack[0] = 1;
                            ack[1..33].copy_from_slice(&my_eph_pub);
                            for _ in 0..2 {
                                if let Ok(wire) = init_tx.encrypt_control(
                                    PacketType::KeyRatchet,
                                    initial_ratchet_tx_seq,
                                    &ack,
                                ) {
                                    let _ = socket.send_to(&wire, peer);
                                    initial_ratchet_tx_seq += 1;
                                }
                            }
                        }
                    }

                    // Peer confirmed Ready (stage >= 1) -> safe to promote TX to X25519 PFS!
                    if peer_stage >= 1 && !tx_pfs_promoted {
                        if let Some((ptx, pvtx, pctx)) = pending_pfs_tx.take() {
                            if let Some(ref init_tx) = initial_ratchet_tx_opt {
                                let mut ack = [0u8; 33];
                                ack[0] = 1;
                                ack[1..33].copy_from_slice(&my_eph_pub);
                                for _ in 0..2 {
                                    if let Ok(wire) = init_tx.encrypt_control(
                                        PacketType::KeyRatchet,
                                        initial_ratchet_tx_seq,
                                        &ack,
                                    ) {
                                        let _ = socket.send_to(&wire, peer);
                                        initial_ratchet_tx_seq += 1;
                                    }
                                }
                            }
                            tx_cipher = ptx;
                            tx_video_cipher = pvtx;
                            tx_camera_cipher = pctx;
                            tx_audio_seq = 1;
                            tx_ctrl_seq = 1;
                            tx_video_seq = 1;
                            tx_cam_seq = 1;
                            tx_pfs_promoted = true;
                            ctx.telemetry.pfs_active.store(true, Ordering::Relaxed);
                            set_p2p_state(
                                &ctx.state,
                                P2pCallState::InCall {
                                    peer_addr: peer_display.clone(),
                                    fingerprint: tx_cipher.fingerprint().to_string(),
                                    codec: active_codec,
                                },
                            );
                        }
                    }
                }
                Some(PacketType::Audio) => {
                    let Ok(hdr) = SessionCipher::peek_audio_header(pkt) else {
                        continue;
                    };
                    let mut vhdr_opt = None;
                    if replay_window.check(hdr.seq) == ReplayCheck::Accept {
                        if let Ok(vhdr) = rx_cipher.decrypt_audio_into(pkt, &mut plaintext_buf) {
                            replay_window.commit(vhdr.seq);
                            vhdr_opt = Some(vhdr);
                        }
                    }
                    // Check candidate PFS RX cipher during the 1-RTT ratchet transition
                    if vhdr_opt.is_none() {
                        if let Some((ref cand_aud, _, _)) = pending_pfs_rx {
                            if pfs_audio_replay.check(hdr.seq) == ReplayCheck::Accept {
                                if let Ok(vhdr) =
                                    cand_aud.decrypt_audio_into(pkt, &mut plaintext_buf)
                                {
                                    pfs_audio_replay.commit(vhdr.seq);
                                    vhdr_opt = Some(vhdr);
                                    let (new_aud, new_vid, new_cam) =
                                        pending_pfs_rx.take().unwrap();
                                    rx_cipher = new_aud;
                                    rx_video_cipher = new_vid;
                                    rx_camera_cipher = new_cam;
                                    replay_window = std::mem::take(&mut pfs_audio_replay);
                                    video_replay_window = std::mem::take(&mut pfs_video_replay);
                                    cam_replay_window = std::mem::take(&mut pfs_cam_replay);
                                    expected_rx_seq = None;
                                    last_ping_rx_seq = 0;
                                    last_pong_rx_seq = 0;
                                    last_meta_rx_seq = 0;
                                    rx_pfs_promoted = true;
                                    initial_ratchet_rx_opt = None;
                                    if !tx_pfs_promoted {
                                        if let Some((ptx, pvtx, pctx)) = pending_pfs_tx.take() {
                                            tx_cipher = ptx;
                                            tx_video_cipher = pvtx;
                                            tx_camera_cipher = pctx;
                                            tx_audio_seq = 1;
                                            tx_ctrl_seq = 1;
                                            tx_video_seq = 1;
                                            tx_cam_seq = 1;
                                            tx_pfs_promoted = true;
                                            ctx.telemetry.pfs_active.store(true, Ordering::Relaxed);
                                            set_p2p_state(
                                                &ctx.state,
                                                P2pCallState::InCall {
                                                    peer_addr: peer_display.clone(),
                                                    fingerprint: tx_cipher
                                                        .fingerprint()
                                                        .to_string(),
                                                    codec: active_codec,
                                                },
                                            );
                                        }
                                    }
                                    initial_ratchet_tx_opt = None;
                                }
                            }
                        }
                    }
                    let Some(vhdr) = vhdr_opt else {
                        continue;
                    };
                    last_peer_activity = Instant::now();
                    ctx.telemetry
                        .packets_received
                        .fetch_add(1, Ordering::Relaxed);

                    if let Ok(mut ps) = ctx.peer_status.lock() {
                        ps.muted = (vhdr.flags & FLAG_MUTED) != 0;
                        ps.deafened = (vhdr.flags & FLAG_DEAFENED) != 0;
                        ps.ptt_mode = (vhdr.flags & FLAG_PTT_MODE) != 0;
                        ps.remote_speaking_flag = (vhdr.flags & FLAG_SPEAKING) != 0;
                    }

                    if let Some(exp) = expected_rx_seq {
                        if vhdr.seq > exp {
                            let gap = (vhdr.seq - exp).min(64);
                            ctx.telemetry.packets_lost.fetch_add(gap, Ordering::Relaxed);
                            expected_rx_seq = Some(vhdr.seq + 1);
                        } else if vhdr.seq == exp {
                            expected_rx_seq = Some(exp + 1);
                        }
                    } else {
                        expected_rx_seq = Some(vhdr.seq + 1);
                    }

                    let decoded_n = if vhdr.codec_id == CodecMode::Opus.id() {
                        if let Some(ref mut dec) = opus_dec {
                            match dec.decode(&plaintext_buf, P2P_FRAME_SAMPLES, &mut decode_f32) {
                                Ok(n) => n,
                                Err(_) => continue,
                            }
                        } else {
                            continue;
                        }
                    } else {
                        // Peer (e.g. Android client) is sending PCM16; automatically match PCM16 TX so audio works both ways!
                        if active_codec == CodecMode::Opus {
                            active_codec = CodecMode::Pcm16;
                            opus_enc = None;
                            emit_p2p_banner(
                                &ctx.banner,
                                BannerLevel::Info,
                                "Peer uses PCM16 — switched call audio to PCM16 automatically.",
                            );
                            set_p2p_state(
                                &ctx.state,
                                P2pCallState::InCall {
                                    peer_addr: peer_display.clone(),
                                    fingerprint: tx_cipher.fingerprint().to_string(),
                                    codec: active_codec,
                                },
                            );
                        }
                        let count = (plaintext_buf.len() / 2).min(decode_f32.len());
                        for i in 0..count {
                            let s = i16::from_le_bytes([
                                plaintext_buf[i * 2],
                                plaintext_buf[i * 2 + 1],
                            ]);
                            decode_f32[i] = s as f32 / 32768.0;
                        }
                        count
                    };

                    if let Some((ref pb_handle, ref mut prod)) = playback_opt {
                        let occ = prod.occupied_len();
                        if occ + decoded_n > P2P_FRAME_SAMPLES * 10 {
                            let excess = (occ + decoded_n).saturating_sub(P2P_FRAME_SAMPLES * 3);
                            pb_handle.skip_samples.fetch_add(excess, Ordering::Relaxed);
                        }
                        let _ = prod.push_slice(&decode_f32[..decoded_n]);
                    }
                }
                Some(PacketType::Ping) => {
                    let dec = rx_cipher.decrypt_control(pkt).ok().or_else(|| {
                        pending_pfs_rx
                            .as_ref()
                            .and_then(|(c, _, _)| c.decrypt_control(pkt).ok())
                    });
                    if let Some((PacketType::Ping, pseq, pt)) = dec {
                        if pseq > last_ping_rx_seq || pseq == 1 {
                            last_ping_rx_seq = pseq;
                            last_peer_activity = Instant::now();
                            if let Ok(pong) =
                                tx_cipher.encrypt_control(PacketType::Pong, tx_ctrl_seq, &pt)
                            {
                                let _ = socket.send_to(&pong, peer);
                                tx_ctrl_seq = tx_ctrl_seq.saturating_add(1);
                            }
                        }
                    }
                }
                Some(PacketType::Pong) => {
                    let dec = rx_cipher.decrypt_control(pkt).ok().or_else(|| {
                        pending_pfs_rx
                            .as_ref()
                            .and_then(|(c, _, _)| c.decrypt_control(pkt).ok())
                    });
                    if let Some((PacketType::Pong, pseq, pt)) = dec {
                        if (pseq <= last_pong_rx_seq && pseq != 1) || pt.len() < 8 {
                            continue;
                        }
                        if let Ok(arr) = pt[0..8].try_into() {
                            let sent_us = u64::from_le_bytes(arr);
                            let Some(slot) =
                                pending_ping_ts.iter_mut().find(|t| **t == sent_us && sent_us > 0)
                            else {
                                continue;
                            };
                            *slot = 0;
                            last_pong_rx_seq = pseq;
                            last_peer_activity = Instant::now();
                            let now_us = session_start.elapsed().as_micros() as u64;
                            let rtt = now_us.saturating_sub(sent_us);
                            ctx.telemetry.rtt_us.store(rtt, Ordering::Relaxed);
                        }
                    }
                }
                Some(PacketType::P2pMeta) => {
                    let dec = rx_cipher.decrypt_control(pkt).ok().or_else(|| {
                        pending_pfs_rx
                            .as_ref()
                            .and_then(|(c, _, _)| c.decrypt_control(pkt).ok())
                    });
                    if let Some((PacketType::P2pMeta, mseq, pt)) = dec {
                        if mseq <= last_meta_rx_seq && mseq != 1 {
                            continue;
                        }
                        last_meta_rx_seq = mseq;
                        last_peer_activity = Instant::now();
                        if let Some((flags, name)) = decode_meta_payload(&pt) {
                            if let Ok(mut ps) = ctx.peer_status.lock() {
                                if !name.is_empty() {
                                    ps.display_name = name;
                                }
                                ps.muted = (flags & FLAG_MUTED) != 0;
                                ps.deafened = (flags & FLAG_DEAFENED) != 0;
                                ps.ptt_mode = (flags & FLAG_PTT_MODE) != 0;
                                ps.remote_speaking_flag = (flags & FLAG_SPEAKING) != 0;
                            }
                        }
                    }
                }
                Some(PacketType::Video) => {
                    let Ok(vseq) = SessionCipher::peek_video_seq(pkt) else {
                        continue;
                    };
                    let mut decrypted = false;
                    if video_replay_window.check(vseq) == ReplayCheck::Accept
                        && rx_video_cipher
                            .decrypt_video_into(pkt, &mut plaintext_buf)
                            .is_ok()
                    {
                        video_replay_window.commit(vseq);
                        decrypted = true;
                    } else if let Some((_, ref cand_vid, _)) = pending_pfs_rx {
                        if pfs_video_replay.check(vseq) == ReplayCheck::Accept
                            && cand_vid.decrypt_video_into(pkt, &mut plaintext_buf).is_ok()
                        {
                            pfs_video_replay.commit(vseq);
                            decrypted = true;
                            let (new_aud, new_vid, new_cam) = pending_pfs_rx.take().unwrap();
                            rx_cipher = new_aud;
                            rx_video_cipher = new_vid;
                            rx_camera_cipher = new_cam;
                            replay_window = std::mem::take(&mut pfs_audio_replay);
                            video_replay_window = std::mem::take(&mut pfs_video_replay);
                            cam_replay_window = std::mem::take(&mut pfs_cam_replay);
                            expected_rx_seq = None;
                            last_ping_rx_seq = 0;
                            last_pong_rx_seq = 0;
                            last_meta_rx_seq = 0;
                            rx_pfs_promoted = true;
                            initial_ratchet_rx_opt = None;
                        }
                    }
                    if decrypted {
                        last_peer_activity = Instant::now();
                        ctx.live.screen.receive(&plaintext_buf);
                    }
                }
                Some(PacketType::Camera) => {
                    let Ok(cseq) = SessionCipher::peek_camera_seq(pkt) else {
                        continue;
                    };
                    let mut decrypted = false;
                    if cam_replay_window.check(cseq) == ReplayCheck::Accept
                        && rx_camera_cipher
                            .decrypt_camera_into(pkt, &mut plaintext_buf)
                            .is_ok()
                    {
                        cam_replay_window.commit(cseq);
                        decrypted = true;
                    } else if let Some((_, _, ref cand_cam)) = pending_pfs_rx {
                        if pfs_cam_replay.check(cseq) == ReplayCheck::Accept
                            && cand_cam
                                .decrypt_camera_into(pkt, &mut plaintext_buf)
                                .is_ok()
                        {
                            pfs_cam_replay.commit(cseq);
                            decrypted = true;
                            let (new_aud, new_vid, new_cam) = pending_pfs_rx.take().unwrap();
                            rx_cipher = new_aud;
                            rx_video_cipher = new_vid;
                            rx_camera_cipher = new_cam;
                            replay_window = std::mem::take(&mut pfs_audio_replay);
                            video_replay_window = std::mem::take(&mut pfs_video_replay);
                            cam_replay_window = std::mem::take(&mut pfs_cam_replay);
                            expected_rx_seq = None;
                            last_ping_rx_seq = 0;
                            last_pong_rx_seq = 0;
                            last_meta_rx_seq = 0;
                            rx_pfs_promoted = true;
                            initial_ratchet_rx_opt = None;
                        }
                    }
                    if decrypted {
                        last_peer_activity = Instant::now();
                        ctx.live.camera.receive(&plaintext_buf);
                    }
                }
                Some(PacketType::Disconnect)
                    if rx_cipher.decrypt_control(pkt).is_ok()
                        || pending_pfs_rx
                            .as_ref()
                            .is_some_and(|(c, _, _)| c.decrypt_control(pkt).is_ok()) =>
                {
                    emit_p2p_banner(
                        &ctx.banner,
                        BannerLevel::Info,
                        "Peer left the call cleanly.",
                    );
                    peer_disconnected = true;
                    break;
                }
                _ => {}
            }
        }

        if peer_disconnected {
            break;
        }

        // Drive ephemeral X25519 PFS key exchange during first 4 seconds; wipe secrets on completion/timeout
        if !tx_pfs_promoted {
            if session_start.elapsed() <= Duration::from_secs(4) {
                if last_ratchet_offer.elapsed() >= Duration::from_millis(240) {
                    if let Some(ref init_tx) = initial_ratchet_tx_opt {
                        let mut offer = [0u8; 33];
                        offer[0] = if pending_pfs_rx.is_some() || rx_pfs_promoted {
                            1
                        } else {
                            0
                        };
                        offer[1..33].copy_from_slice(&my_eph_pub);
                        if let Ok(wire) = init_tx.encrypt_control(
                            PacketType::KeyRatchet,
                            initial_ratchet_tx_seq,
                            &offer,
                        ) {
                            let _ = socket.send_to(&wire, peer);
                            initial_ratchet_tx_seq += 1;
                        }
                    }
                    last_ratchet_offer = Instant::now();
                }
            } else {
                // Legacy / mobile VLK1 peer that ignores 0x17: wipe ephemeral material cleanly
                eph_secret_opt = None;
                base_key_opt = None;
                initial_ratchet_tx_opt = None;
                initial_ratchet_rx_opt = None;
                pending_pfs_tx = None;
                pending_pfs_rx = None;
            }
        } else if rx_pfs_promoted && initial_ratchet_tx_opt.is_some() {
            initial_ratchet_tx_opt = None;
            initial_ratchet_rx_opt = None;
        }

        // Feed live RTT & packet-loss metrics into screen-sharing 120 FPS eligibility gate
        if last_net_feed.elapsed() >= Duration::from_millis(250) {
            ctx.live
                .screen
                .update_network_metrics(ctx.telemetry.rtt_ms(), ctx.telemetry.packet_loss_pct());
            last_net_feed = Instant::now();
        }

        // 4. Send Ping keepalive every 1 second & check 8-second peer timeout
        if last_ping_sent.elapsed() >= Duration::from_secs(1) {
            let now_us = (session_start.elapsed().as_micros() as u64).max(1);
            if let Ok(ping_pkt) =
                tx_cipher.encrypt_control(PacketType::Ping, tx_ctrl_seq, &now_us.to_le_bytes())
            {
                let _ = socket.send_to(&ping_pkt, peer);
                pending_ping_ts[pending_ping_idx] = now_us;
                pending_ping_idx = (pending_ping_idx + 1) % pending_ping_ts.len();
                tx_ctrl_seq = tx_ctrl_seq.saturating_add(1);
            }
            last_ping_sent = Instant::now();

            if last_peer_activity.elapsed() > Duration::from_secs(8) {
                emit_p2p_banner(
                    &ctx.banner,
                    BannerLevel::Warning,
                    "Peer timed out (connection lost).",
                );
                break;
            }
        }

        // 5. Send encrypted Peer Metadata when flags change or every 1.2s
        let cur_flags = ctx.live.local_flags();
        if cur_flags != last_sent_flags || last_meta_sent.elapsed() >= Duration::from_millis(1200) {
            let meta = encode_meta_payload(cur_flags, &ctx.cfg.display_name);
            if let Ok(meta_pkt) = tx_cipher.encrypt_control(PacketType::P2pMeta, tx_ctrl_seq, &meta)
            {
                let _ = socket.send_to(&meta_pkt, peer);
                tx_ctrl_seq = tx_ctrl_seq.saturating_add(1);
            }
            last_sent_flags = cur_flags;
            last_meta_sent = Instant::now();
        }

        // 6. Capture & transmit encrypted microphone audio frames
        let mut sent_audio = false;
        if let Some((_, ref mut cons)) = capture_opt {
            while cons.occupied_len() >= P2P_FRAME_SAMPLES {
                let popped = cons.pop_slice(&mut frame_f32);
                if popped < P2P_FRAME_SAMPLES {
                    break;
                }

                let payload_len = if let Some(ref mut enc) = opus_enc {
                    match enc.encode(&frame_f32, P2P_FRAME_SAMPLES, &mut payload_buf) {
                        Ok(n) => n,
                        Err(_) => continue,
                    }
                } else {
                    for (i, &s) in frame_f32.iter().enumerate() {
                        let q = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                        let b = q.to_le_bytes();
                        payload_buf[i * 2] = b[0];
                        payload_buf[i * 2 + 1] = b[1];
                    }
                    P2P_FRAME_SAMPLES * 2
                };

                if tx_cipher
                    .encrypt_audio(
                        tx_audio_seq,
                        active_codec.id(),
                        P2P_CHANNELS as u8,
                        cur_flags,
                        &payload_buf[..payload_len],
                        &mut wire_buf,
                    )
                    .is_ok()
                {
                    if socket.send_to(&wire_buf, peer).is_ok() {
                        ctx.telemetry.packets_sent.fetch_add(1, Ordering::Relaxed);
                        sent_audio = true;
                    }
                    if let Some(next_seq) = tx_audio_seq.checked_add(1) {
                        tx_audio_seq = next_seq;
                    } else {
                        emit_p2p_banner(
                            &ctx.banner,
                            BannerLevel::Warning,
                            "Audio sequence counter exhausted; reconnect to re-key.",
                        );
                        break;
                    }
                }
            }
        }

        // 7. Encrypted Screen Share: domain-separated video cipher + paced high-FPS chunk transmitter
        let mut nonce_exhausted = false;
        while let Some(stop_pkt) = ctx.live.screen.take_stop_packet() {
            video_queue.clear();
            if tx_video_cipher
                .encrypt_video_into(tx_video_seq, &stop_pkt, &mut video_wire_buf)
                .is_ok()
            {
                let _ = socket.send_to(&video_wire_buf, peer);
                match tx_video_seq.checked_add(1) {
                    Some(n) => tx_video_seq = n,
                    None => {
                        nonce_exhausted = true;
                        break;
                    }
                }
            }
        }

        if !nonce_exhausted {
            if let Some(fb_pkt) = ctx.live.screen.poll_outgoing_feedback() {
                if tx_video_cipher
                    .encrypt_video_into(tx_video_seq, &fb_pkt, &mut video_wire_buf)
                    .is_ok()
                {
                    let _ = socket.send_to(&video_wire_buf, peer);
                    match tx_video_seq.checked_add(1) {
                        Some(n) => tx_video_seq = n,
                        None => nonce_exhausted = true,
                    }
                }
            }
        }
        if nonce_exhausted {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                "Video sequence counter exhausted; reconnect to re-key.",
            );
            break;
        }

        let sharing_now = ctx.live.screen.is_sharing();
        if !sharing_now {
            video_queue.clear();
        } else {
            // Pull next encoded frame; if previous frame still had straggler chunks queued, drop stale tail
            // so live 60/120 FPS screen sharing never accumulates latency!
            if let Some(frame) = ctx.live.screen.take_outgoing() {
                video_queue.clear();
                video_frame = video_frame.wrapping_add(1).max(1);
                if video_frame == u32::MAX {
                    video_frame = 1;
                }
                video_queue.extend(crate::screen::split_frame(
                    video_frame,
                    frame.width,
                    frame.height,
                    frame.fps_hint,
                    frame.flags,
                    frame.quality,
                    &frame.jpeg,
                ));
            }
        }

        let chunk_burst = if video_queue.len() > 64 {
            32
        } else if video_queue.len() > 24 {
            20
        } else {
            12
        };
        let mut sent_video = false;
        for _ in 0..chunk_burst {
            let Some(chunk) = video_queue.pop_front() else {
                break;
            };
            if tx_video_cipher
                .encrypt_video_into(tx_video_seq, &chunk, &mut video_wire_buf)
                .is_ok()
            {
                if socket.send_to(&video_wire_buf, peer).is_ok() {
                    tx_video_bytes_win += video_wire_buf.len() as u64;
                    sent_video = true;
                }
                if let Some(n) = tx_video_seq.checked_add(1) {
                    tx_video_seq = n;
                } else {
                    nonce_exhausted = true;
                    break;
                }
            }
        }
        if nonce_exhausted {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                "Video sequence counter exhausted; reconnect to re-key.",
            );
            break;
        }

        let rate_dt = tx_video_rate_at.elapsed().as_secs_f32();
        if rate_dt >= 0.45 {
            let kbps = if sharing_now {
                (tx_video_bytes_win as f32 * 8.0) / (rate_dt * 1000.0)
            } else {
                0.0
            };
            ctx.live.screen.set_tx_bitrate_kbps(kbps);
            tx_video_bytes_win = 0;
            tx_video_rate_at = Instant::now();
        }

        // 8. Encrypted Camera: crisp high-quality domain-separated camera cipher
        while let Some(stop_pkt) = ctx.live.camera.take_stop_packet() {
            cam_queue.clear();
            if tx_camera_cipher
                .encrypt_camera_into(tx_cam_seq, &stop_pkt, &mut cam_wire_buf)
                .is_ok()
            {
                let _ = socket.send_to(&cam_wire_buf, peer);
                match tx_cam_seq.checked_add(1) {
                    Some(n) => tx_cam_seq = n,
                    None => {
                        nonce_exhausted = true;
                        break;
                    }
                }
            }
        }
        if nonce_exhausted {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                "Camera sequence counter exhausted; reconnect to re-key.",
            );
            break;
        }

        let cam_on = ctx.live.camera.is_broadcasting();
        if !cam_on {
            cam_queue.clear();
        } else if let Some(frame) = ctx.live.camera.take_outgoing() {
            cam_queue.clear();
            cam_frame = cam_frame.wrapping_add(1).max(1);
            cam_queue.extend(crate::camera::split_cam_frame(
                cam_frame,
                frame.width,
                frame.height,
                frame.fps_hint,
                frame.flags,
                frame.quality,
                &frame.jpeg,
            ));
        }

        let cam_burst = if cam_queue.len() > 64 {
            28
        } else if cam_queue.len() > 24 {
            18
        } else {
            10
        };
        let mut sent_cam = false;
        for _ in 0..cam_burst {
            let Some(chunk) = cam_queue.pop_front() else {
                break;
            };
            if tx_camera_cipher
                .encrypt_camera_into(tx_cam_seq, &chunk, &mut cam_wire_buf)
                .is_ok()
            {
                if socket.send_to(&cam_wire_buf, peer).is_ok() {
                    tx_cam_bytes_win += cam_wire_buf.len() as u64;
                    sent_cam = true;
                }
                if let Some(n) = tx_cam_seq.checked_add(1) {
                    tx_cam_seq = n;
                } else {
                    nonce_exhausted = true;
                    break;
                }
            }
        }
        if nonce_exhausted {
            emit_p2p_banner(
                &ctx.banner,
                BannerLevel::Warning,
                "Camera sequence counter exhausted; reconnect to re-key.",
            );
            break;
        }

        let cam_dt = tx_cam_rate_at.elapsed().as_secs_f32();
        if cam_dt >= 0.45 {
            let kbps = if cam_on {
                (tx_cam_bytes_win as f32 * 8.0) / (cam_dt * 1000.0)
            } else {
                0.0
            };
            ctx.live.camera.set_tx_bitrate_kbps(kbps);
            tx_cam_bytes_win = 0;
            tx_cam_rate_at = Instant::now();
        }

        let video_active =
            sharing_now || !video_queue.is_empty() || cam_on || !cam_queue.is_empty();
        if video_active && high_res_timer.is_none() {
            high_res_timer = Some(crate::screen::HighResTimerGuard::acquire());
        } else if !video_active && high_res_timer.is_some() {
            high_res_timer = None;
        }

        if !sent_audio {
            if !video_queue.is_empty() || sent_video || !cam_queue.is_empty() || sent_cam {
                thread::sleep(Duration::from_millis(1));
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    drop(high_res_timer);
    ctx.live.screen.set_in_call(false);
    ctx.live.camera.set_in_call(false);

    // Send clean Disconnect burst & zeroize ciphers on drop
    if let Ok(disc) = tx_cipher.encrypt_control(PacketType::Disconnect, tx_ctrl_seq, b"BYE!") {
        for _ in 0..3 {
            let _ = socket.send_to(&disc, peer);
        }
    }

    drop(tx_camera_cipher);
    drop(rx_camera_cipher);
    drop(tx_video_cipher);
    drop(rx_video_cipher);
    drop(tx_cipher);
    drop(rx_cipher);
}

// ============================================================================
// GLOBAL HOTKEY POLLING & LIVE "PRESS ANY KEY..." RECORDER
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRecordResult {
    Listening,
    Cancelled,
    Captured(HotkeyBinding),
}

#[derive(Default)]
pub struct GlobalHotkeyEngine {
    prev_ptt_down: bool,
    prev_mute_down: bool,
    recording_baseline: Vec<u16>,
}

impl GlobalHotkeyEngine {
    /// Snapshot keys currently held down when the user starts `"Press any key..."` recording.
    pub fn begin_recording(&mut self) {
        self.recording_baseline.clear();
        for &(vk, _) in CANDIDATE_VKS {
            if is_vk_pressed(vk) {
                self.recording_baseline.push(vk);
            }
        }
    }

    /// Poll for the first newly pressed key or mouse side button (`Mouse4`/`Mouse5`/`Middle`).
    /// Pressing `Escape` cancels recording.
    pub fn poll_recording(&mut self, ctx: &egui::Context) -> HotkeyRecordResult {
        #[cfg(windows)]
        {
            let _ = ctx;
            // Cancel on Escape (0x1B)
            if is_vk_pressed(0x1B) && !self.recording_baseline.contains(&0x1B) {
                return HotkeyRecordResult::Cancelled;
            }
            for &(vk, label) in CANDIDATE_VKS {
                if is_vk_pressed(vk) {
                    if !self.recording_baseline.contains(&vk) {
                        return HotkeyRecordResult::Captured(HotkeyBinding::new(vk, label));
                    }
                } else {
                    self.recording_baseline.retain(|&b| b != vk);
                }
            }
            HotkeyRecordResult::Listening
        }

        #[cfg(not(windows))]
        {
            let mut result = HotkeyRecordResult::Listening;
            ctx.input(|i| {
                if i.key_pressed(egui::Key::Escape) {
                    result = HotkeyRecordResult::Cancelled;
                    return;
                }
                for ev in &i.events {
                    let egui::Event::Key {
                        key, pressed: true, ..
                    } = ev
                    else {
                        continue;
                    };
                    if let Some((vk, label)) = egui_key_to_vk(*key) {
                        result = HotkeyRecordResult::Captured(HotkeyBinding::new(vk, label));
                        return;
                    }
                }
            });
            result
        }
    }

    /// Poll global PTT & Toggle-Mute hotkeys (works even when games or other apps are focused!).
    pub fn poll_call_hotkeys(
        &mut self,
        ctx: &egui::Context,
        cfg: &P2pCallConfig,
        live: &P2pLiveState,
        in_call_or_testing: bool,
        is_recording_hotkey: bool,
    ) {
        if is_recording_hotkey {
            live.ptt_key_held.store(false, Ordering::Relaxed);
            self.prev_ptt_down = false;
            self.prev_mute_down = false;
            return;
        }

        // 1. Global PTT key state
        let ptt_down = if cfg.use_ptt {
            poll_binding_down(ctx, &cfg.ptt_hotkey)
        } else {
            false
        };
        live.ptt_key_held.store(ptt_down, Ordering::Relaxed);

        if in_call_or_testing && cfg.use_ptt && !live.is_mic_muted() {
            if ptt_down && !self.prev_ptt_down {
                live.play_cue(AudioCue::PttPress);
            } else if !ptt_down && self.prev_ptt_down {
                live.play_cue(AudioCue::PttRelease);
            }
        }
        self.prev_ptt_down = ptt_down;

        // 2. Global Toggle-Mute hotkey (edge-triggered, active during calls)
        let mute_down = if in_call_or_testing {
            cfg.mute_hotkey
                .as_ref()
                .map(|b| poll_binding_down(ctx, b))
                .unwrap_or(false)
        } else {
            false
        };
        if mute_down && !self.prev_mute_down && in_call_or_testing {
            live.toggle_mute();
        }
        self.prev_mute_down = mute_down;
    }
}

fn poll_binding_down(ctx: &egui::Context, binding: &HotkeyBinding) -> bool {
    #[cfg(windows)]
    {
        let _ = ctx;
        is_vk_pressed(binding.vk)
    }
    #[cfg(not(windows))]
    {
        ctx.input(|i| {
            i.focused
                && vk_to_egui_key(binding.vk)
                    .map(|k| i.key_down(k))
                    .unwrap_or(false)
        })
    }
}

#[cfg(windows)]
fn is_vk_pressed(vk: u16) -> bool {
    unsafe {
        (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk as i32) as u16)
            & 0x8000
            != 0
    }
}

#[cfg(not(windows))]
fn is_vk_pressed(_vk: u16) -> bool {
    false
}

/// Complete table of rebindable keyboard keys & mouse side buttons (excludes Left/Right click).
const CANDIDATE_VKS: &[(u16, &str)] = &[
    // Mouse side & middle buttons
    (0x05, "Mouse4"),
    (0x06, "Mouse5"),
    (0x04, "Middle Mouse"),
    // Specific Left/Right modifiers (checked before generic VK_SHIFT/CONTROL/MENU)
    (0xA4, "Left Alt"),
    (0xA5, "Right Alt"),
    (0xA2, "Left Ctrl"),
    (0xA3, "Right Ctrl"),
    (0xA0, "Left Shift"),
    (0xA1, "Right Shift"),
    // Common control keys
    (0x14, "CapsLock"),
    (0x20, "Space"),
    (0x09, "Tab"),
    (0xC0, "` (~)"),
    (0x91, "ScrollLock"),
    (0x13, "Pause"),
    (0x2D, "Insert"),
    (0x2E, "Delete"),
    (0x24, "Home"),
    (0x23, "End"),
    (0x21, "PageUp"),
    (0x22, "PageDown"),
    // Function keys F1-F12
    (0x70, "F1"),
    (0x71, "F2"),
    (0x72, "F3"),
    (0x73, "F4"),
    (0x74, "F5"),
    (0x75, "F6"),
    (0x76, "F7"),
    (0x77, "F8"),
    (0x78, "F9"),
    (0x79, "F10"),
    (0x7A, "F11"),
    (0x7B, "F12"),
    // Letters A-Z
    (0x41, "A"),
    (0x42, "B"),
    (0x43, "C"),
    (0x44, "D"),
    (0x45, "E"),
    (0x46, "F"),
    (0x47, "G"),
    (0x48, "H"),
    (0x49, "I"),
    (0x4A, "J"),
    (0x4B, "K"),
    (0x4C, "L"),
    (0x4D, "M"),
    (0x4E, "N"),
    (0x4F, "O"),
    (0x50, "P"),
    (0x51, "Q"),
    (0x52, "R"),
    (0x53, "S"),
    (0x54, "T"),
    (0x55, "U"),
    (0x56, "V"),
    (0x57, "W"),
    (0x58, "X"),
    (0x59, "Y"),
    (0x5A, "Z"),
    // Number row 0-9
    (0x30, "0"),
    (0x31, "1"),
    (0x32, "2"),
    (0x33, "3"),
    (0x34, "4"),
    (0x35, "5"),
    (0x36, "6"),
    (0x37, "7"),
    (0x38, "8"),
    (0x39, "9"),
    // Numpad
    (0x60, "Num 0"),
    (0x61, "Num 1"),
    (0x62, "Num 2"),
    (0x63, "Num 3"),
    (0x64, "Num 4"),
    (0x65, "Num 5"),
    (0x66, "Num 6"),
    (0x67, "Num 7"),
    (0x68, "Num 8"),
    (0x69, "Num 9"),
    (0x6A, "Num *"),
    (0x6B, "Num +"),
    (0x6D, "Num -"),
    (0x6F, "Num /"),
    // Punctuation
    (0xBD, "-"),
    (0xBB, "="),
    (0xDB, "["),
    (0xDD, "]"),
    (0xDC, "\\"),
    (0xBA, ";"),
    (0xDE, "'"),
    (0xBC, ","),
    (0xBE, "."),
    (0xBF, "/"),
];

#[cfg(not(windows))]
fn egui_key_to_vk(key: egui::Key) -> Option<(u16, &'static str)> {
    use egui::Key;
    Some(match key {
        Key::Space => (0x20, "Space"),
        Key::Tab => (0x09, "Tab"),
        Key::A => (0x41, "A"),
        Key::B => (0x42, "B"),
        Key::C => (0x43, "C"),
        Key::D => (0x44, "D"),
        Key::E => (0x45, "E"),
        Key::F => (0x46, "F"),
        Key::G => (0x47, "G"),
        Key::H => (0x48, "H"),
        Key::I => (0x49, "I"),
        Key::J => (0x4A, "J"),
        Key::K => (0x4B, "K"),
        Key::L => (0x4C, "L"),
        Key::M => (0x4D, "M"),
        Key::N => (0x4E, "N"),
        Key::O => (0x4F, "O"),
        Key::P => (0x50, "P"),
        Key::Q => (0x51, "Q"),
        Key::R => (0x52, "R"),
        Key::S => (0x53, "S"),
        Key::T => (0x54, "T"),
        Key::U => (0x55, "U"),
        Key::V => (0x56, "V"),
        Key::W => (0x57, "W"),
        Key::X => (0x58, "X"),
        Key::Y => (0x59, "Y"),
        Key::Z => (0x5A, "Z"),
        Key::F1 => (0x70, "F1"),
        Key::F2 => (0x71, "F2"),
        Key::F3 => (0x72, "F3"),
        Key::F4 => (0x73, "F4"),
        Key::F5 => (0x74, "F5"),
        Key::F6 => (0x75, "F6"),
        Key::F7 => (0x76, "F7"),
        Key::F8 => (0x77, "F8"),
        Key::F9 => (0x78, "F9"),
        Key::F10 => (0x79, "F10"),
        Key::F11 => (0x7A, "F11"),
        Key::F12 => (0x7B, "F12"),
        _ => return None,
    })
}

#[cfg(not(windows))]
fn vk_to_egui_key(vk: u16) -> Option<egui::Key> {
    use egui::Key;
    Some(match vk {
        0x20 => Key::Space,
        0x09 => Key::Tab,
        0x41 => Key::A,
        0x42 => Key::B,
        0x43 => Key::C,
        0x44 => Key::D,
        0x45 => Key::E,
        0x46 => Key::F,
        0x47 => Key::G,
        0x48 => Key::H,
        0x49 => Key::I,
        0x4A => Key::J,
        0x4B => Key::K,
        0x4C => Key::L,
        0x4D => Key::M,
        0x4E => Key::N,
        0x4F => Key::O,
        0x50 => Key::P,
        0x51 => Key::Q,
        0x52 => Key::R,
        0x53 => Key::S,
        0x54 => Key::T,
        0x55 => Key::U,
        0x56 => Key::V,
        0x57 => Key::W,
        0x58 => Key::X,
        0x59 => Key::Y,
        0x5A => Key::Z,
        0x70 => Key::F1,
        0x71 => Key::F2,
        0x72 => Key::F3,
        0x73 => Key::F4,
        0x74 => Key::F5,
        0x75 => Key::F6,
        0x76 => Key::F7,
        0x77 => Key::F8,
        0x78 => Key::F9,
        0x79 => Key::F10,
        0x7A => Key::F11,
        0x7B => Key::F12,
        _ => return None,
    })
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_link_roundtrip_ipv4_ipv6_tailscale() {
        let link4 = build_invite_link("100.80.1.25", 48001);
        assert_eq!(link4, "voicelink://100.80.1.25:48001");
        let p4 = parse_invite_link(&link4).unwrap();
        assert_eq!(p4.host, "100.80.1.25");
        assert_eq!(p4.port, Some(48001));

        let link6 = build_invite_link("2001:db8::42", 48009);
        assert_eq!(link6, "voicelink://[2001:db8::42]:48009");
        let p6 = parse_invite_link(&link6).unwrap();
        assert_eq!(p6.host, "2001:db8::42");
        assert_eq!(p6.port, Some(48009));

        // Legacy invite links with trailing room tag still parse cleanly
        let legacy = parse_invite_link("voicelink://100.80.1.25:48001/DEADBEEF").unwrap();
        assert_eq!(legacy.host, "100.80.1.25");
        assert_eq!(legacy.port, Some(48001));

        let raw = parse_invite_link("studio.tail1234.ts.net:48001").unwrap();
        assert_eq!(raw.host, "studio.tail1234.ts.net");
        assert_eq!(raw.port, Some(48001));
    }

    #[test]
    fn encode_meta_payload_truncates_on_utf8_boundary() {
        let long_utf8 = "🎙️".repeat(25); // 25 * 7 bytes > 64 bytes
        let encoded = encode_meta_payload(FLAG_SPEAKING, &long_utf8);
        let len = encoded[1] as usize;
        assert!(len <= 64);
        assert!(std::str::from_utf8(&encoded[2..2 + len]).is_ok());
    }

    #[test]
    fn deafen_restores_previous_mute_state() {
        let live = P2pLiveState::default();
        assert!(!live.is_mic_muted());

        // Case 1: unmuted -> deafen -> undeafen => unmuted
        live.toggle_deafen();
        assert!(live.deafened.load(Ordering::Relaxed));
        assert!(live.is_mic_muted());
        live.toggle_deafen();
        assert!(!live.deafened.load(Ordering::Relaxed));
        assert!(!live.is_mic_muted());

        // Case 2: muted -> deafen -> undeafen => stays muted
        live.toggle_mute();
        assert!(live.is_mic_muted());
        live.toggle_deafen();
        assert!(live.deafened.load(Ordering::Relaxed));
        assert!(live.is_mic_muted());
        live.toggle_deafen();
        assert!(!live.deafened.load(Ordering::Relaxed));
        assert!(live.is_mic_muted());
    }

    #[test]
    fn full_duplex_directional_ciphers_and_meta_roundtrip() {
        let salt = handshake::random_bytes_16();
        let base_prefix = handshake::random_nonce_prefix();
        let (host_prefix, joiner_prefix) = directional_nonce_prefixes(base_prefix);
        assert_ne!(host_prefix, joiner_prefix);

        let key = SessionKey::derive("voicelink-p2p-test", &salt).unwrap();
        let host_tx = SessionCipher::new(key.clone_key(), host_prefix);
        let host_rx = SessionCipher::new(key.clone_key(), joiner_prefix);
        let joiner_tx = SessionCipher::new(key.clone_key(), joiner_prefix);
        let joiner_rx = SessionCipher::new(key, host_prefix);

        // Both sides encrypt audio with the SAME seq=1 simultaneously -> disjoint nonces & clean decrypt
        let mut wire_h = Vec::new();
        let mut wire_j = Vec::new();
        host_tx
            .encrypt_audio(
                1,
                CodecMode::Pcm16.id(),
                1,
                FLAG_SPEAKING,
                b"hello-from-host",
                &mut wire_h,
            )
            .unwrap();
        joiner_tx
            .encrypt_audio(
                1,
                CodecMode::Pcm16.id(),
                1,
                FLAG_SPEAKING,
                b"hello-from-joiner",
                &mut wire_j,
            )
            .unwrap();

        let (hdr_j, pt_j) = joiner_rx.decrypt_audio(&wire_h).unwrap();
        assert_eq!(hdr_j.seq, 1);
        assert_eq!(pt_j, b"hello-from-host");

        let (hdr_h, pt_h) = host_rx.decrypt_audio(&wire_j).unwrap();
        assert_eq!(hdr_h.seq, 1);
        assert_eq!(pt_h, b"hello-from-joiner");

        // Encrypted P2pMeta roundtrip
        let meta_pkt = joiner_tx
            .encrypt_control(
                PacketType::P2pMeta,
                1,
                &encode_meta_payload(FLAG_PTT_MODE, "Alex"),
            )
            .unwrap();
        let (mkind, _, mpt) = host_rx.decrypt_control(&meta_pkt).unwrap();
        assert_eq!(mkind, PacketType::P2pMeta);
        assert_eq!(
            decode_meta_payload(&mpt),
            Some((FLAG_PTT_MODE, "Alex".to_string()))
        );
    }

    #[test]
    fn cue_synth_generates_bounded_finite_samples() {
        let mut synth = CueSynth::new(48_000);
        synth.trigger(AudioCue::PeerJoined);
        let mut max_amp = 0.0f32;
        for _ in 0..20_000 {
            let s = synth.next_sample();
            assert!(s.is_finite());
            max_amp = max_amp.max(s.abs());
        }
        assert!(max_amp > 0.05 && max_amp < 0.5);
        assert_eq!(synth.next_sample(), 0.0);
    }
}
