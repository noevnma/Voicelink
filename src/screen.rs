//! High-performance opt-in encrypted screen & custom-window sharing inside P2P calls.
//!
//! Features:
//! - Multi-monitor & custom application window capture (`PrintWindow` + `PW_RENDERFULLCONTENT` + DWM cloak filtering).
//! - Up to 1440p QHD (`2560×1440`) and Native streaming at 30 / 60 / 120 FPS.
//! - Real-time 120 FPS eligibility gate verifying display refresh rate (≥100 Hz), CPU/encoder headroom,
//!   network RTT (≤35 ms), and packet/frame loss (<0.8% / <3.5%) with automatic step-down & recovery.
//! - Decoupled persistent-DIB capture thread, parallel JPEG encoder pool, multi-slot out-of-order
//!   chunk assembler, encrypted receiver feedback, and background JPEG decode thread.

use crate::config::{ScreenFpsPreset, ScreenResPreset};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Max JPEG payload per UDP chunk: `13B VLK1 hdr + 16B chunk hdr + 1160B data + 16B AEAD tag = 1205B`,
/// safely below IPv6 / Tailscale 1280-byte MTU with zero IP fragmentation.
pub const CHUNK_PAYLOAD: usize = 1160;
pub const MAX_CHUNKS: usize = 512; // ~593 KB max compressed frame
pub const CHUNK_HEADER_LEN: usize = 16;

const CTRL_FRAME_STOP: u32 = 0;
const CTRL_FRAME_FEEDBACK: u32 = u32::MAX;

const FLAG_CUSTOM_WINDOW: u8 = 1 << 0;
const FLAG_AUTO_120_ACTIVE: u8 = 1 << 1;

// ============================================================================
// CAPTURE SOURCES (MONITORS & CUSTOM APPLICATION WINDOWS)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub device_name: String,
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: usize,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub minimized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    Monitor { index: usize },
    Window { hwnd: usize, title: String },
}

impl Default for CaptureTarget {
    fn default() -> Self {
        Self::Monitor { index: 0 }
    }
}

impl CaptureTarget {
    pub fn is_window(&self) -> bool {
        matches!(self, Self::Window { .. })
    }

    pub fn summary_label(&self, monitors: &[MonitorInfo]) -> String {
        match self {
            Self::Monitor { index } => monitors
                .iter()
                .find(|m| m.index == *index)
                .map(|m| m.label.clone())
                .unwrap_or_else(|| format!("Display {}", index + 1)),
            Self::Window { title, .. } => title.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScreenStreamSettings {
    pub target: CaptureTarget,
    pub resolution: ScreenResPreset,
    pub fps: ScreenFpsPreset,
    pub show_cursor: bool,
    pub preview_self: bool,
}

impl Default for ScreenStreamSettings {
    fn default() -> Self {
        Self {
            target: CaptureTarget::default(),
            resolution: ScreenResPreset::Res1440p,
            fps: ScreenFpsPreset::Fps60,
            show_cursor: true,
            preview_self: true,
        }
    }
}

// ============================================================================
// 120 FPS ELIGIBILITY REPORT ("NETWORK AND EVERYTHING IS ELIGIBLE")
// ============================================================================

#[derive(Debug, Clone)]
pub struct Eligibility120Report {
    pub eligible: bool,
    pub display_hz: u32,
    pub display_ok: bool,
    pub cpu_threads: usize,
    pub encode_ms: f32,
    pub hardware_ok: bool,
    pub rtt_ms: f32,
    pub rtt_measured: bool,
    pub rtt_ok: bool,
    pub loss_pct: f32,
    pub frame_drop_pct: f32,
    pub loss_ok: bool,
}

impl Eligibility120Report {
    pub fn summary_reason(&self) -> String {
        if self.eligible {
            return format!(
                "120 FPS Eligible ({} Hz • {:.0} ms)",
                self.display_hz, self.rtt_ms
            );
        }
        if !self.display_ok {
            return format!("Display is {} Hz (120 FPS needs ≥100 Hz)", self.display_hz);
        }
        if !self.hardware_ok {
            if self.cpu_threads < 6 {
                return format!("{} CPU threads (120 FPS needs ≥6)", self.cpu_threads);
            }
            return format!("Encoder load {:.1} ms (capped to 60 FPS)", self.encode_ms);
        }
        if !self.rtt_measured {
            return "Measuring peer latency for 120 FPS...".to_string();
        }
        if !self.rtt_ok {
            return format!("Ping {:.0} ms (120 FPS needs ≤35 ms)", self.rtt_ms);
        }
        format!(
            "Network loss {:.1}% / drop {:.1}% (capped to 60 FPS)",
            self.loss_pct, self.frame_drop_pct
        )
    }

    pub fn tooltip_checklist(&self) -> String {
        let mark = |ok: bool| if ok { "✓" } else { "✗" };
        let rtt_line = if self.rtt_measured {
            format!(
                "{} Network Ping: {:.1} ms (requires ≤ 35 ms)",
                mark(self.rtt_ok),
                self.rtt_ms
            )
        } else {
            "… Network Ping: measuring live RTT (requires ≤ 35 ms)".to_string()
        };
        let enc_detail = if self.encode_ms > 0.05 {
            format!(", {:.1} ms/frame", self.encode_ms)
        } else {
            String::new()
        };
        format!(
            "120 FPS Ultra-Smooth Eligibility Check:\n\
             {} Display Refresh: {} Hz (requires ≥ 100 Hz)\n\
             {} Hardware & Encoder: {} threads{}\n\
             {}\n\
             {} Link Stability: {:.2}% pkt loss, {:.1}% frame drop (requires < 0.8% / < 3.5%)",
            mark(self.display_ok),
            self.display_hz,
            mark(self.hardware_ok),
            self.cpu_threads,
            enc_detail,
            rtt_line,
            mark(self.loss_ok),
            self.loss_pct,
            self.frame_drop_pct,
        )
    }
}

// ============================================================================
// WIRE PACKET FRAMING & MULTI-SLOT OUT-OF-ORDER ASSEMBLER
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoChunkMeta {
    pub frame_id: u32,
    pub index: u16,
    pub count: u16,
    pub width: u16,
    pub height: u16,
    pub fps_hint: u8,
    pub flags: u8,
    pub quality: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedVideoPacket {
    FrameComplete {
        meta: VideoChunkMeta,
        jpeg: Vec<u8>,
    },
    StopNotice,
    ReceiverFeedback {
        completed_delta: u32,
        dropped_delta: u32,
        rx_fps_x10: u16,
        rx_kbps_div10: u16,
    },
}

pub fn build_stop_notice() -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&CTRL_FRAME_STOP.to_le_bytes());
    out[4..8].copy_from_slice(b"STOP");
    out
}

pub fn build_feedback_packet(
    completed_delta: u32,
    dropped_delta: u32,
    rx_fps_x10: u16,
    rx_kbps_div10: u16,
) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&CTRL_FRAME_FEEDBACK.to_le_bytes());
    out[4..8].copy_from_slice(&completed_delta.to_le_bytes());
    out[8..12].copy_from_slice(&dropped_delta.to_le_bytes());
    out[12..14].copy_from_slice(&rx_fps_x10.to_le_bytes());
    out[14..16].copy_from_slice(&rx_kbps_div10.to_le_bytes());
    out
}

#[allow(clippy::too_many_arguments)]
pub fn split_frame(
    frame_id: u32,
    width: u32,
    height: u32,
    fps_hint: u8,
    flags: u8,
    quality: u8,
    jpeg: &[u8],
) -> Vec<Vec<u8>> {
    if frame_id == CTRL_FRAME_STOP || frame_id == CTRL_FRAME_FEEDBACK || jpeg.is_empty() {
        return Vec::new();
    }
    let count = jpeg.len().div_ceil(CHUNK_PAYLOAD);
    if count == 0 || count > MAX_CHUNKS {
        return Vec::new();
    }
    let w16 = width.min(u16::MAX as u32) as u16;
    let h16 = height.min(u16::MAX as u32) as u16;

    jpeg.chunks(CHUNK_PAYLOAD)
        .enumerate()
        .map(|(i, c)| {
            let mut pkt = Vec::with_capacity(CHUNK_HEADER_LEN + c.len());
            pkt.extend_from_slice(&frame_id.to_le_bytes());
            pkt.extend_from_slice(&(i as u16).to_le_bytes());
            pkt.extend_from_slice(&(count as u16).to_le_bytes());
            pkt.extend_from_slice(&w16.to_le_bytes());
            pkt.extend_from_slice(&h16.to_le_bytes());
            pkt.push(fps_hint);
            pkt.push(flags);
            pkt.push(quality);
            pkt.push(0);
            pkt.extend_from_slice(c);
            pkt
        })
        .collect()
}

#[derive(Default)]
struct FrameSlot {
    id: u32,
    meta: Option<VideoChunkMeta>,
    parts: Vec<Vec<u8>>,
    have: usize,
    total_bytes: usize,
}

impl FrameSlot {
    fn reset(&mut self, meta: VideoChunkMeta) {
        self.id = meta.frame_id;
        self.meta = Some(meta);
        self.parts.clear();
        self.parts.resize_with(meta.count as usize, Vec::new);
        self.have = 0;
        self.total_bytes = 0;
    }

