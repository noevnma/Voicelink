//! High-clarity, end-to-end encrypted camera streaming with 100% local background blur
//! and custom backgrounds (zero cloud, zero compression muddiness).
//!
//! - Captures up to 1080p Full HD directly via Windows Media Foundation (`IMFSourceReader`)
//!   with hardware-accelerated YUY2/NV12/MJPG -> RGB32 conversion.
//! - Encodes at crisp high-quality JPEG (`q = 86..92`) with optional adaptive sharpness so
//!   cameras stay sharp and clear instead of soft/blurry.
//! - Runs all background blur, studio gradients, custom image backgrounds, and empty-room
//!   calibration strictly on-device on local pixels before encryption.

use crate::config::{CameraBgMode, CameraResPreset};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Safe below Tailscale / IPv6 1280-byte MTU (`13B hdr + 16B chunk hdr + 1160B data + 16B tag = 1205B`).
pub const CAM_CHUNK_PAYLOAD: usize = 1160;
pub const CAM_MAX_CHUNKS: usize = 720; // ~835 KB ceiling — crisp 1080p q=88–92 webcam frames!
pub const CAM_CHUNK_HEADER_LEN: usize = 16;

const CAM_CTRL_STOP: u32 = 0;

const CAM_FLAG_MIRRORED: u8 = 1 << 0;
const CAM_FLAG_BG_EFFECT: u8 = 1 << 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDeviceInfo {
    pub index: usize,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct CameraSettings {
    pub device_index: usize,
    pub resolution: CameraResPreset,
    pub fps: u32,
    pub sharpness: f32,
    pub mirror_self: bool,
    pub bg_mode: CameraBgMode,
    pub blur_strength: f32,
    pub bg_image_path: Option<String>,
}

impl Default for CameraSettings {
    fn default() -> Self {
        Self {
            device_index: 0,
            resolution: CameraResPreset::Res1080p,
            fps: 30,
            sharpness: 0.38,
            mirror_self: true,
            bg_mode: CameraBgMode::None,
            blur_strength: 0.65,
            bg_image_path: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CamChunkMeta {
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
pub enum DecodedCamPacket {
    FrameComplete { meta: CamChunkMeta, jpeg: Vec<u8> },
    StopNotice,
}

pub fn build_cam_stop_notice() -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&CAM_CTRL_STOP.to_le_bytes());
    out[4..8].copy_from_slice(b"CSTP");
    out
}

#[allow(clippy::too_many_arguments)]
pub fn split_cam_frame(
    frame_id: u32,
    width: u32,
    height: u32,
    fps_hint: u8,
    flags: u8,
    quality: u8,
    jpeg: &[u8],
) -> Vec<Vec<u8>> {
    if frame_id == CAM_CTRL_STOP || jpeg.is_empty() {
        return Vec::new();
    }
    let count = jpeg.len().div_ceil(CAM_CHUNK_PAYLOAD);
    if count == 0 || count > CAM_MAX_CHUNKS {
        return Vec::new();
    }
    let w16 = width.min(u16::MAX as u32) as u16;
    let h16 = height.min(u16::MAX as u32) as u16;

    jpeg.chunks(CAM_CHUNK_PAYLOAD)
        .enumerate()
        .map(|(i, c)| {
            let mut pkt = Vec::with_capacity(CAM_CHUNK_HEADER_LEN + c.len());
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
struct CamFrameSlot {
    id: u32,
    meta: Option<CamChunkMeta>,
    parts: Vec<Vec<u8>>,
    have: usize,
    total_bytes: usize,
}

impl CamFrameSlot {
    fn reset(&mut self, meta: CamChunkMeta) {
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

#[derive(Default)]
struct MultiSlotCamAssembler {
    slots: [CamFrameSlot; 3],
    highest_completed: u32,
}

impl MultiSlotCamAssembler {
    fn push(&mut self, p: &[u8]) -> Option<DecodedCamPacket> {
        if p.len() < 8 {
            return None;
        }
        let id = u32::from_le_bytes(p[0..4].try_into().ok()?);
        if id == CAM_CTRL_STOP {
            if &p[4..8] == b"CSTP" {
                for s in &mut self.slots {
                    s.clear();
                }
                return Some(DecodedCamPacket::StopNotice);
            }
            return None;
        }
        if p.len() <= CAM_CHUNK_HEADER_LEN || p.len() > CAM_CHUNK_HEADER_LEN + CAM_CHUNK_PAYLOAD {
            return None;
        }
        let index = u16::from_le_bytes(p[4..6].try_into().ok()?);
        let count = u16::from_le_bytes(p[6..8].try_into().ok()?);
        if count == 0
            || count as usize > CAM_MAX_CHUNKS
            || index >= count
            || id <= self.highest_completed
        {
            return None;
        }
        let meta = CamChunkMeta {
            frame_id: id,
            index,
            count,
            width: u16::from_le_bytes(p[8..10].try_into().ok()?),
            height: u16::from_le_bytes(p[10..12].try_into().ok()?),
            fps_hint: p[12],
            flags: p[13],
            quality: p[14],
        };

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
            self.slots[oldest_pos].reset(meta);
            oldest_pos
        };

        let slot = &mut self.slots[slot_idx];
        let idx = index as usize;
        if slot.parts[idx].is_empty() {
            let slice = &p[CAM_CHUNK_HEADER_LEN..];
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
        for s in &mut self.slots {
            if s.id != 0 && s.id < id {
                s.clear();
            }
        }
        self.highest_completed = id;
        Some(DecodedCamPacket::FrameComplete {
            meta: out_meta,
            jpeg: assembled,
        })
    }
}

// ============================================================================
// SHARED CAMERA CONTROLLER (BROADCAST + PRIVATE LOCAL PREVIEW)
// ============================================================================

#[derive(Clone)]
pub struct DecodedCamFrame {
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps_hint: u8,
    pub bg_effect_active: bool,
    pub image: Arc<egui::ColorImage>,
    pub received_at: Instant,
}

pub struct OutgoingCamFrame {
    pub width: u32,
    pub height: u32,
    pub fps_hint: u8,
    pub flags: u8,
    pub quality: u8,
    pub jpeg: Vec<u8>,
}

struct CamDecodeJob {
    meta: CamChunkMeta,
    jpeg: Vec<u8>,
}

pub struct CameraShare {
    broadcasting: AtomicBool,
    preview_running: AtomicBool,
    in_call: AtomicBool,
    generation: AtomicU64,
    calibrate_requested: AtomicBool,
    clear_bg_ref_requested: AtomicBool,
    has_bg_reference: AtomicBool,
    send_stop_burst: AtomicU32,

    settings: Mutex<CameraSettings>,
    outgoing: Mutex<Option<OutgoingCamFrame>>,
    local_frame: Mutex<Option<DecodedCamFrame>>,
    peer_frame: Mutex<Option<DecodedCamFrame>>,
    assembler: Mutex<MultiSlotCamAssembler>,
    decode_tx: Mutex<Option<SyncSender<CamDecodeJob>>>,
    repaint_ctx: Mutex<Option<egui::Context>>,
    error: Mutex<Option<String>>,

    measured_tx_fps_bits: AtomicU32,
    tx_bitrate_kbps_bits: AtomicU32,
    rx_fps_bits: AtomicU32,
    rx_bitrate_kbps_bits: AtomicU32,
    rx_bytes_window: AtomicU64,
    last_rx_rate_at: Mutex<Option<Instant>>,
}

impl Default for CameraShare {
    fn default() -> Self {
        Self {
            broadcasting: AtomicBool::new(false),
            preview_running: AtomicBool::new(false),
            in_call: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            calibrate_requested: AtomicBool::new(false),
            clear_bg_ref_requested: AtomicBool::new(false),
            has_bg_reference: AtomicBool::new(false),
            send_stop_burst: AtomicU32::new(0),
            settings: Mutex::new(CameraSettings::default()),
            outgoing: Mutex::new(None),
            local_frame: Mutex::new(None),
            peer_frame: Mutex::new(None),
            assembler: Mutex::new(MultiSlotCamAssembler::default()),
            decode_tx: Mutex::new(None),
            repaint_ctx: Mutex::new(None),
            error: Mutex::new(None),
            measured_tx_fps_bits: AtomicU32::new(0.0f32.to_bits()),
            tx_bitrate_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_fps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_bitrate_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            rx_bytes_window: AtomicU64::new(0),
            last_rx_rate_at: Mutex::new(None),
        }
    }
}

impl CameraShare {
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

    pub fn set_in_call(self: &Arc<Self>, on: bool) {
        self.in_call.store(on, Ordering::SeqCst);
        self.broadcasting.store(false, Ordering::SeqCst);
        self.preview_running.store(false, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.send_stop_burst.store(0, Ordering::Relaxed);
        self.measured_tx_fps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.tx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.rx_bytes_window.store(0, Ordering::Relaxed);

        if let Ok(mut out) = self.outgoing.lock() {
            *out = None;
        }
        if let Ok(mut lf) = self.local_frame.lock() {
            *lf = None;
        }
        if let Ok(mut pf) = self.peer_frame.lock() {
            *pf = None;
        }
        if let Ok(mut asm) = self.assembler.lock() {
            *asm = MultiSlotCamAssembler::default();
        }
        if let Ok(mut err) = self.error.lock() {
            *err = None;
        }
        if let Ok(mut t) = self.last_rx_rate_at.lock() {
            *t = if on { Some(Instant::now()) } else { None };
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
        let (tx, rx) = mpsc::sync_channel::<CamDecodeJob>(2);
        *guard = Some(tx);
        drop(guard);

        let me = Arc::clone(self);
        thread::spawn(move || {
            let mut win_start = Instant::now();
            let mut count = 0u32;
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                if !me.in_call.load(Ordering::Relaxed) {
                    break;
                }
                let Some(color_img) = decode_cam_jpeg(&job.jpeg) else {
                    continue;
                };
                let w = color_img.size[0] as u32;
                let h = color_img.size[1] as u32;
                count += 1;
                let dt = win_start.elapsed().as_secs_f32();
                if dt >= 0.45 {
                    me.rx_fps_bits
                        .store((count as f32 / dt).to_bits(), Ordering::Relaxed);
                    count = 0;
                    win_start = Instant::now();
                }

                let frame = DecodedCamFrame {
                    frame_id: job.meta.frame_id,
                    width: w,
                    height: h,
                    fps_hint: job.meta.fps_hint,
                    bg_effect_active: (job.meta.flags & CAM_FLAG_BG_EFFECT) != 0,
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

    pub fn is_broadcasting(&self) -> bool {
        self.broadcasting.load(Ordering::SeqCst)
    }

    pub fn is_capturing(&self) -> bool {
        self.is_broadcasting() || self.preview_running.load(Ordering::SeqCst)
    }

    pub fn has_bg_reference(&self) -> bool {
        self.has_bg_reference.load(Ordering::Relaxed)
    }

    pub fn request_calibrate_background(&self) {
        self.calibrate_requested.store(true, Ordering::SeqCst);
    }

    pub fn clear_background_reference(&self) {
        self.clear_bg_ref_requested.store(true, Ordering::SeqCst);
        self.has_bg_reference.store(false, Ordering::SeqCst);
    }

    pub fn settings(&self) -> CameraSettings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn update_settings(&self, next: CameraSettings) {
        if let Ok(mut s) = self.settings.lock() {
            *s = next;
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

    /// Start private local preview (does NOT transmit to peer until `start_broadcast` is called).
    pub fn start_preview(self: &Arc<Self>, settings: CameraSettings) {
        self.update_settings(settings);
        self.clear_error();
        if self.is_capturing() {
            self.preview_running.store(true, Ordering::SeqCst);
            return;
        }
        self.preview_running.store(true, Ordering::SeqCst);
        let me = Arc::clone(self);
        let mine = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || run_camera_worker(me, mine));
    }

    pub fn stop_preview_if_not_broadcasting(&self) {
        self.preview_running.store(false, Ordering::SeqCst);
        if !self.is_broadcasting() {
            self.generation.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut lf) = self.local_frame.lock() {
                *lf = None;
            }
            self.request_ui_repaint();
        }
    }

    pub fn start_broadcast(self: &Arc<Self>, settings: CameraSettings) {
        if !self.in_call.load(Ordering::SeqCst) {
            return;
        }
        self.update_settings(settings);
        self.clear_error();
        self.send_stop_burst.store(0, Ordering::Relaxed);
        let was_capturing = self.is_capturing();
        self.broadcasting.store(true, Ordering::SeqCst);
        if !was_capturing {
            let me = Arc::clone(self);
            let mine = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            thread::spawn(move || run_camera_worker(me, mine));
        }
        self.request_ui_repaint();
    }

    pub fn stop_broadcast(&self) {
        if self.broadcasting.swap(false, Ordering::SeqCst) {
            self.send_stop_burst.store(3, Ordering::Relaxed);
        }
        if let Ok(mut out) = self.outgoing.lock() {
            *out = None;
        }
        if !self.preview_running.load(Ordering::SeqCst) {
            self.generation.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut lf) = self.local_frame.lock() {
                *lf = None;
            }
        }
        self.measured_tx_fps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.tx_bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.request_ui_repaint();
    }

    pub fn take_stop_packet(&self) -> Option<[u8; 8]> {
        let cur = self.send_stop_burst.load(Ordering::Relaxed);
        if cur > 0 {
            self.send_stop_burst.fetch_sub(1, Ordering::Relaxed);
            Some(build_cam_stop_notice())
        } else {
            None
        }
    }

    pub fn take_outgoing(&self) -> Option<OutgoingCamFrame> {
        self.outgoing
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .filter(|_| self.is_broadcasting())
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

    pub fn receive(&self, payload: &[u8]) {
        self.rx_bytes_window
            .fetch_add(payload.len() as u64 + 29, Ordering::Relaxed);
        if let Ok(mut last_g) = self.last_rx_rate_at.lock() {
            if let Some(last) = *last_g {
                let dt = last.elapsed().as_secs_f32();
                if dt >= 0.45 {
                    let bytes = self.rx_bytes_window.swap(0, Ordering::Relaxed);
                    let kbps = (bytes as f32 * 8.0) / (dt * 1000.0);
                    self.rx_bitrate_kbps_bits
                        .store(kbps.to_bits(), Ordering::Relaxed);
                    *last_g = Some(Instant::now());
                }
            } else {
                *last_g = Some(Instant::now());
            }
        }

        let pkt = {
            let Ok(mut asm) = self.assembler.lock() else {
                return;
            };
            asm.push(payload)
        };
        match pkt {
            Some(DecodedCamPacket::FrameComplete { meta, jpeg }) => {
                if let Ok(guard) = self.decode_tx.lock() {
                    if let Some(ref tx) = *guard {
                        let _ = tx.try_send(CamDecodeJob { meta, jpeg });
                    }
                }
            }
            Some(DecodedCamPacket::StopNotice) => {
                if let Ok(mut pf) = self.peer_frame.lock() {
                    *pf = None;
                }
                self.rx_fps_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                self.rx_bitrate_kbps_bits
                    .store(0.0f32.to_bits(), Ordering::Relaxed);
                self.request_ui_repaint();
            }
            None => {}
        }
    }

    pub fn latest_peer_frame(&self) -> Option<DecodedCamFrame> {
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

    pub fn latest_local_frame(&self) -> Option<DecodedCamFrame> {
        if !self.is_capturing() {
            return None;
        }
        self.local_frame.lock().ok().and_then(|g| g.clone())
    }
}

// ============================================================================
// CAMERA CAPTURE, CLARITY SHARPENING & LOCAL BACKGROUND EFFECTS PIPELINE
// ============================================================================

fn run_camera_worker(cam: Arc<CameraShare>, generation: u64) {
    let initial = cam.settings();
    let mut capturer = match PlatformCamera::open(initial.device_index, initial.resolution) {
        Ok(c) => c,
        Err(msg) => {
            cam.broadcasting.store(false, Ordering::SeqCst);
            cam.preview_running.store(false, Ordering::SeqCst);
            if let Ok(mut e) = cam.error.lock() {
                *e = Some(msg);
            }
            cam.request_ui_repaint();
            return;
        }
    };

    let mut active_dev = initial.device_index;
    let mut active_res = initial.resolution;
    let mut bg_proc = BgProcessor::default();
    let mut rgb_raw: Vec<u8> = Vec::new();
    let mut rgb_proc: Vec<u8> = Vec::new();
    let mut jpeg_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut seq: u32 = 0;
    let mut fps_start = Instant::now();
    let mut fps_count = 0u32;

    while cam.is_capturing() && cam.generation.load(Ordering::SeqCst) == generation {
        let cfg = cam.settings();
        if cfg.device_index != active_dev || cfg.resolution != active_res {
            match PlatformCamera::open(cfg.device_index, cfg.resolution) {
                Ok(c) => {
                    capturer = c;
                    active_dev = cfg.device_index;
                    active_res = cfg.resolution;
                    bg_proc.clear_reference();
                    cam.has_bg_reference.store(false, Ordering::Relaxed);
                }
                Err(msg) => {
                    if let Ok(mut e) = cam.error.lock() {
                        *e = Some(msg);
                    }
                    cam.broadcasting.store(false, Ordering::SeqCst);
                    cam.preview_running.store(false, Ordering::SeqCst);
                    cam.request_ui_repaint();
                    break;
                }
            }
        }

        if cam.clear_bg_ref_requested.swap(false, Ordering::SeqCst) {
            bg_proc.clear_reference();
            cam.has_bg_reference.store(false, Ordering::SeqCst);
        }

        let began = Instant::now();
        let target_fps = cfg.fps.clamp(15, 60);
        let interval = Duration::from_nanos(1_000_000_000 / target_fps as u64);

        let (w, h) = match capturer.read_rgb(&mut rgb_raw) {
            Ok(dims) => dims,
            Err(CamReadErr::Transient) => {
                thread::sleep(Duration::from_millis(8));
                continue;
            }
            Err(CamReadErr::Fatal(msg)) => {
                cam.broadcasting.store(false, Ordering::SeqCst);
                cam.preview_running.store(false, Ordering::SeqCst);
                if let Ok(mut e) = cam.error.lock() {
                    *e = Some(msg);
                }
                cam.send_stop_burst.store(3, Ordering::Relaxed);
                cam.request_ui_repaint();
                break;
            }
        };

        let uw = w as usize;
        let uh = h as usize;
        if rgb_raw.len() < uw * uh * 3 {
            continue;
        }

        if cam.calibrate_requested.swap(false, Ordering::SeqCst) {
            bg_proc.capture_reference(&rgb_raw, uw, uh);
            cam.has_bg_reference.store(true, Ordering::SeqCst);
        }

        rgb_proc.resize(uw * uh * 3, 0);
        rgb_proc.copy_from_slice(&rgb_raw[..uw * uh * 3]);

        // 1. Apply 100% local background blur or custom studio/image background
        let bg_active = cfg.bg_mode != CameraBgMode::None;
        if bg_active {
            bg_proc.apply_effect(
                &mut rgb_proc,
                uw,
                uh,
                cfg.bg_mode,
                cfg.blur_strength,
                cfg.bg_image_path.as_deref(),
            );
        }

        // 2. Apply subtle edge-aware anti-blur sharpness so cameras stay razor crisp!
        if cfg.sharpness > 0.02 {
            apply_adaptive_sharpness(&mut rgb_proc, uw, uh, cfg.sharpness.clamp(0.0, 1.0));
        }

        seq = seq.wrapping_add(1).max(1);
        fps_count += 1;
        let dt = fps_start.elapsed().as_secs_f32();
        if dt >= 0.45 {
            cam.measured_tx_fps_bits
                .store((fps_count as f32 / dt).to_bits(), Ordering::Relaxed);
            fps_count = 0;
            fps_start = Instant::now();
        }

        // 3. Build local UI preview (optionally horizontally mirrored for natural self-view)
        let preview_img = build_preview_color_image(&rgb_proc, uw, uh, 960, cfg.mirror_self);
        if let Ok(mut lf) = cam.local_frame.lock() {
            *lf = Some(DecodedCamFrame {
                frame_id: seq,
                width: w,
                height: h,
                fps_hint: target_fps as u8,
                bg_effect_active: bg_active,
                image: Arc::new(preview_img),
                received_at: Instant::now(),
            });
        }

        // 4. High-clarity JPEG encode (unmirrored so friend sees true orientation & readable text!)
        if cam.is_broadcasting() {
            let mut q: u8 = if w >= 1900 { 88 } else { 91 };
            let mut ok = false;
            for _ in 0..4 {
                jpeg_buf.clear();
                if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, q)
                    .encode(&rgb_proc, w, h, image::ExtendedColorType::Rgb8)
                    .is_err()
                {
                    break;
                }
                if jpeg_buf.len() <= CAM_CHUNK_PAYLOAD * CAM_MAX_CHUNKS || q <= 62 {
                    ok = jpeg_buf.len() <= CAM_CHUNK_PAYLOAD * CAM_MAX_CHUNKS;
                    break;
                }
                q = q.saturating_sub(8).max(62);
            }

            if ok {
                let mut flags = 0u8;
                if bg_active {
                    flags |= CAM_FLAG_BG_EFFECT;
                }
                if cfg.mirror_self {
                    flags |= CAM_FLAG_MIRRORED;
                }
                if let Ok(mut out) = cam.outgoing.lock() {
                    *out = Some(OutgoingCamFrame {
                        width: w,
                        height: h,
                        fps_hint: target_fps as u8,
                        flags,
                        quality: q,
                        jpeg: jpeg_buf.clone(),
                    });
                }
            }
        }

        cam.request_ui_repaint();
        thread::sleep(interval.saturating_sub(began.elapsed()));
    }
}

#[allow(dead_code)]
enum CamReadErr {
    Transient,
    Fatal(String),
}

// ============================================================================
// ANTI-BLUR SHARPNESS & 100% LOCAL BACKGROUND BLUR / CUSTOM BACKGROUND ENGINE
// ============================================================================

/// Fast thresholded unsharp mask so webcams stay sharp without amplifying sensor grain.
fn apply_adaptive_sharpness(rgb: &mut [u8], w: usize, h: usize, strength: f32) {
    if w < 3 || h < 3 {
        return;
    }
    let amount = (strength * 1.15).clamp(0.0, 1.15);
    let threshold = 5.0_f32;
    let src = rgb.to_vec();

    for y in 1..h - 1 {
        let row = y * w * 3;
        let up = (y - 1) * w * 3;
        let dn = (y + 1) * w * 3;
        for x in 1..w - 1 {
            let idx = row + x * 3;
            let l = idx - 3;
            let r = idx + 3;
            for ch in 0..3 {
                let c = src[idx + ch] as f32;
                let blur = (src[up + x * 3 + ch] as f32
                    + src[dn + x * 3 + ch] as f32
                    + src[l + ch] as f32
                    + src[r + ch] as f32
                    + c * 2.0)
                    * (1.0 / 6.0);
                let diff = c - blur;
                if diff.abs() > threshold {
                    rgb[idx + ch] = (c + diff * amount).clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

#[derive(Default)]
struct BgProcessor {
    // Low-res (quarter scale) cached empty-room reference for crisp background removal
    ref_w: usize,
    ref_h: usize,
    ref_ycbcr: Vec<[f32; 3]>,
    // Temporally smoothed foreground alpha mask `[0.0..=1.0]`
    mask_w: usize,
    mask_h: usize,
    mask_initialized: bool,
    mask: Vec<f32>,
    mask_tmp: Vec<f32>,
    // Reusable quarter-res blur buffers
    small_rgb: Vec<[f32; 3]>,
    blur_tmp: Vec<[f32; 3]>,
    // Cached custom/studio background resized to exact camera `(w, h)`
    cached_bg_key: Option<(CameraBgMode, Option<String>, usize, usize)>,
    cached_bg_rgb: Vec<u8>,
}

#[inline]
fn rgb_to_ycbcr(r: f32, g: f32, b: f32) -> [f32; 3] {
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    let cb = 128.0 - 0.168736 * r - 0.331264 * g + 0.5 * b;
    let cr = 128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b;
    [y, cb, cr]
}

impl BgProcessor {
    fn clear_reference(&mut self) {
        self.ref_ycbcr.clear();
        self.ref_w = 0;
        self.ref_h = 0;
        self.mask_initialized = false;
    }

    fn capture_reference(&mut self, rgb: &[u8], w: usize, h: usize) {
        let mw = (w / 6).clamp(32, 192);
        let mh = (h / 6).clamp(24, 108);
        self.ref_w = mw;
        self.ref_h = mh;
        self.mask_initialized = false;
        self.ref_ycbcr.resize(mw * mh, [0.0; 3]);
        for my in 0..mh {
            let sy = (my * h) / mh;
            for mx in 0..mw {
                let sx = (mx * w) / mw;
                let idx = (sy * w + sx) * 3;
                self.ref_ycbcr[my * mw + mx] =
                    rgb_to_ycbcr(rgb[idx] as f32, rgb[idx + 1] as f32, rgb[idx + 2] as f32);
            }
        }
    }

    fn ensure_background_buffer(
        &mut self,
        mode: CameraBgMode,
        custom_path: Option<&str>,
        w: usize,
        h: usize,
    ) {
        let key = (mode, custom_path.map(str::to_owned), w, h);
        if self.cached_bg_key.as_ref() == Some(&key) && self.cached_bg_rgb.len() == w * h * 3 {
            return;
        }
        self.cached_bg_rgb = match mode {
            CameraBgMode::CustomImage => custom_path
                .and_then(|p| load_custom_background_rgb(p, w, h))
                .unwrap_or_else(|| generate_studio_background(CameraBgMode::StudioOled, w, h)),
            other => generate_studio_background(other, w, h),
        };
        self.cached_bg_key = Some(key);
    }

    fn compute_foreground_mask(&mut self, rgb: &[u8], w: usize, h: usize) {
        let mw = (w / 6).clamp(32, 192);
        let mh = (h / 6).clamp(24, 108);
        if self.mask_w != mw || self.mask_h != mh || self.mask.len() != mw * mh {
            self.mask_w = mw;
            self.mask_h = mh;
            self.mask_initialized = false;
            self.mask = vec![0.0; mw * mh];
            self.mask_tmp = vec![0.0; mw * mh];
        }

        let have_ref = self.ref_w == mw && self.ref_h == mh && self.ref_ycbcr.len() == mw * mh;

        for my in 0..mh {
            let sy = (my * h) / mh;
            let ny = (my as f32 + 0.5) / mh as f32;
            for mx in 0..mw {
                let sx = (mx * w) / mw;
                let nx = (mx as f32 + 0.5) / mw as f32;
                let idx = (sy * w + sx) * 3;
                let ycc = rgb_to_ycbcr(rgb[idx] as f32, rgb[idx + 1] as f32, rgb[idx + 2] as f32);

                let raw_fg = if have_ref {
                    // Calibrated empty-room chroma/luma matting with shadow suppression
                    let bg = self.ref_ycbcr[my * mw + mx];
                    let dy = (ycc[0] - bg[0]).abs();
                    let dcb = ycc[1] - bg[1];
                    let dcr = ycc[2] - bg[2];
                    let chroma_dist = (dcb * dcb + dcr * dcr).sqrt();
                    let score = chroma_dist * 2.1 + dy * 0.55;
                    smoothstep(18.0, 42.0, score)
                } else {
                    // Zero-setup smart portrait silhouette + YCbCr skin boost
                    let head_dx = (nx - 0.50) / 0.21;
                    let head_dy = (ny - 0.38) / 0.29;
                    let head_d = (head_dx * head_dx + head_dy * head_dy).sqrt();

                    let torso_dx = (nx - 0.50) / 0.39;
                    let torso_dy = (ny - 0.90) / 0.44;
                    let torso_d = (torso_dx * torso_dx + torso_dy * torso_dy).sqrt();

                    let base = (1.0 - smoothstep(0.76, 1.08, head_d))
                        .max(1.0 - smoothstep(0.78, 1.06, torso_d));

                    // Boost confidence for natural human skin tones inside portrait envelope
                    let skin = (77.0..=127.0).contains(&ycc[1])
                        && (133.0..=175.0).contains(&ycc[2])
                        && ycc[0] > 42.0;
                    if skin && head_d < 1.38 {
                        base.max(0.95)
                    } else {
                        base
                    }
                };

                // Temporal EMA smoothing keeps hair/shoulder matte rock steady with zero flicker
                // (First frame snaps immediately so the subject is never ghosted/transparent!)
                let mi = my * mw + mx;
                if !self.mask_initialized {
                    self.mask[mi] = raw_fg;
                } else {
                    let alpha = if have_ref { 0.48 } else { 0.32 };
                    self.mask[mi] = self.mask[mi] * (1.0 - alpha) + raw_fg * alpha;
                }
            }
        }
        self.mask_initialized = true;

        // Spatial 2-pass feather blur scaled gently with mask size for crisp, anti-aliased edges
        let r = if have_ref {
            (mw / 80).clamp(1, 2)
        } else {
            (mw / 64).clamp(1, 3)
        };
        for _ in 0..2 {
            blur_scalar_h(&self.mask, &mut self.mask_tmp, mw, mh, r);
            blur_scalar_v(&self.mask_tmp, &mut self.mask, mw, mh, r);
        }
    }

    fn apply_effect(
        &mut self,
        rgb: &mut [u8],
        w: usize,
        h: usize,
        mode: CameraBgMode,
        blur_strength: f32,
        custom_path: Option<&str>,
    ) {
        self.compute_foreground_mask(rgb, w, h);

        if mode == CameraBgMode::Blur {
            let sw = (w / 4).clamp(64, 480);
            let sh = (h / 4).clamp(36, 270);
            self.small_rgb.resize(sw * sh, [0.0; 3]);
            self.blur_tmp.resize(sw * sh, [0.0; 3]);

            for y in 0..sh {
                let sy = (y * h) / sh;
                for x in 0..sw {
                    let sx = (x * w) / sw;
                    let idx = (sy * w + sx) * 3;
                    self.small_rgb[y * sw + x] =
                        [rgb[idx] as f32, rgb[idx + 1] as f32, rgb[idx + 2] as f32];
                }
            }
            let rad = (2.0 + blur_strength.clamp(0.15, 1.0) * 10.0).round() as usize;
            for _ in 0..2 {
                blur_rgb_h(&self.small_rgb, &mut self.blur_tmp, sw, sh, rad);
                blur_rgb_v(&self.blur_tmp, &mut self.small_rgb, sw, sh, rad);
            }

            let mw = self.mask_w;
            let mh = self.mask_h;
            for y in 0..h {
                let fy = (y as f32 + 0.5) * mh as f32 / h as f32 - 0.5;
                let by = (y as f32 + 0.5) * sh as f32 / h as f32 - 0.5;
                for x in 0..w {
                    let fx = (x as f32 + 0.5) * mw as f32 / w as f32 - 0.5;
                    let a = sample_scalar_bilinear(&self.mask, mw, mh, fx, fy);
                    if a >= 0.99 {
                        continue;
                    }
                    let bx = (x as f32 + 0.5) * sw as f32 / w as f32 - 0.5;
                    let bg = sample_rgb_bilinear(&self.small_rgb, sw, sh, bx, by);
                    let idx = (y * w + x) * 3;
                    let inv = 1.0 - a;
                    rgb[idx] = (rgb[idx] as f32 * a + bg[0] * inv).clamp(0.0, 255.0) as u8;
                    rgb[idx + 1] = (rgb[idx + 1] as f32 * a + bg[1] * inv).clamp(0.0, 255.0) as u8;
                    rgb[idx + 2] = (rgb[idx + 2] as f32 * a + bg[2] * inv).clamp(0.0, 255.0) as u8;
                }
            }
        } else {
            self.ensure_background_buffer(mode, custom_path, w, h);
            let mw = self.mask_w;
            let mh = self.mask_h;
            let bg = &self.cached_bg_rgb;
            for y in 0..h {
                let fy = (y as f32 + 0.5) * mh as f32 / h as f32 - 0.5;
                for x in 0..w {
                    let fx = (x as f32 + 0.5) * mw as f32 / w as f32 - 0.5;
                    let a = sample_scalar_bilinear(&self.mask, mw, mh, fx, fy);
                    if a >= 0.99 {
                        continue;
                    }
                    let idx = (y * w + x) * 3;
                    let inv = 1.0 - a;
                    rgb[idx] = (rgb[idx] as f32 * a + bg[idx] as f32 * inv).clamp(0.0, 255.0) as u8;
                    rgb[idx + 1] = (rgb[idx + 1] as f32 * a + bg[idx + 1] as f32 * inv)
                        .clamp(0.0, 255.0) as u8;
                    rgb[idx + 2] = (rgb[idx + 2] as f32 * a + bg[idx + 2] as f32 * inv)
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-4)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn sample_scalar_bilinear(buf: &[f32], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let cx = x.clamp(0.0, (w - 1) as f32);
    let cy = y.clamp(0.0, (h - 1) as f32);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;
    let a = buf[y0 * w + x0];
    let b = buf[y0 * w + x1];
    let c = buf[y1 * w + x0];
    let d = buf[y1 * w + x1];
    (a + (b - a) * fx) * (1.0 - fy) + (c + (d - c) * fx) * fy
}

#[inline]
fn sample_rgb_bilinear(buf: &[[f32; 3]], w: usize, h: usize, x: f32, y: f32) -> [f32; 3] {
    let cx = x.clamp(0.0, (w - 1) as f32);
    let cy = y.clamp(0.0, (h - 1) as f32);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;
    let a = buf[y0 * w + x0];
    let b = buf[y0 * w + x1];
    let c = buf[y1 * w + x0];
    let d = buf[y1 * w + x1];
    [
        (a[0] + (b[0] - a[0]) * fx) * (1.0 - fy) + (c[0] + (d[0] - c[0]) * fx) * fy,
        (a[1] + (b[1] - a[1]) * fx) * (1.0 - fy) + (c[1] + (d[1] - c[1]) * fx) * fy,
        (a[2] + (b[2] - a[2]) * fx) * (1.0 - fy) + (c[2] + (d[2] - c[2]) * fx) * fy,
    ]
}

fn blur_scalar_h(src: &[f32], dst: &mut [f32], w: usize, h: usize, radius: usize) {
    let div = (radius * 2 + 1) as f32;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut sum = 0.0f32;
            for k in -(radius as isize)..=(radius as isize) {
                let sx = (x as isize + k).clamp(0, w as isize - 1) as usize;
                sum += src[row + sx];
            }
            dst[row + x] = sum / div;
        }
    }
}

fn blur_scalar_v(src: &[f32], dst: &mut [f32], w: usize, h: usize, radius: usize) {
    let div = (radius * 2 + 1) as f32;
    for y in 0..h {
        for x in 0..w {
            let mut sum = 0.0f32;
            for k in -(radius as isize)..=(radius as isize) {
                let sy = (y as isize + k).clamp(0, h as isize - 1) as usize;
                sum += src[sy * w + x];
            }
            dst[y * w + x] = sum / div;
        }
    }
}

fn blur_rgb_h(src: &[[f32; 3]], dst: &mut [[f32; 3]], w: usize, h: usize, radius: usize) {
    let div = (radius * 2 + 1) as f32;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0.0f32; 3];
            for k in -(radius as isize)..=(radius as isize) {
                let sx = (x as isize + k).clamp(0, w as isize - 1) as usize;
                let p = src[row + sx];
                acc[0] += p[0];
                acc[1] += p[1];
                acc[2] += p[2];
            }
            dst[row + x] = [acc[0] / div, acc[1] / div, acc[2] / div];
        }
    }
}

fn blur_rgb_v(src: &[[f32; 3]], dst: &mut [[f32; 3]], w: usize, h: usize, radius: usize) {
    let div = (radius * 2 + 1) as f32;
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0.0f32; 3];
            for k in -(radius as isize)..=(radius as isize) {
                let sy = (y as isize + k).clamp(0, h as isize - 1) as usize;
                let p = src[sy * w + x];
                acc[0] += p[0];
                acc[1] += p[1];
                acc[2] += p[2];
            }
            dst[y * w + x] = [acc[0] / div, acc[1] / div, acc[2] / div];
        }
    }
}

/// Generate crisp built-in studio backgrounds (soft bokeh glow + subtle modern gradient).
pub fn generate_studio_background(mode: CameraBgMode, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3];
    let (c0, c1, glow) = match mode {
        CameraBgMode::StudioBlue => (
            [10.0, 22.0, 48.0],
            [22.0, 56.0, 112.0],
            [66.0, 153.0, 245.0],
        ),
        CameraBgMode::StudioWarm => ([38.0, 26.0, 22.0], [88.0, 54.0, 38.0], [245.0, 168.0, 92.0]),
        CameraBgMode::StudioLight => (
            [226.0, 232.0, 240.0],
            [246.0, 248.0, 252.0],
            [255.0, 255.0, 255.0],
        ),
        _ => ([9.0, 10.0, 14.0], [24.0, 27.0, 38.0], [59.0, 130.0, 246.0]),
    };

    for y in 0..h {
        let ny = y as f32 / h.max(1) as f32;
        for x in 0..w {
            let nx = x as f32 / w.max(1) as f32;
            let t = (nx * 0.45 + ny * 0.55).clamp(0.0, 1.0);
            let d1 = ((nx - 0.25).powi(2) + (ny - 0.28).powi(2)).sqrt();
            let d2 = ((nx - 0.80).powi(2) + (ny - 0.72).powi(2)).sqrt();
            let g = ((-d1 * 2.6).exp() * 0.30 + (-d2 * 3.1).exp() * 0.22).clamp(0.0, 0.42);
            let idx = (y * w + x) * 3;
            for ch in 0..3 {
                let base = c0[ch] * (1.0 - t) + c1[ch] * t;
                let mixed = base * (1.0 - g) + glow[ch] * g;
                out[idx + ch] = mixed.clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Load a user-selected local `.png` / `.jpg` / `.jpeg` background and cover-crop to `(dst_w, dst_h)`.
/// Enforces a file-size ceiling and strict image decoding limits to prevent OOM/decompression bombs.
fn load_custom_background_rgb(path: &str, dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    const MAX_BG_FILE_BYTES: u64 = 25 * 1024 * 1024;
    let p = Path::new(path);
    if !p.is_file() {
        return None;
    }
    let meta = std::fs::metadata(p).ok()?;
    if meta.len() == 0 || meta.len() > MAX_BG_FILE_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::open(p).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().ok()?.to_rgb8();
    let sw = img.width() as usize;
    let sh = img.height() as usize;
    if sw == 0 || sh == 0 {
        return None;
    }
    let raw = img.as_raw();
    let src_ar = sw as f32 / sh as f32;
    let dst_ar = dst_w as f32 / dst_h.max(1) as f32;

    let (crop_x, crop_y, crop_w, crop_h) = if src_ar > dst_ar {
        let cw = (sh as f32 * dst_ar).min(sw as f32);
        ((sw as f32 - cw) * 0.5, 0.0, cw, sh as f32)
    } else {
        let ch = (sw as f32 / dst_ar).min(sh as f32);
        (0.0, (sh as f32 - ch) * 0.5, sw as f32, ch)
    };

    let mut out = vec![0u8; dst_w * dst_h * 3];
    for y in 0..dst_h {
        let sy = (crop_y + (y as f32 + 0.5) * crop_h / dst_h as f32).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        for x in 0..dst_w {
            let sx =
                (crop_x + (x as f32 + 0.5) * crop_w / dst_w as f32).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f32;
            let dst_i = (y * dst_w + x) * 3;
            for ch in 0..3 {
                let p00 = raw[(y0 * sw + x0) * 3 + ch] as f32;
                let p10 = raw[(y0 * sw + x1) * 3 + ch] as f32;
                let p01 = raw[(y1 * sw + x0) * 3 + ch] as f32;
                let p11 = raw[(y1 * sw + x1) * 3 + ch] as f32;
                let v = (p00 + (p10 - p00) * fx) * (1.0 - fy) + (p01 + (p11 - p01) * fx) * fy;
                out[dst_i + ch] = v.clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some(out)
}

fn build_preview_color_image(
    rgb: &[u8],
    w: usize,
    h: usize,
    max_w: usize,
    mirror: bool,
) -> egui::ColorImage {
    let ow = w.min(max_w).max(1);
    let oh = ((h * ow) / w.max(1)).max(1);
    let mut pixels = Vec::with_capacity(ow * oh);
    for oy in 0..oh {
        let sy = (oy * h) / oh;
        for ox in 0..ow {
            let mut sx = (ox * w) / ow;
            if mirror {
                sx = w.saturating_sub(1).saturating_sub(sx);
            }
            let idx = (sy * w + sx) * 3;
            pixels.push(egui::Color32::from_rgb(
                rgb[idx],
                rgb[idx + 1],
                rgb[idx + 2],
            ));
        }
    }
    egui::ColorImage {
        size: [ow, oh],
        pixels,
    }
}

fn decode_cam_jpeg(jpeg: &[u8]) -> Option<egui::ColorImage> {
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2560);
    limits.max_image_height = Some(1440);
    reader.limits(limits);
    let img = reader.decode().ok()?.to_rgb8();
    let size = [img.width() as usize, img.height() as usize];
    Some(egui::ColorImage::from_rgb(size, img.as_raw()))
}

// ============================================================================
// WINDOWS MEDIA FOUNDATION (`IMFSourceReader`) WEBCAM ENUMERATION & CAPTURE
// ============================================================================

#[cfg(windows)]
mod win_mf {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    impl Guid {
        const fn from_u128(v: u128) -> Self {
            Self {
                data1: (v >> 96) as u32,
                data2: (v >> 80) as u16,
                data3: (v >> 64) as u16,
                data4: [
                    (v >> 56) as u8,
                    (v >> 48) as u8,
                    (v >> 40) as u8,
                    (v >> 32) as u8,
                    (v >> 24) as u8,
                    (v >> 16) as u8,
                    (v >> 8) as u8,
                    v as u8,
                ],
            }
        }
    }

    const MF_VERSION: u32 = 0x0002_0070;
    const MFSTARTUP_FULL: u32 = 0;
    const MF_SOURCE_READER_FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC;
    const MF_SOURCE_READERF_ERROR: u32 = 0x0000_0001;
    const COINIT_MULTITHREADED: u32 = 0;

    const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE: Guid =
        Guid::from_u128(0xc60ac5fe_252a_478f_a0ef_bc8fa5f7cad3);
    const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID: Guid =
        Guid::from_u128(0x8ac3587a_4ae7_42d8_99e0_0a6013eef90f);
    const MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME: Guid =
        Guid::from_u128(0x60d0e559_52f8_4fa2_bbce_acdb34a8ec01);
    const IID_IMF_MEDIA_SOURCE: Guid = Guid::from_u128(0x279a808d_aec7_40c8_9c6b_a6b492c78a66);

    const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING: Guid =
        Guid::from_u128(0xfb394f3d_ccf1_42ee_bbb3_f9b845d5681d);
    const MF_MT_MAJOR_TYPE: Guid = Guid::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
    const MF_MT_SUBTYPE: Guid = Guid::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
    const MF_MT_FRAME_SIZE: Guid = Guid::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
    const MF_MT_DEFAULT_STRIDE: Guid = Guid::from_u128(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6);
    const MF_MEDIA_TYPE_VIDEO: Guid = Guid::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
    const MF_VIDEO_FORMAT_RGB32: Guid = Guid::from_u128(0x00000016_0000_0010_8000_00aa00389b71);

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pvreserved: *const c_void, dwcoinit: u32) -> i32;
        fn CoUninitialize();
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "mfplat")]
    extern "system" {
        fn MFStartup(version: u32, dwflags: u32) -> i32;
        fn MFShutdown() -> i32;
        fn MFCreateAttributes(ppmfattributes: *mut *mut c_void, cinitialsize: u32) -> i32;
        fn MFCreateMediaType(ppmftype: *mut *mut c_void) -> i32;
    }

    #[link(name = "mf")]
    extern "system" {
        fn MFEnumDeviceSources(
            pattributes: *mut c_void,
            pppsourceactivate: *mut *mut *mut c_void,
            pcsourceactivate: *mut u32,
        ) -> i32;
    }

    #[link(name = "mfreadwrite")]
    extern "system" {
        fn MFCreateSourceReaderFromMediaSource(
            pmediasource: *mut c_void,
            pattributes: *mut c_void,
            ppsourcereader: *mut *mut c_void,
        ) -> i32;
    }

    struct ComScope {
        com_ok: bool,
        mf_ok: bool,
    }

    impl ComScope {
        unsafe fn enter() -> Result<Self, String> {
            let hr_com = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED);
            let com_ok = hr_com >= 0;
            let hr_mf = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            if hr_mf < 0 {
                if com_ok {
                    CoUninitialize();
                }
                return Err(format!(
                    "Windows Media Foundation failed to start (0x{hr_mf:08X})."
                ));
            }
            Ok(Self {
                com_ok,
                mf_ok: true,
            })
        }
    }

    impl Drop for ComScope {
        fn drop(&mut self) {
            unsafe {
                if self.mf_ok {
                    let _ = MFShutdown();
                }
                if self.com_ok {
                    CoUninitialize();
                }
            }
        }
    }

    /// Fetch the function pointer at `index` inside a COM object's vtable.
    #[inline]
    unsafe fn vtbl_fn<F: Copy>(obj: *mut c_void, index: usize) -> F {
        let vtbl = *(obj as *const *const usize);
        std::mem::transmute_copy(&*vtbl.add(index))
    }

    #[inline]
    unsafe fn com_release(obj: *mut c_void) {
        if !obj.is_null() {
            let rel: unsafe extern "system" fn(*mut c_void) -> u32 = vtbl_fn(obj, 2);
            let _ = rel(obj);
        }
    }

    // Verified IMFAttributes vtable offsets (from windows-0.58.0 MediaFoundation/mod.rs):
    // 0: QI, 1: AddRef, 2: Release,
    // 7: GetUINT32, 8: GetUINT64, 13: GetAllocatedString,
    // 21: SetUINT32, 22: SetUINT64, 24: SetGUID
    unsafe fn attr_get_u32(obj: *mut c_void, guid: &Guid) -> Option<u32> {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32) -> i32 =
            vtbl_fn(obj, 7);
        let mut val = 0u32;
        if f(obj, guid, &mut val) >= 0 {
            Some(val)
        } else {
            None
        }
    }

    unsafe fn attr_get_u64(obj: *mut c_void, guid: &Guid) -> Option<u64> {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u64) -> i32 =
            vtbl_fn(obj, 8);
        let mut val = 0u64;
        if f(obj, guid, &mut val) >= 0 {
            Some(val)
        } else {
            None
        }
    }

    unsafe fn attr_get_string(obj: *mut c_void, guid: &Guid) -> Option<String> {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut u16, *mut u32) -> i32 =
            vtbl_fn(obj, 13);
        let mut ptr: *mut u16 = std::ptr::null_mut();
        let mut len: u32 = 0;
        if f(obj, guid, &mut ptr, &mut len) < 0 || ptr.is_null() {
            return None;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len as usize));
        CoTaskMemFree(ptr.cast());
        Some(s)
    }

    unsafe fn attr_set_u32(obj: *mut c_void, guid: &Guid, val: u32) -> i32 {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, u32) -> i32 = vtbl_fn(obj, 21);
        f(obj, guid, val)
    }

    unsafe fn attr_set_u64(obj: *mut c_void, guid: &Guid, val: u64) -> i32 {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, u64) -> i32 = vtbl_fn(obj, 22);
        f(obj, guid, val)
    }

    unsafe fn attr_set_guid(obj: *mut c_void, guid: &Guid, val: &Guid) -> i32 {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32 =
            vtbl_fn(obj, 24);
        f(obj, guid, val)
    }

    // IMFActivate vtable offset 33 = ActivateObject (IMFAttributes has 3 + 30 = 33 entries)
    unsafe fn activate_media_source(activate: *mut c_void) -> Option<*mut c_void> {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
            vtbl_fn(activate, 33);
        let mut src: *mut c_void = std::ptr::null_mut();
        if f(activate, &IID_IMF_MEDIA_SOURCE, &mut src) >= 0 && !src.is_null() {
            Some(src)
        } else {
            None
        }
    }

    // IMFSourceReader offsets (from windows-0.58.0 MediaFoundation/mod.rs):
    // 6: GetCurrentMediaType, 7: SetCurrentMediaType, 9: ReadSample
    unsafe fn sr_get_current_media_type(reader: *mut c_void) -> Option<*mut c_void> {
        let f: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
            vtbl_fn(reader, 6);
        let mut mt: *mut c_void = std::ptr::null_mut();
        if f(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, &mut mt) >= 0 && !mt.is_null() {
            Some(mt)
        } else {
            None
        }
    }

    unsafe fn sr_set_current_media_type(reader: *mut c_void, mt: *mut c_void) -> i32 {
        let f: unsafe extern "system" fn(*mut c_void, u32, *const u32, *mut c_void) -> i32 =
            vtbl_fn(reader, 7);
        f(
            reader,
            MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            std::ptr::null(),
            mt,
        )
    }

    unsafe fn sr_read_sample(
        reader: *mut c_void,
        flags: &mut u32,
        sample_out: &mut *mut c_void,
    ) -> i32 {
        let f: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut u32,
            *mut u32,
            *mut i64,
            *mut *mut c_void,
        ) -> i32 = vtbl_fn(reader, 9);
        let mut stream_idx = 0u32;
        let mut ts = 0i64;
        f(
            reader,
            MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            0,
            &mut stream_idx,
            flags,
            &mut ts,
            sample_out,
        )
    }

    // IMFSample offset 41 = ConvertToContiguousBuffer (IMFAttributes = 33, + 8 = 41)
    unsafe fn sample_to_contiguous_buffer(sample: *mut c_void) -> Option<*mut c_void> {
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
            vtbl_fn(sample, 41);
        let mut buf: *mut c_void = std::ptr::null_mut();
        if f(sample, &mut buf) >= 0 && !buf.is_null() {
            Some(buf)
        } else {
            None
        }
    }

    // IMFMediaBuffer offsets: 3: Lock, 4: Unlock
    unsafe fn buf_lock(buf: *mut c_void) -> Option<(*mut u8, u32)> {
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32 =
            vtbl_fn(buf, 3);
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        if f(buf, &mut ptr, &mut max_len, &mut cur_len) >= 0 && !ptr.is_null() {
            Some((ptr, cur_len))
        } else {
            None
        }
    }

    unsafe fn buf_unlock(buf: *mut c_void) {
        let f: unsafe extern "system" fn(*mut c_void) -> i32 = vtbl_fn(buf, 4);
        let _ = f(buf);
    }

    unsafe fn enum_raw_devices() -> Result<(Vec<*mut c_void>, Vec<CameraDeviceInfo>), String> {
        let mut attrs: *mut c_void = std::ptr::null_mut();
        if MFCreateAttributes(&mut attrs, 1) < 0 || attrs.is_null() {
            return Err("Could not allocate Media Foundation attributes.".to_string());
        }
        let hr_set = attr_set_guid(
            attrs,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        );
        if hr_set < 0 {
            com_release(attrs);
            return Err("Failed to configure video capture enumeration.".to_string());
        }

        let mut list_ptr: *mut *mut c_void = std::ptr::null_mut();
        let mut count: u32 = 0;
        let hr = MFEnumDeviceSources(attrs, &mut list_ptr, &mut count);
        com_release(attrs);
        if hr < 0 {
            return Err("No camera access or Windows camera enumeration failed.".to_string());
        }

        let mut objs = Vec::with_capacity(count as usize);
        let mut infos = Vec::with_capacity(count as usize);
        if !list_ptr.is_null() {
            for i in 0..count as usize {
                let obj = *list_ptr.add(i);
                if !obj.is_null() {
                    let name = attr_get_string(obj, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("Camera {}", i + 1));
                    objs.push(obj);
                    infos.push(CameraDeviceInfo { index: i, name });
                }
            }
            CoTaskMemFree(list_ptr.cast());
        }
        Ok((objs, infos))
    }

    pub fn list_devices() -> Vec<CameraDeviceInfo> {
        let Ok(_scope) = (unsafe { ComScope::enter() }) else {
            return Vec::new();
        };
        let Ok((objs, infos)) = (unsafe { enum_raw_devices() }) else {
            return Vec::new();
        };
        for o in objs {
            unsafe { com_release(o) };
        }
        infos
    }

    pub struct MfCamera {
        _scope: ComScope,
        reader: *mut c_void,
        width: u32,
        height: u32,
        stride: i32,
    }

    impl MfCamera {
        pub fn open(device_index: usize, res: CameraResPreset) -> Result<Self, String> {
            unsafe {
                let scope = ComScope::enter()?;
                let (objs, _) = enum_raw_devices()?;
                if objs.is_empty() {
                    return Err("No camera detected on this PC.".to_string());
                }
                let picked_idx = device_index.min(objs.len() - 1);
                let activate = objs[picked_idx];
                let source_opt = activate_media_source(activate);
                for o in objs {
                    com_release(o);
                }
                let source = source_opt.ok_or_else(|| {
                    "Could not open camera (it may be in use by another app).".to_string()
                })?;

                let mut sr_attrs: *mut c_void = std::ptr::null_mut();
                if MFCreateAttributes(&mut sr_attrs, 1) >= 0 && !sr_attrs.is_null() {
                    let _ = attr_set_u32(sr_attrs, &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
                }
                let mut reader: *mut c_void = std::ptr::null_mut();
                let hr_sr = MFCreateSourceReaderFromMediaSource(source, sr_attrs, &mut reader);
                if !sr_attrs.is_null() {
                    com_release(sr_attrs);
                }
                com_release(source);
                if hr_sr < 0 || reader.is_null() {
                    return Err("Failed to initialize Windows camera reader.".to_string());
                }

                // Request crisp RGB32 at requested resolution (fall back gracefully to native RGB32)
                let (req_w, req_h) = res.dimensions();
                let mut mt: *mut c_void = std::ptr::null_mut();
                if MFCreateMediaType(&mut mt) >= 0 && !mt.is_null() {
                    let _ = attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO);
                    let _ = attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32);
                    let packed_size = ((req_w as u64) << 32) | (req_h as u64);
                    let _ = attr_set_u64(mt, &MF_MT_FRAME_SIZE, packed_size);
                    if sr_set_current_media_type(reader, mt) < 0 {
                        // Retry without forcing frame size so 720p/1080p webcams negotiate cleanly
                        let mut fallback_mt: *mut c_void = std::ptr::null_mut();
                        if MFCreateMediaType(&mut fallback_mt) >= 0 && !fallback_mt.is_null() {
                            let _ =
                                attr_set_guid(fallback_mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO);
                            let _ =
                                attr_set_guid(fallback_mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32);
                            let _ = sr_set_current_media_type(reader, fallback_mt);
                            com_release(fallback_mt);
                        }
                    }
                    com_release(mt);
                }

                let cur_mt = sr_get_current_media_type(reader);
                let (mut width, mut height, mut stride) = (1280u32, 720u32, 1280i32 * 4);
                if let Some(cmt) = cur_mt {
                    if let Some(packed) = attr_get_u64(cmt, &MF_MT_FRAME_SIZE) {
                        let w = (packed >> 32) as u32;
                        let h = (packed & 0xFFFF_FFFF) as u32;
                        if w >= 160 && h >= 120 {
                            width = w;
                            height = h;
                        }
                    }
                    stride = attr_get_u32(cmt, &MF_MT_DEFAULT_STRIDE)
                        .map(|v| v as i32)
                        .unwrap_or((width as i32) * 4);
                    com_release(cmt);
                }

                Ok(Self {
                    _scope: scope,
                    reader,
                    width,
                    height,
                    stride,
                })
            }
        }

        pub fn read_rgb(&mut self, out_rgb: &mut Vec<u8>) -> Result<(u32, u32), CamReadErr> {
            unsafe {
                let mut flags = 0u32;
                let mut sample: *mut c_void = std::ptr::null_mut();
                let hr = sr_read_sample(self.reader, &mut flags, &mut sample);
                if hr < 0 || (flags & MF_SOURCE_READERF_ERROR) != 0 {
                    if !sample.is_null() {
                        com_release(sample);
                    }
                    return Err(CamReadErr::Fatal(
                        "Camera stream disconnected or stopped responding.".to_string(),
                    ));
                }
                if sample.is_null() {
                    return Err(CamReadErr::Transient);
                }
                let buf_opt = sample_to_contiguous_buffer(sample);
                com_release(sample);
                let Some(buf) = buf_opt else {
                    return Err(CamReadErr::Transient);
                };
                let locked = buf_lock(buf);
                let Some((ptr, cur_len)) = locked else {
                    com_release(buf);
                    return Err(CamReadErr::Transient);
                };

                let w = self.width as usize;
                let h = self.height as usize;
                let abs_stride = self.stride.unsigned_abs() as usize;
                let min_stride = w * 4;
                let eff_stride = if abs_stride >= min_stride {
                    abs_stride
                } else {
                    min_stride
                };
                let needed = eff_stride.saturating_mul(h);

                if (cur_len as usize) < needed {
                    buf_unlock(buf);
                    com_release(buf);
                    return Err(CamReadErr::Transient);
                }

                let bottom_up = self.stride < 0;
                out_rgb.resize(w * h * 3, 0);
                for y in 0..h {
                    let sy = if bottom_up { h - 1 - y } else { y };
                    let row_ptr = ptr.add(sy * eff_stride);
                    let dst_off = y * w * 3;
                    for x in 0..w {
                        let px = row_ptr.add(x * 4);
                        out_rgb[dst_off + x * 3] = *px.add(2); // R
                        out_rgb[dst_off + x * 3 + 1] = *px.add(1); // G
                        out_rgb[dst_off + x * 3 + 2] = *px; // B
                    }
                }

                buf_unlock(buf);
                com_release(buf);
                Ok((self.width, self.height))
            }
        }
    }

    impl Drop for MfCamera {
        fn drop(&mut self) {
            unsafe {
                com_release(self.reader);
            }
        }
    }

    pub fn open_image_file_dialog() -> Option<String> {
        use windows_sys::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        };

        let filter: Vec<u16> =
            "Image Files (*.png;*.jpg;*.jpeg)\0*.png;*.jpg;*.jpeg\0All Files (*.*)\0*.*\0\0"
                .encode_utf16()
                .collect();
        let mut file_buf = vec![0u16; 1024];
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

        let ok = unsafe { GetOpenFileNameW(&mut ofn) != 0 };
        if !ok {
            return None;
        }
        let end = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        let path = String::from_utf16_lossy(&file_buf[..end])
            .trim()
            .to_string();
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

#[cfg(windows)]
type PlatformCamera = win_mf::MfCamera;

#[cfg(not(windows))]
struct PlatformCamera;

#[cfg(not(windows))]
impl PlatformCamera {
    fn open(_device_index: usize, _res: CameraResPreset) -> Result<Self, String> {
        Err("Local camera capture is currently supported on Windows (viewing incoming cameras works on all desktop platforms).".to_string())
    }

    fn read_rgb(&mut self, _out_rgb: &mut Vec<u8>) -> Result<(u32, u32), CamReadErr> {
        Err(CamReadErr::Fatal("Camera unavailable.".to_string()))
    }
}

pub fn list_cameras() -> Vec<CameraDeviceInfo> {
    #[cfg(windows)]
    {
        win_mf::list_devices()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

pub fn pick_custom_background_image() -> Option<String> {
    #[cfg(windows)]
    {
        win_mf::open_image_file_dialog()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_chunks_reassemble_out_of_order_and_stop_clears() {
        let frame: Vec<u8> = (0..9000u32).map(|i| ((i * 13) & 0xff) as u8).collect();
        let mut chunks = split_cam_frame(5, 1920, 1080, 30, CAM_FLAG_BG_EFFECT, 90, &frame);
        chunks.reverse();
        let mut asm = MultiSlotCamAssembler::default();
        let got = chunks.iter().filter_map(|c| asm.push(c)).next().unwrap();
        match got {
            DecodedCamPacket::FrameComplete { meta, jpeg } => {
                assert_eq!(meta.frame_id, 5);
                assert_eq!(meta.width, 1920);
                assert_eq!(meta.height, 1080);
                assert_eq!(meta.quality, 90);
                assert_eq!(jpeg, frame);
            }
            _ => panic!("expected camera frame"),
        }
        assert_eq!(
            asm.push(&build_cam_stop_notice()),
            Some(DecodedCamPacket::StopNotice)
        );
    }

    #[test]
    fn bg_blur_and_studio_replacement_preserve_subject_and_modify_background() {
        let w = 384usize;
        let h = 216usize;
        let mut rgb = vec![0u8; w * h * 3];
        // Bright checkerboard background with dark center subject
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                let bg_val = if (x / 16 + y / 16) % 2 == 0 { 240 } else { 20 };
                rgb[idx] = bg_val;
                rgb[idx + 1] = bg_val;
                rgb[idx + 2] = bg_val;
            }
        }
        let orig = rgb.clone();
        let mut proc = BgProcessor::default();
        proc.apply_effect(&mut rgb, w, h, CameraBgMode::StudioBlue, 0.7, None);
        // Corner pixel (background) must shift toward StudioBlue
        assert_ne!(&rgb[0..3], &orig[0..3]);
        // Center pixel (foreground portrait area) must remain untouched
        let c_idx = ((h / 2) * w + (w / 2)) * 3;
        assert_eq!(&rgb[c_idx..c_idx + 3], &orig[c_idx..c_idx + 3]);

        // Calibrated empty-room reference should detect a moved object outside center
        let mut bg_ref = vec![40u8; w * h * 3];
        proc.capture_reference(&bg_ref, w, h);
        // Insert bright green box in top-left corner
        for y in 8..56 {
            for x in 8..56 {
                let i = (y * w + x) * 3;
                bg_ref[i] = 20;
                bg_ref[i + 1] = 230;
                bg_ref[i + 2] = 20;
            }
        }
        let moved_orig = bg_ref.clone();
        proc.apply_effect(&mut bg_ref, w, h, CameraBgMode::StudioWarm, 0.6, None);
        let obj_i = (32 * w + 32) * 3;
        assert_eq!(&bg_ref[obj_i..obj_i + 3], &moved_orig[obj_i..obj_i + 3]);
    }

    #[test]
    fn adaptive_sharpness_enhances_high_contrast_edge() {
        let w = 24usize;
        let h = 24usize;
        let mut rgb = vec![80u8; w * h * 3];
        for y in 0..h {
            for x in 12..w {
                let i = (y * w + x) * 3;
                rgb[i] = 160;
                rgb[i + 1] = 160;
                rgb[i + 2] = 160;
            }
        }
        let before = rgb[(12 * w + 12) * 3];
        apply_adaptive_sharpness(&mut rgb, w, h, 0.7);
        let after = rgb[(12 * w + 12) * 3];
        assert!(after > before);
    }
}