    fn clear(&mut self) {
        self.id = 0;
        self.meta = None;
        self.parts.clear();
        self.have = 0;
        self.total_bytes = 0;
    }
}

/// 3-slot out-of-order UDP frame assembler so slight packet reordering across consecutive
/// 120 FPS frames never prematurely drops an almost-complete frame.
#[derive(Default)]
struct MultiSlotAssembler {
    slots: [FrameSlot; 3],
    highest_completed: u32,
    completed_delta: u32,
    dropped_delta: u32,
}

impl MultiSlotAssembler {
    fn push(&mut self, p: &[u8]) -> Option<DecodedVideoPacket> {
        if p.len() < 8 {
            return None;
        }
        let id = u32::from_le_bytes(p[0..4].try_into().ok()?);
        if id == CTRL_FRAME_STOP {
            if &p[4..8] == b"STOP" {
                for s in &mut self.slots {
                    s.clear();
                }
                return Some(DecodedVideoPacket::StopNotice);
            }
            return None;
        }
        if id == CTRL_FRAME_FEEDBACK {
            if p.len() < 16 {
                return None;
            }
            let completed_delta = u32::from_le_bytes(p[4..8].try_into().ok()?);
            let dropped_delta = u32::from_le_bytes(p[8..12].try_into().ok()?);
            let rx_fps_x10 = u16::from_le_bytes(p[12..14].try_into().ok()?);
            let rx_kbps_div10 = u16::from_le_bytes(p[14..16].try_into().ok()?);
            return Some(DecodedVideoPacket::ReceiverFeedback {
                completed_delta,
                dropped_delta,
                rx_fps_x10,
                rx_kbps_div10,
            });
        }

        if p.len() <= CHUNK_HEADER_LEN || p.len() > CHUNK_HEADER_LEN + CHUNK_PAYLOAD {
            return None;
        }
        let index = u16::from_le_bytes(p[4..6].try_into().ok()?);
        let count = u16::from_le_bytes(p[6..8].try_into().ok()?);
        if count == 0
            || count as usize > MAX_CHUNKS
            || index >= count
            || id <= self.highest_completed
        {
            return None;
        }

        let meta = VideoChunkMeta {
            frame_id: id,
            index,
            count,
            width: u16::from_le_bytes(p[8..10].try_into().ok()?),
            height: u16::from_le_bytes(p[10..12].try_into().ok()?),
            fps_hint: p[12],
            flags: p[13],
            quality: p[14],
        };

        // Locate existing slot or claim empty / oldest slot
        let slot_idx = if let Some(pos) = self.slots.iter().position(|s| s.id == id) {
            if self.slots[pos].parts.len() != count as usize {
                return None;
            }
            pos
        } else if let Some(empty_pos) = self.slots.iter().position(|s| s.id == 0) {
            self.slots[empty_pos].reset(meta);
            empty_pos
        } else {
            let (oldest_pos, oldest_id) = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.id)
                .map(|(i, s)| (i, s.id))?;
            if id < oldest_id {
                return None;
            }
            if self.slots[oldest_pos].have > 0 {
                self.dropped_delta = self.dropped_delta.saturating_add(1);
            }
            self.slots[oldest_pos].reset(meta);
            oldest_pos
        };

        let slot = &mut self.slots[slot_idx];
        let idx = index as usize;
        if slot.parts[idx].is_empty() {
            let slice = &p[CHUNK_HEADER_LEN..];
            slot.parts[idx] = slice.to_vec();
            slot.have += 1;
            slot.total_bytes += slice.len();
        }
        if slot.have < count as usize {
            return None;
        }

        let out_meta = slot.meta.unwrap_or(meta);
        let mut assembled = Vec::with_capacity(slot.total_bytes);
        for part in &mut slot.parts {
            assembled.extend_from_slice(part);
        }
        slot.clear();

        // Any older partial slots prior to `id` are now obsolete; count & retire them cleanly
        for s in &mut self.slots {
            if s.id != 0 && s.id < id {
                if s.have > 0 {
                    self.dropped_delta = self.dropped_delta.saturating_add(1);
                }
                s.clear();
            }
        }

        self.highest_completed = id;
        self.completed_delta = self.completed_delta.saturating_add(1);
        Some(DecodedVideoPacket::FrameComplete {
            meta: out_meta,
            jpeg: assembled,
        })
    }

    fn take_feedback_deltas(&mut self) -> (u32, u32) {
        let c = self.completed_delta;
        let d = self.dropped_delta;
        self.completed_delta = 0;
        self.dropped_delta = 0;
        (c, d)
    }
}

// ============================================================================
// READY DECODED FRAMES & SHARED SCREEN-SHARE CONTROLLER
// ============================================================================

#[derive(Clone)]
pub struct DecodedStreamFrame {
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps_hint: u8,
    pub is_custom_window: bool,
    pub auto_120_active: bool,
    pub image: Arc<egui::ColorImage>,
    pub received_at: Instant,
}

pub struct OutgoingEncodedFrame {
    pub width: u32,
    pub height: u32,
    pub fps_hint: u8,
    pub flags: u8,
    pub quality: u8,
    pub jpeg: Vec<u8>,
}

struct DecodeJob {
    meta: VideoChunkMeta,
    jpeg: Vec<u8>,
}

pub struct ScreenShare {
    sharing: AtomicBool,
    in_call: AtomicBool,
    generation: AtomicU64,
    settings: Mutex<ScreenStreamSettings>,
    outgoing: Mutex<Option<OutgoingEncodedFrame>>,
    stop_notice_pending: AtomicBool,

    // Decoded peer video frame + local preview frame (never blocks egui UI thread!)
    peer_frame: Mutex<Option<DecodedStreamFrame>>,
    local_preview: Mutex<Option<DecodedStreamFrame>>,
    assembler: Mutex<MultiSlotAssembler>,
    decode_tx: Mutex<Option<SyncSender<DecodeJob>>>,
    repaint_ctx: Mutex<Option<egui::Context>>,
    error: Mutex<Option<String>>,

    // Live TX / RX / Eligibility telemetry (lock-free atomics)
    net_rtt_ms_bits: AtomicU32,
    net_loss_pct_bits: AtomicU32,
    peer_frame_drop_pct_bits: AtomicU32,
    encode_ms_bits: AtomicU32,
    active_source_hz: AtomicU32,
    effective_tx_fps: AtomicU32,
    measured_tx_fps_bits: AtomicU32,
    tx_bitrate_kbps_bits: AtomicU32,
    rx_fps_bits: AtomicU32,
    rx_bitrate_kbps_bits: AtomicU32,
    rx_bytes_window: AtomicU64,
    rx_frames_window: AtomicU32,
    last_feedback_at: Mutex<Option<Instant>>,
    auto_capped_from_120: AtomicBool,
    send_stop_burst: AtomicU32,
}

impl Default for ScreenShare {
    fn default() -> Self {
        Self {
            sharing: AtomicBool::new(false),
            in_call: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            settings: Mutex::new(ScreenStreamSettings::default()),
            outgoing: Mutex::new(None),
            stop_notice_pending: AtomicBool::new(false),
            peer_frame: Mutex::new(None),
            local_preview: Mutex::new(None),
            assembler: Mutex::new(MultiSlotAssembler::default()),
            decode_tx: Mutex::new(None),
            repaint_ctx: Mutex::new(None),
            error: Mutex::new(None),
            net_rtt_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            net_loss_pct_bits: AtomicU32::new(0.0f32.to_bits()),
            peer_frame_drop_pct_bits: AtomicU32::new(0.0f32.to_bits()),
            encode_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            active_source_hz: AtomicU32::new(primary_display_refresh_hz()),
            effective_tx_fps: AtomicU32::new(60),
            measured_tx_fps_bits: AtomicU32::new(0.0f32.to_bits()),
            tx_bitrate_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_fps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_bitrate_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_bytes_window: AtomicU64::new(0),
            rx_frames_window: AtomicU32::new(0),
            last_feedback_at: Mutex::new(None),
            auto_capped_from_120: AtomicBool::new(false),
            send_stop_burst: AtomicU32::new(0),
        }
    }
}

impl ScreenShare {
    pub fn set_repaint_ctx(&self, ctx: egui::Context) {
        if let Ok(mut g) = self.repaint_ctx.lock() {
            if g.is_none() {
                *g = Some(ctx);
            }
        }
    }

    fn request_ui_repaint(&self) {
        if let Ok(g) = self.repaint_ctx.lock() {
            if let Some(ref ctx) = *g {
                ctx.request_repaint();
            }
        }
    }

    /// Called when a call starts and ends. Sharing never resumes automatically across calls.
    pub fn set_in_call(self: &Arc<Self>, on: bool) {
        self.in_call.store(on, Ordering::SeqCst);
        self.sharing.store(false, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.send_stop_burst.store(0, Ordering::Relaxed);
        self.stop_notice_pending.store(false, Ordering::Relaxed);
        self.auto_capped_from_120.store(false, Ordering::Relaxed);
        self.net_rtt_ms_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.net_loss_pct_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.peer_frame_drop_pct_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.encode_ms_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.measured_tx_fps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.tx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_bytes_window.store(0, Ordering::Relaxed);
        self.rx_frames_window.store(0, Ordering::Relaxed);

        if let Ok(mut out) = self.outgoing.lock() {
            *out = None;
        }
        if let Ok(mut pf) = self.peer_frame.lock() {
            *pf = None;
        }
        if let Ok(mut lp) = self.local_preview.lock() {
            *lp = None;
        }
        if let Ok(mut asm) = self.assembler.lock() {
            *asm = MultiSlotAssembler::default();
        }
        if let Ok(mut fb) = self.last_feedback_at.lock() {
            *fb = if on { Some(Instant::now()) } else { None };
        }
        if let Ok(mut err) = self.error.lock() {
            *err = None;
        }

        if on {
            self.ensure_decoder_worker();
        } else if let Ok(mut dtx) = self.decode_tx.lock() {
            *dtx = None;
        }
        self.request_ui_repaint();
    }

    fn ensure_decoder_worker(self: &Arc<Self>) {
        let mut guard = self.decode_tx.lock().unwrap();
        if guard.is_some() {
            return;
        }
        // Bounded to 2 latest frames so slow GPU uploads never build decode lag
        let (tx, rx) = mpsc::sync_channel::<DecodeJob>(2);
        *guard = Some(tx);
        drop(guard);

        let me = Arc::clone(self);
        thread::spawn(move || {
            let mut fps_window_start = Instant::now();
            let mut decoded_in_window = 0u32;

            while let Ok(mut job) = rx.recv() {
                // Coalesce to newest waiting frame if multiple arrived simultaneously
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                if !me.in_call.load(Ordering::Relaxed) {
                    break;
                }
                let Some(color_img) = decode_jpeg_frame(&job.jpeg) else {
                    continue;
                };
                let w = color_img.size[0] as u32;
                let h = color_img.size[1] as u32;
                decoded_in_window += 1;
                let elapsed = fps_window_start.elapsed().as_secs_f32();
                if elapsed >= 0.45 {
                    let fps = decoded_in_window as f32 / elapsed;
                    me.rx_fps_bits.store(fps.to_bits(), Ordering::Relaxed);
                    decoded_in_window = 0;
                    fps_window_start = Instant::now();
                }

                let frame = DecodedStreamFrame {
                    frame_id: job.meta.frame_id,
                    width: w,
                    height: h,
                    fps_hint: job.meta.fps_hint,
                    is_custom_window: (job.meta.flags & FLAG_CUSTOM_WINDOW) != 0,
                    auto_120_active: (job.meta.flags & FLAG_AUTO_120_ACTIVE) != 0,
                    image: Arc::new(color_img),
                    received_at: Instant::now(),
                };
                if let Ok(mut slot) = me.peer_frame.lock() {
                    *slot = Some(frame);
                }
                me.request_ui_repaint();
            }
        });
    }

    pub fn is_sharing(&self) -> bool {
        self.sharing.load(Ordering::SeqCst)
    }

    pub fn settings(&self) -> ScreenStreamSettings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn update_settings(&self, next: ScreenStreamSettings) {
        let hz = detect_target_refresh_hz(&next.target);
        self.active_source_hz.store(hz, Ordering::Relaxed);
        let preview_on = next.preview_self;
        if let Ok(mut s) = self.settings.lock() {
            *s = next;
        }
        if !preview_on {
            if let Ok(mut lp) = self.local_preview.lock() {
                *lp = None;
            }
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    pub fn clear_error(&self) {
        if let Ok(mut e) = self.error.lock() {
            *e = None;
        }
    }

    pub fn update_network_metrics(&self, rtt_ms: f32, loss_pct: f32) {
        self.net_rtt_ms_bits
            .store(rtt_ms.to_bits(), Ordering::Relaxed);
        self.net_loss_pct_bits
            .store(loss_pct.to_bits(), Ordering::Relaxed);
    }

    pub fn set_tx_bitrate_kbps(&self, kbps: f32) {
        self.tx_bitrate_kbps_bits
            .store(kbps.to_bits(), Ordering::Relaxed);
    }

    pub fn tx_bitrate_mbps(&self) -> f32 {
        f32::from_bits(self.tx_bitrate_kbps_bits.load(Ordering::Relaxed)) / 1000.0
    }

    pub fn rx_bitrate_mbps(&self) -> f32 {
        f32::from_bits(self.rx_bitrate_kbps_bits.load(Ordering::Relaxed)) / 1000.0
    }

    pub fn measured_tx_fps(&self) -> f32 {
        f32::from_bits(self.measured_tx_fps_bits.load(Ordering::Relaxed))
    }

    pub fn measured_rx_fps(&self) -> f32 {
        f32::from_bits(self.rx_fps_bits.load(Ordering::Relaxed))
    }

    pub fn effective_target_fps(&self) -> u32 {
        self.effective_tx_fps.load(Ordering::Relaxed)
    }

    pub fn is_auto_capped_from_120(&self) -> bool {
        self.auto_capped_from_120.load(Ordering::Relaxed)
    }

    /// Evaluate all 4 real-time criteria required to unlock & sustain 120 FPS streaming.
    pub fn evaluate_120fps_eligibility(&self) -> Eligibility120Report {
        self.evaluate_120fps_with_hysteresis(false)
    }

    fn evaluate_120fps_with_hysteresis(&self, currently_120: bool) -> Eligibility120Report {
        let display_hz = self.active_source_hz.load(Ordering::Relaxed).max(60);
        let display_ok = display_hz >= 100;

        let cpu_threads = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let encode_ms = f32::from_bits(self.encode_ms_bits.load(Ordering::Relaxed));
        let max_encode_ms = if currently_120 { 24.0 } else { 20.0 };
        let hardware_ok = cpu_threads >= 6 && (encode_ms <= 0.05 || encode_ms <= max_encode_ms);

        let rtt_ms = f32::from_bits(self.net_rtt_ms_bits.load(Ordering::Relaxed));
        let rtt_measured = rtt_ms > 0.05;
        let rtt_limit = if currently_120 { 42.0 } else { 35.0 };
        let rtt_ok = rtt_measured && rtt_ms <= rtt_limit;

        let loss_pct = f32::from_bits(self.net_loss_pct_bits.load(Ordering::Relaxed));
        let frame_drop_pct = f32::from_bits(self.peer_frame_drop_pct_bits.load(Ordering::Relaxed));
        let loss_limit = if currently_120 { 1.2 } else { 0.8 };
        let drop_limit = if currently_120 { 5.0 } else { 3.5 };
        let loss_ok = loss_pct < loss_limit && frame_drop_pct < drop_limit;

        let eligible = display_ok && hardware_ok && rtt_ok && loss_ok;
        Eligibility120Report {
            eligible,
            display_hz,
            display_ok,
            cpu_threads,
            encode_ms,
            hardware_ok,
            rtt_ms,
            rtt_measured,
            rtt_ok,
            loss_pct,
            frame_drop_pct,
            loss_ok,
        }
    }

    /// Start sharing with the current `ScreenStreamSettings`.
    pub fn start(self: &Arc<Self>, settings: ScreenStreamSettings) {
        if !self.in_call.load(Ordering::SeqCst) {
            return;
        }
        self.update_settings(settings);
        self.clear_error();
        self.send_stop_burst.store(0, Ordering::Relaxed);
        if self.sharing.swap(true, Ordering::SeqCst) {
            return;
        }

        let me = Arc::clone(self);
        let mine = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || run_capture_pipeline(me, mine));
    }

    /// Cleanly stop sharing and queue an encrypted STOP control burst so peer UI clears immediately.
    pub fn stop(&self) {
        if self.sharing.swap(false, Ordering::SeqCst) {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.send_stop_burst.store(3, Ordering::Relaxed);
        }
        if let Ok(mut out) = self.outgoing.lock() {
            *out = None;
        }
        if let Ok(mut lp) = self.local_preview.lock() {
            *lp = None;
        }
        self.measured_tx_fps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.tx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.auto_capped_from_120.store(false, Ordering::Relaxed);
        self.request_ui_repaint();
    }

    pub fn take_stop_packet(&self) -> Option<[u8; 8]> {
        let cur = self.send_stop_burst.load(Ordering::Relaxed);
        if cur > 0 {
            self.send_stop_burst.fetch_sub(1, Ordering::Relaxed);
            Some(build_stop_notice())
        } else {
            None
        }
    }

    pub fn take_outgoing(&self) -> Option<OutgoingEncodedFrame> {
        self.outgoing
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .filter(|_| self.is_sharing())
    }

    /// Periodically build a tiny 16-byte encrypted feedback packet when actively receiving video.
    pub fn poll_outgoing_feedback(&self) -> Option<[u8; 16]> {
        let mut last_guard = self.last_feedback_at.lock().ok()?;
        let last = (*last_guard)?;
        let elapsed = last.elapsed();
        if elapsed < Duration::from_millis(320) {
            return None;
        }

        let (completed, dropped) = self.assembler.lock().ok()?.take_feedback_deltas();
        let bytes = self.rx_bytes_window.swap(0, Ordering::Relaxed);
        let secs = elapsed.as_secs_f32().max(0.05);
        let kbps = (bytes as f32 * 8.0) / (secs * 1000.0);
        self.rx_bitrate_kbps_bits
            .store(kbps.to_bits(), Ordering::Relaxed);
        *last_guard = Some(Instant::now());

        if completed == 0 && dropped == 0 && bytes == 0 {
            return None;
        }

        let fps_x10 = (self.measured_rx_fps() * 10.0).clamp(0.0, 2400.0) as u16;
        let kbps_div10 = (kbps / 10.0).clamp(0.0, 65000.0) as u16;
        Some(build_feedback_packet(
            completed, dropped, fps_x10, kbps_div10,
        ))
    }

    /// Feed one authenticated, anti-replay-verified video payload from the peer.
    pub fn receive(&self, payload: &[u8]) {
        self.rx_bytes_window
            .fetch_add(payload.len() as u64 + 29, Ordering::Relaxed);

        let pkt = {
            let Ok(mut asm) = self.assembler.lock() else {
                return;
            };
            asm.push(payload)
        };

        match pkt {
            Some(DecodedVideoPacket::FrameComplete { meta, jpeg }) => {
                self.rx_frames_window.fetch_add(1, Ordering::Relaxed);
                if let Ok(guard) = self.decode_tx.lock() {
                    if let Some(ref tx) = *guard {
                        // Non-blocking send; if decoder has 2 newer frames queued, skip stale work
                        let _ = tx.try_send(DecodeJob { meta, jpeg });
                    }
                }
            }
            Some(DecodedVideoPacket::StopNotice) => {
                if let Ok(mut pf) = self.peer_frame.lock() {
                    *pf = None;
                }
                self.rx_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                self.rx_bitrate_kbps_bits
                    .store(0.0f32.to_bits(), Ordering::Relaxed);
                self.request_ui_repaint();
            }
            Some(DecodedVideoPacket::ReceiverFeedback {
                completed_delta,
                dropped_delta,
                ..
            }) => {
                let total = completed_delta.saturating_add(dropped_delta);
                if total > 0 {
                    let inst_drop = (dropped_delta as f32 / total as f32) * 100.0;
                    let prev =
                        f32::from_bits(self.peer_frame_drop_pct_bits.load(Ordering::Relaxed));
                    let smoothed = prev * 0.55 + inst_drop * 0.45;
                    self.peer_frame_drop_pct_bits
                        .store(smoothed.to_bits(), Ordering::Relaxed);
                }
            }
            None => {}
        }
    }

    /// Snapshot latest active peer frame (automatically expires if stalled > 3.5s).
    pub fn latest_peer_frame(&self) -> Option<DecodedStreamFrame> {
        let mut guard = self.peer_frame.lock().ok()?;
        if let Some(ref f) = *guard {
            if f.received_at.elapsed() > Duration::from_millis(3500) {
                *guard = None;
                self.rx_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                self.rx_bitrate_kbps_bits
                    .store(0.0f32.to_bits(), Ordering::Relaxed);
                return None;
            }
        }
        guard.clone()
    }

    pub fn latest_local_preview(&self) -> Option<DecodedStreamFrame> {
        if !self.is_sharing() {
            return None;
        }
        self.local_preview.lock().ok().and_then(|g| g.clone())
    }

    pub fn has_active_video_stage(&self) -> bool {
        self.latest_peer_frame().is_some() || (self.is_sharing() && self.settings().preview_self)
    }
}

// ============================================================================
// PARALLEL CAPTURE + MULTI-CORE JPEG ENCODER PIPELINE
// ============================================================================

struct RawCaptureJob {
    seq: u32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    fps_hint: u8,
    flags: u8,
    quality: u8,
    want_preview: bool,
}

fn run_capture_pipeline(share: Arc<ScreenShare>, generation: u64) {
    let _timer_guard = HighResTimerGuard::acquire();

    let worker_count = thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(3);

    let (job_tx, job_rx) = mpsc::sync_channel::<RawCaptureJob>(worker_count);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(worker_count + 2);
    let latest_published_seq = Arc::new(AtomicU32::new(0));

    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let rx = Arc::clone(&job_rx);
        let ret_tx = recycle_tx.clone();
        let share_w = Arc::clone(&share);
        let latest_seq = Arc::clone(&latest_published_seq);

        workers.push(thread::spawn(move || {
            let mut rgb_buf: Vec<u8> = Vec::new();
            let mut jpeg_buf: Vec<u8> = Vec::with_capacity(192 * 1024);

            loop {
                let job = {
                    let Ok(lock) = rx.lock() else {
                        break;
                    };
                    match lock.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                };

                let t0 = Instant::now();
                let pixel_count = (job.width as usize) * (job.height as usize);
                rgb_buf.resize(pixel_count * 3, 0);
                bgra_to_rgb_fast(&job.bgra, &mut rgb_buf);

                let preview_img = if job.want_preview {
                    Some(build_downscaled_preview(
                        &job.bgra, job.width, job.height, 960,
                    ))
                } else {
                    None
                };

                // Return multi-megabyte BGRA buffer to capture pool immediately
                let _ = ret_tx.try_send(job.bgra);

                let mut q = job.quality;
                let mut encoded_ok = false;
                for _attempt in 0..3 {
                    jpeg_buf.clear();
                    if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, q)
                        .encode(
                            &rgb_buf,
                            job.width,
                            job.height,
                            image::ExtendedColorType::Rgb8,
                        )
                        .is_err()
                    {
                        break;
                    }
                    if jpeg_buf.len() <= CHUNK_PAYLOAD * MAX_CHUNKS || q <= 32 {
                        encoded_ok = jpeg_buf.len() <= CHUNK_PAYLOAD * MAX_CHUNKS;
                        break;
                    }
                    q = q.saturating_sub(14).max(32);
                }

                let enc_ms = t0.elapsed().as_secs_f32() * 1000.0;
                let prev_ms = f32::from_bits(share_w.encode_ms_bits.load(Ordering::Relaxed));
                let smooth_ms = if prev_ms <= 0.05 {
                    enc_ms
                } else {
                    prev_ms * 0.75 + enc_ms * 0.25
                };
                share_w
                    .encode_ms_bits
                    .store(smooth_ms.to_bits(), Ordering::Relaxed);

                if !encoded_ok || !share_w.is_sharing() {
                    continue;
                }

                // Publish monotonically so an older frame never overwrites a newer frame
                let mut cur = latest_seq.load(Ordering::Relaxed);
                let mut won = false;
                while job.seq > cur {
                    match latest_seq.compare_exchange_weak(
                        cur,
                        job.seq,
                        Ordering::SeqCst,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            won = true;
                            break;
                        }
                        Err(actual) => cur = actual,
                    }
                }

                if won {
                    if let Some(pimg) = preview_img {
                        let pframe = DecodedStreamFrame {
                            frame_id: job.seq,
                            width: job.width,
                            height: job.height,
                            fps_hint: job.fps_hint,
                            is_custom_window: (job.flags & FLAG_CUSTOM_WINDOW) != 0,
                            auto_120_active: (job.flags & FLAG_AUTO_120_ACTIVE) != 0,
                            image: Arc::new(pimg),
                            received_at: Instant::now(),
                        };
                        if let Ok(mut lp) = share_w.local_preview.lock() {
                            *lp = Some(pframe);
                        }
                    }

                    let out_frame = OutgoingEncodedFrame {
                        width: job.width,
                        height: job.height,
                        fps_hint: job.fps_hint,
                        flags: job.flags,
                        quality: q,
                        jpeg: jpeg_buf.clone(),
                    };
                    if let Ok(mut out) = share_w.outgoing.lock() {
                        *out = Some(out_frame);
                    }
                    share_w.request_ui_repaint();
                }
            }
        }));
    }
    drop(recycle_tx);

    let mut capturer = PlatformCapturer::new();
    let mut seq: u32 = 0;
    let mut active_120 = false;
    let mut consecutive_120_ready = 0u8;
    let mut last_eval = Instant::now() - Duration::from_secs(1);
    let mut last_preview_at = Instant::now() - Duration::from_secs(1);
    let mut fps_meter_start = Instant::now();
    let mut captured_in_window = 0u32;
    let mut next_deadline = Instant::now();

    while share.is_sharing() && share.generation.load(Ordering::SeqCst) == generation {
        let cfg = share.settings();

        if last_eval.elapsed() >= Duration::from_millis(350) {
            let hz = detect_target_refresh_hz(&cfg.target);
            share.active_source_hz.store(hz, Ordering::Relaxed);
            let report = share.evaluate_120fps_with_hysteresis(active_120);
            if cfg.fps == ScreenFpsPreset::Fps120 {
                if report.eligible {
                    consecutive_120_ready = (consecutive_120_ready + 1).min(3);
                    if active_120 || consecutive_120_ready >= 1 {
                        active_120 = true;
                        share.auto_capped_from_120.store(false, Ordering::Relaxed);
                    }
                } else {
                    consecutive_120_ready = 0;
                    active_120 = false;
                    share.auto_capped_from_120.store(true, Ordering::Relaxed);
                }
            } else {
                active_120 = false;
                consecutive_120_ready = 0;
                share.auto_capped_from_120.store(false, Ordering::Relaxed);
            }
            last_eval = Instant::now();
        }

        let eff_fps = match cfg.fps {
            ScreenFpsPreset::Fps30 => 30,
            ScreenFpsPreset::Fps60 => 60,
            ScreenFpsPreset::Fps120 => {
                if active_120 {
                    120
                } else {
                    60
                }
            }
        };
        share.effective_tx_fps.store(eff_fps, Ordering::Relaxed);
        let frame_interval = Duration::from_nanos(1_000_000_000 / eff_fps as u64);

        let mut bgra = recycle_rx.try_recv().unwrap_or_default();
        let (max_w, max_h) = cfg.resolution.max_dimensions();

        match capturer.capture_bgra(
            &cfg.target,
            max_w,
            max_h,
            eff_fps,
            cfg.show_cursor,
            &mut bgra,
        ) {
            Ok((w, h)) => {
                seq = seq.wrapping_add(1).max(1);
                if seq == CTRL_FRAME_FEEDBACK {
                    seq = 1;
                }
                captured_in_window += 1;
                let meter_elapsed = fps_meter_start.elapsed().as_secs_f32();
                if meter_elapsed >= 0.45 {
                    let mfps = captured_in_window as f32 / meter_elapsed;
                    share
                        .measured_tx_fps_bits
                        .store(mfps.to_bits(), Ordering::Relaxed);
                    captured_in_window = 0;
                    fps_meter_start = Instant::now();
                }

                let drop_pct =
                    f32::from_bits(share.peer_frame_drop_pct_bits.load(Ordering::Relaxed));
                let base_q: u8 = if eff_fps >= 120 {
                    if max_w >= 2560 {
                        58
                    } else {
                        64
                    }
                } else if eff_fps >= 60 {
                    if max_w >= 2560 {
                        66
                    } else {
                        72
                    }
                } else {
                    76
                };
                let penalty = (drop_pct * 2.4).clamp(0.0, 22.0) as u8;
                let quality = base_q.saturating_sub(penalty).max(42);

                let mut flags = 0u8;
                if cfg.target.is_window() {
                    flags |= FLAG_CUSTOM_WINDOW;
                }
                if active_120 {
                    flags |= FLAG_AUTO_120_ACTIVE;
                }

                let want_preview =
                    cfg.preview_self && last_preview_at.elapsed() >= Duration::from_millis(33);
                if want_preview {
                    last_preview_at = Instant::now();
                }

                let _ = job_tx.try_send(RawCaptureJob {
                    seq,
                    width: w,
                    height: h,
                    bgra,
                    fps_hint: eff_fps as u8,
                    flags,
                    quality,
                    want_preview,
                });
            }
            Err(CaptureFailure::Fatal(msg)) => {
                share.sharing.store(false, Ordering::SeqCst);
                if let Ok(mut lp) = share.local_preview.lock() {
                    *lp = None;
                }
                if let Ok(mut err) = share.error.lock() {
                    *err = Some(msg);
                }
                share.send_stop_burst.store(3, Ordering::Relaxed);
                share.request_ui_repaint();
                break;
            }
            Err(CaptureFailure::Transient) => {}
        }

        // Precision 60 / 120 FPS deadline pacer (1ms OS timer + sub-ms spin finish)
        next_deadline += frame_interval;
        let now = Instant::now();
        if next_deadline < now {
            next_deadline = now;
        } else {
            let rem = next_deadline - now;
            if rem > Duration::from_micros(1500) {
                thread::sleep(rem - Duration::from_micros(900));
            }
            while Instant::now() < next_deadline {
                std::hint::spin_loop();
            }
        }
    }

    drop(job_tx);
    for w in workers {
        let _ = w.join();
    }
}

enum CaptureFailure {
    #[cfg_attr(not(windows), allow(dead_code))]
    Transient,
    Fatal(String),
}

#[inline]
fn bgra_to_rgb_fast(bgra: &[u8], rgb: &mut [u8]) {
    let (src_chunks, _) = bgra.as_chunks::<4>();
    let (dst_chunks, _) = rgb.as_chunks_mut::<3>();
    for (p, out) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        *out = [p[2], p[1], p[0]];
    }
}

fn build_downscaled_preview(bgra: &[u8], w: u32, h: u32, max_preview_w: u32) -> egui::ColorImage {
    let out_w = w.min(max_preview_w).max(1);
    let out_h = ((h as u64 * out_w as u64) / w.max(1) as u64).max(1) as u32;
    let mut pixels = Vec::with_capacity((out_w * out_h) as usize);

    for oy in 0..out_h {
        let sy = ((oy as u64 * h as u64) / out_h as u64).min(h.saturating_sub(1) as u64) as usize;
        let row_off = sy * (w as usize) * 4;
        for ox in 0..out_w {
            let sx =
                ((ox as u64 * w as u64) / out_w as u64).min(w.saturating_sub(1) as u64) as usize;
            let idx = row_off + sx * 4;
            pixels.push(egui::Color32::from_rgb(
                bgra[idx + 2],
                bgra[idx + 1],
                bgra[idx],
            ));
        }
    }

    egui::ColorImage {
        size: [out_w as usize, out_h as usize],
        pixels,
    }
}

fn decode_jpeg_frame(jpeg: &[u8]) -> Option<egui::ColorImage> {
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    reader.limits(limits);
    let img = reader.decode().ok()?.to_rgb8();
    let size = [img.width() as usize, img.height() as usize];
    Some(egui::ColorImage::from_rgb(size, img.as_raw()))
}

fn compute_scaled_dimensions(src_w: i32, src_h: i32, max_w: u32, max_h: u32) -> (i32, i32) {
    let sw = src_w.max(2) as f64;
    let sh = src_h.max(2) as f64;
    let scale = (max_w as f64 / sw).min(max_h as f64 / sh).min(1.0);
    let dw = (((sw * scale).round() as i32) & !1).clamp(2, 3840);
    let dh = (((sh * scale).round() as i32) & !1).clamp(2, 2160);
    (dw, dh)
}

// ============================================================================
// WINDOWS 1ms HIGH-RES SCHEDULER TIMER GUARD (FOR TRUE 60 / 120 FPS PACING)
// ============================================================================

pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

impl HighResTimerGuard {
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            let ok = unsafe { timeBeginPeriod(1) == 0 };
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

// ============================================================================
// WIN32 MULTI-MONITOR & CUSTOM WINDOW DISCOVERY + PERSISTENT DIB CAPTURER
// ============================================================================

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
        EnumDisplaySettingsW, GetDC, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject,
        SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, DEVMODEW,
        DIB_RGB_COLORS, ENUM_CURRENT_SETTINGS, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR,
        MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, SRCCOPY,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, EnumWindows, GetCursorInfo, GetIconInfo, GetShellWindow, GetSystemMetrics,
        GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindow,
        IsWindowVisible, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, GWL_EXSTYLE, ICONINFO,
        PW_RENDERFULLCONTENT, SM_CXSCREEN, SM_CYSCREEN, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    #[link(name = "user32")]
    extern "system" {
        fn PrintWindow(hwnd: HWND, hdcblt: HDC, nflags: u32) -> BOOL;
    }

    pub fn query_device_refresh_hz(device_wide_null_term: &[u16]) -> u32 {
        unsafe {
            let mut dm: DEVMODEW = std::mem::zeroed();
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let ptr = if device_wide_null_term.is_empty() || device_wide_null_term[0] == 0 {
                std::ptr::null()
            } else {
                device_wide_null_term.as_ptr()
            };
            if EnumDisplaySettingsW(ptr, ENUM_CURRENT_SETTINGS, &mut dm) != 0
                && dm.dmDisplayFrequency > 1
            {
                dm.dmDisplayFrequency
            } else {
                60
            }
        }
    }

    pub fn primary_refresh_hz() -> u32 {
        query_device_refresh_hz(&[])
    }

    pub fn enumerate_monitors() -> Vec<MonitorInfo> {
        unsafe extern "system" fn enum_monitor_cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let list = &mut *(lparam as *mut Vec<MonitorInfo>);
            let mut mi: MONITORINFOEXW = std::mem::zeroed();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>()) != 0 {
                let r = mi.monitorInfo.rcMonitor;
                let w = (r.right - r.left).max(0) as u32;
                let h = (r.bottom - r.top).max(0) as u32;
                if w > 0 && h > 0 {
                    let hz = query_device_refresh_hz(&mi.szDevice);
                    let len = mi
                        .szDevice
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(mi.szDevice.len());
                    let dev = String::from_utf16_lossy(&mi.szDevice[..len]);
                    let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
                    list.push(MonitorInfo {
                        index: 0,
                        device_name: dev,
                        label: String::new(),
                        x: r.left,
                        y: r.top,
                        width: w,
                        height: h,
                        refresh_hz: hz,
                        is_primary,
                    });
                }
            }
            1
        }

        let mut list: Vec<MonitorInfo> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(enum_monitor_cb),
                (&mut list as *mut Vec<MonitorInfo>) as LPARAM,
            );
        }

        if list.is_empty() {
            let (sw, sh) =
                unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
            let w = sw.max(1280) as u32;
            let h = sh.max(720) as u32;
            let hz = primary_refresh_hz();
            list.push(MonitorInfo {
                index: 0,
                device_name: "DISPLAY1".to_string(),
                label: format!("Display 1 (Primary) — {w}×{h} @ {hz} Hz"),
                x: 0,
                y: 0,
                width: w,
                height: h,
                refresh_hz: hz,
                is_primary: true,
            });
            return list;
        }

        list.sort_by_key(|m| (!m.is_primary, m.x, m.y));
        for (idx, m) in list.iter_mut().enumerate() {
            m.index = idx;
            let tag = if m.is_primary { " (Primary)" } else { "" };
            m.label = format!(
                "Display {}{tag} — {}×{} @ {} Hz",
                idx + 1,
                m.width,
                m.height,
                m.refresh_hz
            );
        }
        list
    }

    pub fn hwnd_refresh_hz(hwnd: HWND) -> u32 {
        unsafe {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if hmon.is_null() {
                return primary_refresh_hz();
            }
            let mut mi: MONITORINFOEXW = std::mem::zeroed();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>()) != 0 {
                query_device_refresh_hz(&mi.szDevice)
            } else {
                primary_refresh_hz()
            }
        }
    }

    pub fn enumerate_windows(exclude_hwnd: Option<usize>) -> Vec<WindowInfo> {
        struct EnumCtx {
            exclude: Option<usize>,
            shell: usize,
            out: Vec<WindowInfo>,
        }

        unsafe extern "system" fn enum_win_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam as *mut EnumCtx);
            let raw = hwnd as usize;
            if raw == 0 || raw == ctx.shell || ctx.exclude == Some(raw) {
                return 1;
            }
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }

            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            ) == 0
                && cloaked != 0
            {
                return 1;
            }

            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW) != 0 && (ex_style & WS_EX_APPWINDOW) == 0 {
                return 1;
            }

            let tlen = GetWindowTextLengthW(hwnd);
            if tlen <= 0 {
                return 1;
            }
            let cap = (tlen as usize + 1).min(256);
            let mut buf = vec![0u16; cap];
            let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), cap as i32);
            if copied <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&buf[..copied as usize])
                .trim()
                .to_string();
            if title.is_empty()
                || title == "Program Manager"
                || title == "Windows Input Experience"
                || title == "Settings" && IsIconic(hwnd) != 0
            {
                return 1;
            }

            let minimized = IsIconic(hwnd) != 0;
            let mut rect: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return 1;
            }
            let w = (rect.right - rect.left).max(0) as u32;
            let h = (rect.bottom - rect.top).max(0) as u32;
            if !minimized && (w < 80 || h < 60) {
                return 1;
            }

            let refresh_hz = hwnd_refresh_hz(hwnd);
            ctx.out.push(WindowInfo {
                hwnd: raw,
                title,
                width: if minimized { 0 } else { w },
                height: if minimized { 0 } else { h },
                refresh_hz,
                minimized,
            });
            1
        }

        let shell = unsafe { GetShellWindow() as usize };
        let mut ctx = EnumCtx {
            exclude: exclude_hwnd,
            shell,
            out: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(Some(enum_win_cb), (&mut ctx as *mut EnumCtx) as LPARAM);
        }
        ctx.out
    }

    struct DibSurface {
        dc: HDC,
        bmp: HBITMAP,
        old_obj: HGDIOBJ,
        bits: *mut u8,
        width: i32,
        height: i32,
    }

    impl DibSurface {
        unsafe fn ensure(
            screen_dc: HDC,
            slot: &mut Option<Self>,
            w: i32,
            h: i32,
        ) -> Result<&mut Self, CaptureFailure> {
            let needs_recreate = match slot {
                Some(s) => s.width != w || s.height != h || s.dc.is_null() || s.bits.is_null(),
                None => true,
            };
            if needs_recreate {
                *slot = None;
                let dc = CreateCompatibleDC(screen_dc);
                if dc.is_null() {
                    return Err(CaptureFailure::Transient);
                }
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = w;
                bmi.bmiHeader.biHeight = -h; // top-down scanlines
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;

                let mut bits_void: *mut c_void = std::ptr::null_mut();
                let bmp = CreateDIBSection(
                    screen_dc,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits_void,
                    std::ptr::null_mut(),
                    0,
                );
                if bmp.is_null() || bits_void.is_null() {
                    if !bmp.is_null() {
                        DeleteObject(bmp);
                    }
                    DeleteDC(dc);
                    return Err(CaptureFailure::Transient);
                }
                let old_obj = SelectObject(dc, bmp);
                *slot = Some(Self {
                    dc,
                    bmp,
                    old_obj,
                    bits: bits_void.cast::<u8>(),
                    width: w,
                    height: h,
                });
            }
            Ok(slot.as_mut().unwrap())
        }
    }

    impl Drop for DibSurface {
        fn drop(&mut self) {
            unsafe {
                if !self.dc.is_null() && !self.old_obj.is_null() {
                    SelectObject(self.dc, self.old_obj);
                }
                if !self.bmp.is_null() {
                    DeleteObject(self.bmp);
                }
                if !self.dc.is_null() {
                    DeleteDC(self.dc);
                }
            }
        }
    }

    #[derive(Default)]
    pub struct WinCapturer {
        out_dib: Option<DibSurface>,
        win_src_dib: Option<DibSurface>,
        cached_monitors: Vec<MonitorInfo>,
        last_mon_refresh: Option<Instant>,
    }

    impl WinCapturer {
        pub fn capture(
            &mut self,
            target: &CaptureTarget,
            max_w: u32,
            max_h: u32,
            eff_fps: u32,
            show_cursor: bool,
            out_bgra: &mut Vec<u8>,
        ) -> Result<(u32, u32), CaptureFailure> {
            unsafe {
                let screen_dc = GetDC(std::ptr::null_mut());
                if screen_dc.is_null() {
                    return Err(CaptureFailure::Transient);
                }
                let res = self.capture_with_screen_dc(
                    screen_dc,
                    target,
                    max_w,
                    max_h,
                    eff_fps,
                    show_cursor,
                    out_bgra,
                );
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                res
            }
        }

        #[allow(clippy::too_many_arguments)]
        unsafe fn capture_with_screen_dc(
            &mut self,
            screen_dc: HDC,
            target: &CaptureTarget,
            max_w: u32,
            max_h: u32,
            eff_fps: u32,
            show_cursor: bool,
            out_bgra: &mut Vec<u8>,
        ) -> Result<(u32, u32), CaptureFailure> {
            match target {
                CaptureTarget::Monitor { index } => {
                    if self.cached_monitors.is_empty()
                        || self
                            .last_mon_refresh
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
                    {
                        self.cached_monitors = enumerate_monitors();
                        self.last_mon_refresh = Some(Instant::now());
                    }
                    let mon = self
                        .cached_monitors
                        .iter()
                        .find(|m| m.index == *index)
                        .or_else(|| self.cached_monitors.first())
                        .ok_or_else(|| CaptureFailure::Fatal("No display found.".to_string()))?;

                    let (sx, sy, sw, sh) = (mon.x, mon.y, mon.width as i32, mon.height as i32);
                    let (dw, dh) = compute_scaled_dimensions(sw, sh, max_w, max_h);
                    let dst = DibSurface::ensure(screen_dc, &mut self.out_dib, dw, dh)?;

                    let ok = if dw == sw && dh == sh {
                        BitBlt(dst.dc, 0, 0, dw, dh, screen_dc, sx, sy, SRCCOPY) != 0
                    } else {
                        let mode = if eff_fps >= 60 {
                            COLORONCOLOR
                        } else {
                            HALFTONE
                        };
                        SetStretchBltMode(dst.dc, mode);
                        StretchBlt(dst.dc, 0, 0, dw, dh, screen_dc, sx, sy, sw, sh, SRCCOPY) != 0
                    };
                    if !ok {
                        return Err(CaptureFailure::Transient);
                    }

                    if show_cursor {
                        draw_cursor_onto_dc(dst.dc, sx, sy, sw, sh, dw, dh);
                    }

                    let byte_len = (dw as usize) * (dh as usize) * 4;
                    out_bgra.clear();
                    out_bgra.extend_from_slice(std::slice::from_raw_parts(dst.bits, byte_len));
                    Ok((dw as u32, dh as u32))
                }
                CaptureTarget::Window { hwnd, title } => {
                    let h = (*hwnd) as HWND;
                    if h.is_null() || IsWindow(h) == 0 {
                        return Err(CaptureFailure::Fatal(format!(
                            "Shared window '{title}' was closed — screen sharing stopped."
                        )));
                    }
                    if IsIconic(h) != 0 {
                        // Window temporarily minimized: pause frame emission without leaking desktop
                        return Err(CaptureFailure::Transient);
                    }

                    let mut rect: RECT = std::mem::zeroed();
                    if GetWindowRect(h, &mut rect) == 0 {
                        return Err(CaptureFailure::Transient);
                    }
                    let sw = rect.right - rect.left;
                    let sh = rect.bottom - rect.top;
                    if sw < 16 || sh < 16 {
                        return Err(CaptureFailure::Transient);
                    }

                    let (dw, dh) = compute_scaled_dimensions(sw, sh, max_w, max_h);
                    if dw == sw && dh == sh {
                        let dst = DibSurface::ensure(screen_dc, &mut self.out_dib, dw, dh)?;
                        let mut ok = PrintWindow(h, dst.dc, PW_RENDERFULLCONTENT) != 0;
                        if !ok {
                            ok = BitBlt(
                                dst.dc, 0, 0, dw, dh, screen_dc, rect.left, rect.top, SRCCOPY,
                            ) != 0;
                        }
                        if !ok {
                            return Err(CaptureFailure::Transient);
                        }
                        if show_cursor {
                            draw_cursor_onto_dc(dst.dc, rect.left, rect.top, sw, sh, dw, dh);
                        }
                        let byte_len = (dw as usize) * (dh as usize) * 4;
                        out_bgra.clear();
                        out_bgra.extend_from_slice(std::slice::from_raw_parts(dst.bits, byte_len));
                        Ok((dw as u32, dh as u32))
                    } else {
                        let src_win = DibSurface::ensure(screen_dc, &mut self.win_src_dib, sw, sh)?;
                        let mut ok = PrintWindow(h, src_win.dc, PW_RENDERFULLCONTENT) != 0;
                        if !ok {
                            ok = BitBlt(
                                src_win.dc, 0, 0, sw, sh, screen_dc, rect.left, rect.top, SRCCOPY,
                            ) != 0;
                        }
                        if !ok {
                            return Err(CaptureFailure::Transient);
                        }
                        let src_dc = src_win.dc;
                        let dst = DibSurface::ensure(screen_dc, &mut self.out_dib, dw, dh)?;
                        let mode = if eff_fps >= 60 {
                            COLORONCOLOR
                        } else {
                            HALFTONE
                        };
                        SetStretchBltMode(dst.dc, mode);
                        if StretchBlt(dst.dc, 0, 0, dw, dh, src_dc, 0, 0, sw, sh, SRCCOPY) == 0 {
                            return Err(CaptureFailure::Transient);
                        }
                        if show_cursor {
                            draw_cursor_onto_dc(dst.dc, rect.left, rect.top, sw, sh, dw, dh);
                        }
                        let byte_len = (dw as usize) * (dh as usize) * 4;
                        out_bgra.clear();
                        out_bgra.extend_from_slice(std::slice::from_raw_parts(dst.bits, byte_len));
                        Ok((dw as u32, dh as u32))
                    }
                }
            }
        }
    }

    unsafe fn draw_cursor_onto_dc(
        dst_dc: HDC,
        src_x: i32,
        src_y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: i32,
        dst_h: i32,
    ) {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 || (ci.flags & CURSOR_SHOWING) == 0 || ci.hCursor.is_null() {
            return;
        }
        let mut hot = POINT { x: 0, y: 0 };
        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(ci.hCursor, &mut ii) != 0 {
            hot.x = ii.xHotspot as i32;
            hot.y = ii.yHotspot as i32;
            if !ii.hbmMask.is_null() {
                DeleteObject(ii.hbmMask);
            }
            if !ii.hbmColor.is_null() {
                DeleteObject(ii.hbmColor);
            }
        }
        let rel_x = ci.ptScreenPos.x - src_x - hot.x;
        let rel_y = ci.ptScreenPos.y - src_y - hot.y;
        if rel_x < -32 || rel_y < -32 || rel_x > src_w + 32 || rel_y > src_h + 32 {
            return;
        }
        let dx = ((rel_x as i64 * dst_w as i64) / src_w.max(1) as i64) as i32;
        let dy = ((rel_y as i64 * dst_h as i64) / src_h.max(1) as i64) as i32;
        let _ = DrawIconEx(
            dst_dc,
            dx,
            dy,
            ci.hCursor,
            0,
            0,
            0,
            std::ptr::null_mut(),
            DI_NORMAL,
        );
    }
}

#[cfg(windows)]
type PlatformCapturer = win_impl::WinCapturer;

#[cfg(windows)]
impl win_impl::WinCapturer {
    fn new() -> Self {
        Self::default()
    }

    fn capture_bgra(
        &mut self,
        target: &CaptureTarget,
        max_w: u32,
        max_h: u32,
        eff_fps: u32,
        show_cursor: bool,
        out_bgra: &mut Vec<u8>,
    ) -> Result<(u32, u32), CaptureFailure> {
        self.capture(target, max_w, max_h, eff_fps, show_cursor, out_bgra)
    }
}

#[cfg(not(windows))]
struct PlatformCapturer;

#[cfg(not(windows))]
impl PlatformCapturer {
    fn new() -> Self {
        Self
    }

    fn capture_bgra(
        &mut self,
        _target: &CaptureTarget,
        _max_w: u32,
        _max_h: u32,
        _eff_fps: u32,
        _show_cursor: bool,
        _out_bgra: &mut Vec<u8>,
    ) -> Result<(u32, u32), CaptureFailure> {
        let _ = compute_scaled_dimensions(1920, 1080, 1920, 1080);
        Err(CaptureFailure::Fatal(
            "Screen capture is currently supported on Windows (viewing incoming streams works on all desktop platforms).".to_string(),
        ))
    }
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        win_impl::enumerate_monitors()
    }
    #[cfg(not(windows))]
    {
        vec![MonitorInfo {
            index: 0,
            device_name: "DISPLAY1".to_string(),
            label: "Primary Display — 1920×1080 @ 60 Hz".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_primary: true,
        }]
    }
}

pub fn list_capturable_windows(exclude_hwnd: Option<usize>) -> Vec<WindowInfo> {
    #[cfg(windows)]
    {
        win_impl::enumerate_windows(exclude_hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = exclude_hwnd;
        Vec::new()
    }
}

pub fn primary_display_refresh_hz() -> u32 {
    #[cfg(windows)]
    {
        win_impl::primary_refresh_hz()
    }
    #[cfg(not(windows))]
    {
        60
    }
}

pub fn detect_target_refresh_hz(target: &CaptureTarget) -> u32 {
    #[cfg(windows)]
    {
        match target {
            CaptureTarget::Monitor { index } => win_impl::enumerate_monitors()
                .into_iter()
                .find(|m| m.index == *index)
                .map(|m| m.refresh_hz)
                .unwrap_or_else(win_impl::primary_refresh_hz),
            CaptureTarget::Window { hwnd, .. } => win_impl::hwnd_refresh_hz((*hwnd) as _),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = target;
        60
    }
}

// ============================================================================
// LOCAL PRIVACY-PRESERVING ZOOM & INTERNAL RESOLUTION ENHANCEMENT (ROI)
// ============================================================================

/// Returns normalized source UV rectangle `[u0, v0, u1, v1]` for zoom `>= 1.0`
/// and normalized pan offset `(pan_x, pan_y)` clamped strictly inside `[0, 1]`.
pub fn zoom_roi_uv(zoom: f32, pan_x: f32, pan_y: f32) -> (f32, f32, f32, f32) {
    let z = zoom.clamp(1.0, 4.0);
    let span = 1.0 / z;
    let half = span * 0.5;
    let cx = (0.5 + pan_x).clamp(half, 1.0 - half);
    let cy = (0.5 + pan_y).clamp(half, 1.0 - half);
    (cx - half, cy - half, cx + half, cy + half)
}

#[inline]
fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

#[inline]
fn sample_rgb_clamped(src: &[egui::Color32], sw: usize, sh: usize, x: i32, y: i32) -> [f32; 3] {
    let cx = x.clamp(0, sw.saturating_sub(1) as i32) as usize;
    let cy = y.clamp(0, sh.saturating_sub(1) as i32) as usize;
    let p = src[cy * sw + cx];
    [p.r() as f32, p.g() as f32, p.b() as f32]
}

/// Purely local, client-side super-crisp zoom enhancer operating strictly on decrypted pixels.
/// Combines **Catmull-Rom bicubic interpolation** with an **edge-aware adaptive unsharp mask**
/// (thresholded so flat regions stay clean while text, UI edges, and fine lines sharpen dramatically).
/// Zero data leaves the device — E2EE and privacy are preserved 100%.
pub fn enhance_zoom_roi(
    src: &egui::ColorImage,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    target_w: usize,
    target_h: usize,
    enhance: bool,
) -> egui::ColorImage {
    let sw = src.size[0].max(1);
    let sh = src.size[1].max(1);
    let z = zoom.clamp(1.0, 4.0);
    let (u0, v0, u1, v1) = zoom_roi_uv(z, pan_x, pan_y);

    // Cap internal enhancement buffer to 1600px wide for silky smooth 60fps interaction
    let scale_cap = (1600.0 / target_w.max(1) as f32)
        .min(960.0 / target_h.max(1) as f32)
        .min(1.0);
    let ow = ((target_w as f32 * scale_cap).round() as usize).clamp(32, 1600);
    let oh = ((target_h as f32 * scale_cap).round() as usize).clamp(32, 960);

    let mut upsampled = vec![[0.0f32; 3]; ow * oh];
    let src_px = &src.pixels;

    for oy in 0..oh {
        let v = v0 + (v1 - v0) * ((oy as f32 + 0.5) / oh as f32);
        let sy = v * sh as f32 - 0.5;
        let iy = sy.floor() as i32;
        let fy = sy - iy as f32;
        let wy = catmull_rom_weights(fy);

        let row_out = oy * ow;
        for ox in 0..ow {
            let u = u0 + (u1 - u0) * ((ox as f32 + 0.5) / ow as f32);
            let sx = u * sw as f32 - 0.5;
            let ix = sx.floor() as i32;
            let fx = sx - ix as f32;
            let wx = catmull_rom_weights(fx);

            let mut acc = [0.0f32; 3];
            for (ky, &kyw) in wy.iter().enumerate() {
                let py = iy + ky as i32 - 1;
                let mut row_acc = [0.0f32; 3];
                for (kx, &kxw) in wx.iter().enumerate() {
                    let s = sample_rgb_clamped(src_px, sw, sh, ix + kx as i32 - 1, py);
                    row_acc[0] += s[0] * kxw;
                    row_acc[1] += s[1] * kxw;
                    row_acc[2] += s[2] * kxw;
                }
                acc[0] += row_acc[0] * kyw;
                acc[1] += row_acc[1] * kyw;
                acc[2] += row_acc[2] * kyw;
            }
            upsampled[row_out + ox] = [
                acc[0].clamp(0.0, 255.0),
                acc[1].clamp(0.0, 255.0),
                acc[2].clamp(0.0, 255.0),
            ];
        }
    }

    let mut out_pixels = Vec::with_capacity(ow * oh);
    if !enhance {
        for p in upsampled {
            out_pixels.push(egui::Color32::from_rgb(p[0] as u8, p[1] as u8, p[2] as u8));
        }
        return egui::ColorImage {
            size: [ow, oh],
            pixels: out_pixels,
        };
    }

    // Adaptive edge-aware unsharp mask: stronger at higher zoom without amplifying flat noise
    let amount = (0.35 + (z - 1.0) * 0.28).clamp(0.35, 1.05);
    let threshold = 4.5_f32;

    for y in 0..oh {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(oh - 1);
        for x in 0..ow {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(ow - 1);
            let c = upsampled[y * ow + x];
            let n = upsampled[ym * ow + x];
            let s = upsampled[yp * ow + x];
            let w = upsampled[y * ow + xm];
            let e = upsampled[y * ow + xp];

            let mut rgb = [0u8; 3];
            for ch in 0..3 {
                let blur = (n[ch] + s[ch] + w[ch] + e[ch] + c[ch] * 2.0) * (1.0 / 6.0);
                let diff = c[ch] - blur;
                let enhanced = if diff.abs() > threshold {
                    c[ch] + diff * amount
                } else {
                    c[ch]
                };
                rgb[ch] = enhanced.clamp(0.0, 255.0) as u8;
            }
            out_pixels.push(egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
        }
    }

    egui::ColorImage {
        size: [ow, oh],
        pixels: out_pixels,
    }
}

/// Caches the last locally enhanced zoom crop so static frames cost zero CPU to re-render.
#[derive(Default)]
pub struct ZoomRoiCache {
    last_key: Option<(u32, i32, i32, i32, usize, usize, bool)>,
    pub texture: Option<egui::TextureHandle>,
}

impl ZoomRoiCache {
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_update(
        &mut self,
        ctx: &egui::Context,
        tex_name: &str,
        frame: &DecodedStreamFrame,
        zoom: f32,
        pan_x: f32,
        pan_y: f32,
        target_w: usize,
        target_h: usize,
        enhance: bool,
    ) -> &egui::TextureHandle {
        let q_zoom = (zoom.clamp(1.0, 4.0) * 100.0).round() as i32;
        let q_px = (pan_x * 500.0).round() as i32;
        let q_py = (pan_y * 500.0).round() as i32;
        let q_w = ((target_w / 16).max(8)) * 16;
        let q_h = ((target_h / 16).max(8)) * 16;
        let key = (frame.frame_id, q_zoom, q_px, q_py, q_w, q_h, enhance);

        if self.last_key != Some(key) || self.texture.is_none() {
            let img = enhance_zoom_roi(&frame.image, zoom, pan_x, pan_y, q_w, q_h, enhance);
            let tex = ctx.load_texture(tex_name, img, egui::TextureOptions::LINEAR);
            self.texture = Some(tex);
            self.last_key = Some(key);
        }
        self.texture.as_ref().unwrap()
    }

    pub fn clear(&mut self) {
        self.last_key = None;
        self.texture = None;
    }
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_reassemble_out_of_order_across_interleaved_1440p_frames() {
        let frame2: Vec<u8> = (0..6000u32).map(|i| (i & 0xff) as u8).collect();
        let frame3: Vec<u8> = (0..4500u32).map(|i| ((i * 7) & 0xff) as u8).collect();

        let mut chunks2 = split_frame(2, 2560, 1440, 120, FLAG_CUSTOM_WINDOW, 68, &frame2);
        let mut chunks3 = split_frame(3, 2560, 1440, 120, FLAG_CUSTOM_WINDOW, 68, &frame3);
        chunks2.reverse();

        let mut asm = MultiSlotAssembler::default();
        // Push first chunk of frame 3 BEFORE frame 2 finishes arriving!
        assert!(asm.push(&chunks3.remove(0)).is_none());

        // Frame 2 should still complete cleanly without being wiped by frame 3's early chunk
        let got2 = chunks2.iter().filter_map(|c| asm.push(c)).next().unwrap();
        match got2 {
            DecodedVideoPacket::FrameComplete { meta, jpeg } => {
                assert_eq!(meta.frame_id, 2);
                assert_eq!(meta.width, 2560);
                assert_eq!(meta.height, 1440);
                assert_eq!(meta.fps_hint, 120);
                assert_eq!(jpeg, frame2);
            }
            _ => panic!("expected completed frame 2"),
        }

        // Now frame 3 completes too!
        let got3 = chunks3.iter().filter_map(|c| asm.push(c)).next().unwrap();
        match got3 {
            DecodedVideoPacket::FrameComplete { meta, jpeg } => {
                assert_eq!(meta.frame_id, 3);
                assert_eq!(jpeg, frame3);
            }
            _ => panic!("expected completed frame 3"),
        }

        // Duplicate & stale frames are ignored
        assert!(chunks2.iter().all(|c| asm.push(c).is_none()));
        assert!(split_frame(1, 1920, 1080, 60, 0, 70, &frame2)
            .iter()
            .all(|c| asm.push(c).is_none()));
    }

    #[test]
    fn stop_and_feedback_control_packets_roundtrip() {
        let mut asm = MultiSlotAssembler::default();
        let stop = build_stop_notice();
        assert_eq!(asm.push(&stop), Some(DecodedVideoPacket::StopNotice));

        let fb = build_feedback_packet(120, 1, 1198, 1850);
        assert_eq!(
            asm.push(&fb),
            Some(DecodedVideoPacket::ReceiverFeedback {
                completed_delta: 120,
                dropped_delta: 1,
                rx_fps_x10: 1198,
                rx_kbps_div10: 1850,
            })
        );
    }

    #[test]
    fn oversized_and_malformed_input_is_rejected() {
        assert!(split_frame(
            1,
            2560,
            1440,
            60,
            0,
            70,
            &vec![0; CHUNK_PAYLOAD * MAX_CHUNKS + 1]
        )
        .is_empty());
        let mut asm = MultiSlotAssembler::default();
        assert!(asm.push(&[1, 0, 0, 0, 0, 0, 255, 255, 9]).is_none());
        assert!(asm.push(&[1, 2, 3]).is_none());
    }

    #[test]
    fn eligibility_120fps_enforces_display_network_and_loss_rules() {
        let share = ScreenShare::default();
        share.active_source_hz.store(144, Ordering::Relaxed);
        share
            .encode_ms_bits
            .store(6.5f32.to_bits(), Ordering::Relaxed);
        share.update_network_metrics(12.0, 0.0);

        let r_ok = share.evaluate_120fps_eligibility();
        if r_ok.cpu_threads >= 6 {
            assert!(r_ok.eligible);
        }

        // High ping (85 ms) must lock 120 FPS
        share.update_network_metrics(85.0, 0.0);
        assert!(!share.evaluate_120fps_eligibility().eligible);

        // 60 Hz display must lock 120 FPS even on 2 ms LAN
        share.active_source_hz.store(60, Ordering::Relaxed);
        share.update_network_metrics(2.0, 0.0);
        assert!(!share.evaluate_120fps_eligibility().eligible);
    }

    #[test]
    fn zoom_roi_and_local_enhancement_sharpen_edges_without_panning_oob() {
        let (u0, v0, u1, v1) = zoom_roi_uv(2.0, 9.0, -9.0);
        assert!(u0 >= 0.0 && u1 <= 1.0 && v0 >= 0.0 && v1 <= 1.0);
        assert!((u1 - u0 - 0.5).abs() < 1e-4);
        assert!((v1 - v0 - 0.5).abs() < 1e-4);

        // Synthetic checkerboard image
        let w = 64;
        let h = 64;
        let mut pixels = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let c = if (x / 8 + y / 8) % 2 == 0 { 220 } else { 30 };
                pixels.push(egui::Color32::from_rgb(c, c, c));
            }
        }
        let img = egui::ColorImage {
            size: [w, h],
            pixels,
        };
        let plain = enhance_zoom_roi(&img, 2.5, 0.0, 0.0, 128, 128, false);
        let sharp = enhance_zoom_roi(&img, 2.5, 0.0, 0.0, 128, 128, true);
        assert_eq!(plain.size, [128, 128]);
        assert_eq!(sharp.size, [128, 128]);

        // Enhanced output must increase local edge contrast compared to unsharpened bicubic
        let edge_diff = |im: &egui::ColorImage| -> u32 {
            let mut sum = 0u32;
            for y in 0..im.size[1] {
                for x in 1..im.size[0] {
                    let a = im.pixels[y * im.size[0] + x - 1].r() as i32;
                    let b = im.pixels[y * im.size[0] + x].r() as i32;
                    sum += (a - b).unsigned_abs();
                }
            }
            sum
        };
        assert!(edge_diff(&sharp) >= edge_diff(&plain));
    }
}
