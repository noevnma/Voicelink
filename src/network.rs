use crate::audio::{start_client_playback, start_host_capture, start_host_monitor_playback};
use crate::config::{AppConfig, AppMode, CodecMode, IpPreference};
use crate::crypto::{
    handshake, AuthRateLimiter, AuthRejectReason, HandshakeAudioConfig, PacketType, ReplayCheck,
    ReplayWindow, SessionCipher, SessionKey, PROTOCOL_MAGIC,
};
use crate::dsp::SharedDspState;
use ringbuf::traits::{Consumer, Observer, Producer};
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::collections::{HashMap, VecDeque};
use std::net::{
    IpAddr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Starting,
    Listening {
        port: u16,
        dual_stack: bool,
    },
    Handshaking {
        detail: String,
    },
    EncryptedLive {
        peer: String,
        fingerprint: String,
        sample_rate: u32,
        frame_samples: usize,
        channels: u8,
        codec: CodecMode,
    },
}

#[derive(Debug, Clone)]
pub enum BannerLevel {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct StatusBanner {
    pub level: BannerLevel,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: BannerLevel,
    pub message: String,
}

/// Lock-free real-time telemetry shared between network/audio threads and the Diagnostics UI.
pub struct SharedTelemetry {
    pub packets_sent: AtomicU64,
    pub packets_received: AtomicU64,
    pub packets_lost: AtomicU64,
    pub replay_rejected: AtomicU64,
    pub auth_failures: AtomicU64,
    pub underruns: AtomicU64,
    pub overflow_drops: AtomicU64,
    pub rtt_us: AtomicU64,
    pub bitrate_kbps_bits: AtomicU32,
    pub latency_ms_bits: AtomicU32,
    pub jitter_fill_packets_bits: AtomicU32,
    pub jitter_target_packets: AtomicUsize,
}

impl Default for SharedTelemetry {
    fn default() -> Self {
        Self {
            packets_sent: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            packets_lost: AtomicU64::new(0),
            replay_rejected: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            overflow_drops: AtomicU64::new(0),
            rtt_us: AtomicU64::new(0),
            bitrate_kbps_bits: AtomicU32::new(0.0f32.to_bits()),
            latency_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            jitter_fill_packets_bits: AtomicU32::new(0.0f32.to_bits()),
            jitter_target_packets: AtomicUsize::new(3),
        }
    }
}

impl SharedTelemetry {
    pub fn reset_session(&self, jitter_target: usize) {
        self.packets_sent.store(0, Ordering::Relaxed);
        self.packets_received.store(0, Ordering::Relaxed);
        self.packets_lost.store(0, Ordering::Relaxed);
        self.replay_rejected.store(0, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
        self.overflow_drops.store(0, Ordering::Relaxed);
        self.rtt_us.store(0, Ordering::Relaxed);
        self.bitrate_kbps_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.latency_ms_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.jitter_fill_packets_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.jitter_target_packets
            .store(jitter_target, Ordering::Relaxed);
    }

    pub fn set_bitrate_kbps(&self, kbps: f32) {
        self.bitrate_kbps_bits
            .store(kbps.to_bits(), Ordering::Relaxed);
    }

    pub fn bitrate_kbps(&self) -> f32 {
        f32::from_bits(self.bitrate_kbps_bits.load(Ordering::Relaxed))
    }

    pub fn set_latency_ms(&self, ms: f32) {
        self.latency_ms_bits.store(ms.to_bits(), Ordering::Relaxed);
    }

    pub fn latency_ms(&self) -> f32 {
        f32::from_bits(self.latency_ms_bits.load(Ordering::Relaxed))
    }

    pub fn set_jitter_fill_packets(&self, pkts: f32) {
        self.jitter_fill_packets_bits
            .store(pkts.to_bits(), Ordering::Relaxed);
    }

    pub fn jitter_fill_packets(&self) -> f32 {
        f32::from_bits(self.jitter_fill_packets_bits.load(Ordering::Relaxed))
    }

    pub fn rtt_ms(&self) -> f32 {
        self.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn packet_loss_pct(&self) -> f32 {
        let rx = self.packets_received.load(Ordering::Relaxed);
        let lost = self.packets_lost.load(Ordering::Relaxed);
        let total = rx + lost;
        if total == 0 {
            0.0
        } else {
            (lost as f32 / total as f32) * 100.0
        }
    }
}

/// Owns the running Host or Client session background thread and exposes thread-safe UI snapshots.
pub struct SessionManager {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    state: Arc<Mutex<ConnectionState>>,
    banner: Arc<Mutex<Option<StatusBanner>>>,
    logs: Arc<Mutex<VecDeque<LogEntry>>>,
    pub telemetry: Arc<SharedTelemetry>,
    pub dsp_state: Arc<SharedDspState>,
}

impl SessionManager {
    pub fn new(dsp_state: Arc<SharedDspState>) -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
            state: Arc::new(Mutex::new(ConnectionState::Disconnected)),
            banner: Arc::new(Mutex::new(None)),
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(64))),
            telemetry: Arc::new(SharedTelemetry::default()),
            dsp_state,
        }
    }

    pub fn state(&self) -> ConnectionState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or(ConnectionState::Disconnected)
    }

    pub fn is_running(&self) -> bool {
        !matches!(self.state(), ConnectionState::Disconnected)
    }

    pub fn banner(&self) -> Option<StatusBanner> {
        self.banner.lock().ok().and_then(|b| b.clone())
    }

    pub fn clear_banner(&self) {
        if let Ok(mut b) = self.banner.lock() {
            *b = None;
        }
    }

    pub fn set_banner(&self, level: BannerLevel, msg: impl Into<String>) {
        let msg = msg.into();
        push_log(&self.logs, level.clone(), msg.clone());
        if let Ok(mut b) = self.banner.lock() {
            *b = Some(StatusBanner {
                level,
                message: msg,
            });
        }
    }

    pub fn logs(&self) -> Vec<LogEntry> {
        self.logs
            .lock()
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear_logs(&self) {
        if let Ok(mut q) = self.logs.lock() {
            q.clear();
        }
    }

    pub fn start(&mut self, cfg: AppConfig, password: String) {
        self.stop();

        if password.trim().len() < 4 {
            self.set_banner(
                BannerLevel::Error,
                "Please enter a session passphrase (at least 4 characters) before starting.",
            );
            return;
        }

        self.clear_banner();
        if password.trim().len() < 10 {
            self.set_banner(
                BannerLevel::Warning,
                "Short passphrase (<10 chars) is vulnerable to offline guessing. Use 12+ characters for strong security.",
            );
        }
        self.telemetry.reset_session(cfg.jitter_target_packets);
        self.stop_flag.store(false, Ordering::SeqCst);
        set_state(&self.state, ConnectionState::Starting);

        let stop = Arc::clone(&self.stop_flag);
        let state = Arc::clone(&self.state);
        let banner = Arc::clone(&self.banner);
        let logs = Arc::clone(&self.logs);
        let telemetry = Arc::clone(&self.telemetry);
        let dsp = Arc::clone(&self.dsp_state);
        let secret_pw = Zeroizing::new(password);

        let handle = thread::spawn(move || match cfg.mode {
            AppMode::Host => {
                run_host_session(cfg, secret_pw, stop, state, banner, logs, telemetry, dsp);
            }
            AppMode::Client => {
                run_client_session(cfg, secret_pw, stop, state, banner, logs, telemetry, dsp);
            }
        });

        self.worker = Some(handle);
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        set_state(&self.state, ConnectionState::Disconnected);
        self.dsp_state.reset_meters();
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn set_state(state: &Arc<Mutex<ConnectionState>>, next: ConnectionState) {
    if let Ok(mut guard) = state.lock() {
        *guard = next;
    }
}

fn emit_banner(
    banner: &Arc<Mutex<Option<StatusBanner>>>,
    logs: &Arc<Mutex<VecDeque<LogEntry>>>,
    level: BannerLevel,
    message: impl Into<String>,
) {
    let msg = message.into();
    push_log(logs, level.clone(), msg.clone());
    if let Ok(mut guard) = banner.lock() {
        *guard = Some(StatusBanner {
            level,
            message: msg,
        });
    }
}

fn push_log(logs: &Arc<Mutex<VecDeque<LogEntry>>>, level: BannerLevel, message: String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    let timestamp = format!("{h:02}:{m:02}:{s:02}");

    if let Ok(mut guard) = logs.lock() {
        if guard.len() >= 64 {
            guard.pop_front();
        }
        guard.push_back(LogEntry {
            timestamp,
            level,
            message,
        });
    }
}

/// Unmap IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to canonical `IpAddr::V4`
/// for clean UI display and consistent per-IP rate limiting.
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                IpAddr::V4(v4)
            } else {
                IpAddr::V6(v6)
            }
        }
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Format peer address cleanly (unmapping `::ffff:` dual-stack addresses).
pub(crate) fn format_peer(addr: SocketAddr) -> String {
    match normalize_ip(addr.ip()) {
        IpAddr::V4(v4) => format!("{v4}:{}", addr.port()),
        IpAddr::V6(v6) => format!("[{v6}]:{}", addr.port()),
    }
}

/// Adapt a destination `SocketAddr` for a dual-stack IPv6 (`IPV6_V6ONLY = false`) or IPv4 socket.
pub(crate) fn adapt_target_for_socket(addr: SocketAddr, socket_is_v6: bool) -> Option<SocketAddr> {
    if socket_is_v6 {
        match addr {
            SocketAddr::V6(v6) => Some(SocketAddr::V6(v6)),
            SocketAddr::V4(v4) => Some(SocketAddr::V6(SocketAddrV6::new(
                v4.ip().to_ipv6_mapped(),
                v4.port(),
                0,
                0,
            ))),
        }
    } else {
        match addr {
            SocketAddr::V4(v4) => Some(SocketAddr::V4(v4)),
            SocketAddr::V6(v6) => v6
                .ip()
                .to_ipv4_mapped()
                .map(|v4| SocketAddr::V4(SocketAddrV4::new(v4, v6.port()))),
        }
    }
}

/// Expand OS UDP socket buffers for P2P calls carrying high-bitrate encrypted 1440p 60/120fps video
/// alongside real-time voice so bursty video frames never drop inside the kernel UDP queue.
pub(crate) fn tune_udp_socket_for_high_throughput(udp: &UdpSocket) {
    let sock = SockRef::from(udp);
    for size in [2 * 1024 * 1024, 1024 * 1024, 512 * 1024] {
        if sock.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [2 * 1024 * 1024, 1024 * 1024, 512 * 1024] {
        if sock.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
}

/// Build a tuned low-latency UDP socket with `IPTOS_LOWDELAY`, bounded buffers,
/// and dual-stack IPv6 + IPv4 support (`IPV6_V6ONLY = false` when in AutoDualStack mode).
///
/// Returns `(UdpSocket, is_v6_socket, is_dual_stack)`.
pub(crate) fn create_low_latency_udp_socket(
    port: u16,
    pref: IpPreference,
) -> Result<(UdpSocket, bool, bool), String> {
    let try_v6 = |only_v6: bool| -> Result<(UdpSocket, bool, bool), std::io::Error> {
        let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        // On Windows, SO_REUSEADDR permits silent dual-binding / UDP port hijacking;
        // only enable it on POSIX platforms.
        #[cfg(not(windows))]
        {
            let _ = sock.set_reuse_address(true);
        }
        // Disable IPV6_V6ONLY for dual-stack mode so a single UDP socket handles both IPv6 and IPv4
        sock.set_only_v6(only_v6)?;
        let _ = sock.set_send_buffer_size(64 * 1024);
        let _ = sock.set_recv_buffer_size(128 * 1024);

        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            let _ = sock.set_tclass_v6(0x10);
        }

        let bind_addr = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0));
        sock.bind(&bind_addr.into())?;

        let udp: UdpSocket = sock.into();
        udp.set_read_timeout(Some(Duration::from_millis(20)))?;
        Ok((udp, true, !only_v6))
    };

    let try_v4 = || -> Result<(UdpSocket, bool, bool), std::io::Error> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        #[cfg(not(windows))]
        {
            let _ = sock.set_reuse_address(true);
        }
        let _ = sock.set_send_buffer_size(64 * 1024);
        let _ = sock.set_recv_buffer_size(128 * 1024);

        #[cfg(not(target_os = "redox"))]
        {
            let _ = sock.set_tos(0x10);
        }

        let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
        sock.bind(&bind_addr.into())?;

        let udp: UdpSocket = sock.into();
        udp.set_read_timeout(Some(Duration::from_millis(20)))?;
        Ok((udp, false, false))
    };

    let map_err = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            format!("UDP port {port} is already in use by another application.")
        } else {
            format!("Failed to bind UDP port {port}: {e}")
        }
    };

    match pref {
        IpPreference::Ipv4Only => try_v4().map_err(map_err),
        IpPreference::Ipv6Only => try_v6(true).map_err(map_err),
        IpPreference::AutoDualStack => match try_v6(false) {
            Ok(ok) => Ok(ok),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(map_err(e)),
            Err(_) => {
                // Graceful fallback if OS kernel has IPv6 disabled
                try_v4().map_err(map_err)
            }
        },
    }
}

/// Resolve an IPv4 literal, IPv6 literal (`2001:db8::1`, `[2001:db8::1]:48000`, `::1`),
/// or DDNS hostname into ordered candidate `SocketAddr`s respecting `IpPreference`.
pub fn resolve_target_candidates(
    host_input: &str,
    default_port: u16,
    pref: IpPreference,
) -> Result<Vec<SocketAddr>, String> {
    let trimmed = host_input.trim();
    if trimmed.is_empty() {
        return Err("Target IP address or hostname cannot be empty.".to_string());
    }

    // Build `host:port` string cleanly for IPv4, bracketed IPv6, bare IPv6, and hostnames
    let lookup_str = if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            trimmed.to_string()
        } else {
            format!("{trimmed}:{default_port}")
        }
    } else if trimmed.parse::<Ipv6Addr>().is_ok() {
        format!("[{trimmed}]:{default_port}")
    } else if trimmed.matches(':').count() == 1 {
        trimmed.to_string()
    } else if trimmed.contains(':') {
        // Bare IPv6 with optional scope id (e.g. fe80::1%12)
        format!("[{trimmed}]:{default_port}")
    } else {
        format!("{trimmed}:{default_port}")
    };

    let resolved: Vec<SocketAddr> = lookup_str
        .to_socket_addrs()
        .map_err(|e| format!("Could not resolve '{trimmed}': {e}"))?
        .collect();

    if resolved.is_empty() {
        return Err(format!("'{trimmed}' resolved to no network addresses."));
    }

    let mut v6_addrs: Vec<SocketAddr> = Vec::new();
    let mut v4_addrs: Vec<SocketAddr> = Vec::new();
    for addr in resolved {
        if addr.is_ipv6() {
            if !v6_addrs.contains(&addr) {
                v6_addrs.push(addr);
            }
        } else if !v4_addrs.contains(&addr) {
            v4_addrs.push(addr);
        }
    }

    let out = match pref {
        IpPreference::Ipv6Only => {
            if v6_addrs.is_empty() {
                return Err(format!(
                    "'{trimmed}' has no IPv6 (AAAA) address, and IPv6-Only mode is selected."
                ));
            }
            v6_addrs
        }
        IpPreference::Ipv4Only => {
            if v4_addrs.is_empty() {
                return Err(format!(
                    "'{trimmed}' has no IPv4 (A) address, and IPv4-Only mode is selected."
                ));
            }
            v4_addrs
        }
        IpPreference::AutoDualStack => {
            // RFC 8305 Happy Eyeballs order: IPv6 candidates first, then IPv4 fallback
            let mut combined = v6_addrs;
            combined.extend(v4_addrs);
            combined
        }
    };

    Ok(out)
}

// ============================================================================
// HOST (SENDER) SESSION ENGINE
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn run_host_session(
    cfg: AppConfig,
    password: Zeroizing<String>,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ConnectionState>>,
    banner: Arc<Mutex<Option<StatusBanner>>>,
    logs: Arc<Mutex<VecDeque<LogEntry>>>,
    telemetry: Arc<SharedTelemetry>,
    dsp_state: Arc<SharedDspState>,
) {
    // 1. Resolve target (IPv6 / IPv4 / DDNS)
    set_state(
        &state,
        ConnectionState::Handshaking {
            detail: format!("Resolving {}...", cfg.target_host),
        },
    );

    let candidates = match resolve_target_candidates(&cfg.target_host, cfg.port, cfg.ip_preference)
    {
        Ok(list) => list,
        Err(e) => {
            emit_banner(&banner, &logs, BannerLevel::Error, e);
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    // 2. Bind appropriate tuned UDP socket (dual-stack when both families may be probed)
    let has_v6 = candidates.iter().any(|a| a.is_ipv6());
    let has_v4 = candidates.iter().any(|a| a.is_ipv4());
    let sock_pref = if has_v6 && has_v4 {
        IpPreference::AutoDualStack
    } else if has_v6 {
        IpPreference::Ipv6Only
    } else {
        IpPreference::Ipv4Only
    };

    let (socket, socket_is_v6, _) = match create_low_latency_udp_socket(0, sock_pref) {
        Ok(s) => s,
        Err(e) => {
            emit_banner(&banner, &logs, BannerLevel::Error, e);
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    let probe_targets: Vec<SocketAddr> = candidates
        .iter()
        .filter_map(|&a| adapt_target_for_socket(a, socket_is_v6))
        .collect();

    if probe_targets.is_empty() {
        emit_banner(
            &banner,
            &logs,
            BannerLevel::Error,
            "Target requires IPv6, but IPv6 networking is unavailable on this host.",
        );
        set_state(&state, ConnectionState::Disconnected);
        return;
    }

    let primary_display = format_peer(probe_targets[0]);

    let channels = cfg.channels();
    let is_tailscale = crate::tailscale::is_tailscale_target(&cfg.target_host)
        || probe_targets
            .iter()
            .any(|a| crate::tailscale::is_tailscale_ip(normalize_ip(a.ip())));

    // Tailscale WireGuard MTU is 1280 bytes: cap PCM16 packet payload <= 1024 bytes
    // (256 stereo or 512 mono) to prevent UDP fragmentation & packet loss over Tailscale.
    let mut frame_samples = cfg.effective_frame_samples();
    if is_tailscale && cfg.codec == CodecMode::Pcm16 && frame_samples * channels as usize * 2 > 1024
    {
        frame_samples = 256;
        push_log(
            &logs,
            BannerLevel::Info,
            "Tailscale MTU optimization: capped PCM16 stereo block to 256 samples to avoid 1280B WireGuard fragmentation.".to_string(),
        );
    }

    let audio_cfg = HandshakeAudioConfig {
        sample_rate: cfg.sample_rate,
        channels,
        frame_size: frame_samples as u16,
        codec_id: cfg.codec.id(),
    };

    // 3. Challenge-Response Authenticated Handshake (with UDP Happy Eyeballs across IPv6/IPv4)
    set_state(
        &state,
        ConnectionState::Handshaking {
            detail: format!("Handshaking with {primary_display}..."),
        },
    );
    push_log(
        &logs,
        BannerLevel::Info,
        format!(
            "Initiating Argon2id + ChaCha20-Poly1305 handshake ({} candidate addr{})",
            probe_targets.len(),
            if probe_targets.len() == 1 { "" } else { "s" }
        ),
    );

    let host_nonce = handshake::random_bytes_16();
    let hello_pkt = handshake::build_hello(&host_nonce);

    let mut recv_buf = [0u8; 2048];
    let mut challenge_opt = None;
    let mut active_target: Option<SocketAddr> = None;

    let handshake_start = Instant::now();
    let handshake_deadline = handshake_start + Duration::from_secs(6);
    let mut last_send = Instant::now() - Duration::from_secs(1);

    while !stop.load(Ordering::Relaxed) && Instant::now() < handshake_deadline {
        if last_send.elapsed() >= Duration::from_millis(300) {
            // Send to primary (IPv6 first); after 150 ms Happy Eyeballs head-start, probe all candidates
            let probe_count = if handshake_start.elapsed() < Duration::from_millis(150) {
                1
            } else {
                probe_targets.len().min(4)
            };
            for &dst in &probe_targets[..probe_count] {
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
                    emit_banner(&banner, &logs, BannerLevel::Error, reason.message());
                    set_state(&state, ConnectionState::Disconnected);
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

    if stop.load(Ordering::Relaxed) {
        set_state(&state, ConnectionState::Disconnected);
        return;
    }

    let (Some(challenge), Some(target_addr)) = (challenge_opt, active_target) else {
        emit_banner(
            &banner,
            &logs,
            BannerLevel::Error,
            format!(
                "Handshake timed out waiting for {primary_display}. Verify the Client is listening and UDP port {} is allowed through router/OS firewalls.",
                probe_targets[0].port()
            ),
        );
        set_state(&state, ConnectionState::Disconnected);
        return;
    };

    let target_display = format_peer(target_addr);

    // Derive session key using Argon2id + server-provided random salt
    set_state(
        &state,
        ConnectionState::Handshaking {
            detail: "Deriving Argon2id session key...".to_string(),
        },
    );
    let session_key = match SessionKey::derive(password.as_str(), &challenge.salt) {
        Ok(k) => k,
        Err(e) => {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                format!("Key derivation failed: {e}"),
            );
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    let auth_req = match handshake::build_auth_response(
        &session_key,
        &host_nonce,
        &challenge.server_challenge,
        audio_cfg,
    ) {
        Ok(p) => p,
        Err(e) => {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                format!("Auth build failed: {e}"),
            );
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    let auth_deadline = Instant::now() + Duration::from_secs(5);
    let mut last_auth_send = Instant::now() - Duration::from_secs(1);
    let mut authenticated = false;

    while !stop.load(Ordering::Relaxed) && Instant::now() < auth_deadline {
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
                    telemetry.auth_failures.fetch_add(1, Ordering::Relaxed);
                    emit_banner(&banner, &logs, BannerLevel::Error, reason.message());
                    set_state(&state, ConnectionState::Disconnected);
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
        if !stop.load(Ordering::Relaxed) {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                "Authentication confirmation timed out.",
            );
        }
        set_state(&state, ConnectionState::Disconnected);
        return;
    }

    // Derive a unique per-session subkey bound to this handshake transcript
    let stream_key = match session_key.derive_session_subkey(
        &host_nonce,
        &challenge.server_challenge,
        &challenge.nonce_prefix,
    ) {
        Ok(k) => k,
        Err(e) => {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                format!("Session key derivation failed: {e}"),
            );
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };
    let cipher = SessionCipher::new(stream_key, challenge.nonce_prefix);

    // 4. Open Host Microphone Capture Stream
    let (capture_handle, mut audio_cons) = match start_host_capture(
        cfg.input_device.as_deref(),
        cfg.sample_rate,
        channels as usize,
        frame_samples,
        Arc::clone(&dsp_state),
    ) {
        Ok(pair) => pair,
        Err(e) => {
            // Notify peer cleanly so Client doesn't stall for 8s waiting for audio
            if let Ok(disc) = cipher.encrypt_control(PacketType::Disconnect, 1, b"NO_MIC") {
                for _ in 0..2 {
                    let _ = socket.send_to(&disc, target_addr);
                }
            }
            emit_banner(&banner, &logs, BannerLevel::Error, e.to_string());
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    // Initialize optional Opus encoder
    let mut opus_enc = if cfg.codec == CodecMode::Opus {
        match OpusEncoder::new(cfg.sample_rate as i32, channels as usize, Application::Voip) {
            Ok(mut enc) => {
                enc.bitrate_bps = if channels == 2 { 96_000 } else { 64_000 };
                Some(enc)
            }
            Err(e) => {
                emit_banner(
                    &banner,
                    &logs,
                    BannerLevel::Warning,
                    format!("Opus encoder init failed ({e:?}); falling back to PCM16."),
                );
                None
            }
        }
    } else {
        None
    };

    let active_codec = if opus_enc.is_some() {
        CodecMode::Opus
    } else {
        CodecMode::Pcm16
    };

    let fingerprint = cipher.fingerprint().to_string();

    set_state(
        &state,
        ConnectionState::EncryptedLive {
            peer: target_display.clone(),
            fingerprint: fingerprint.clone(),
            sample_rate: cfg.sample_rate,
            frame_samples,
            channels,
            codec: active_codec,
        },
    );
    emit_banner(
        &banner,
        &logs,
        BannerLevel::Success,
        format!(
            "Encrypted stream live to {target_display} ({} @ {} Hz, key {fingerprint})",
            capture_handle.device_name, capture_handle.hw_sample_rate
        ),
    );

    // 5. Real-Time Encrypted Streaming Loop
    let _ = socket.set_nonblocking(true);
    let samples_per_packet = frame_samples * channels as usize;
    let mut frame_f32 = vec![0.0f32; samples_per_packet];
    let mut payload_buf = vec![0u8; samples_per_packet * 2 + 64];
    let mut wire_buf = Vec::with_capacity(samples_per_packet * 2 + 64);

    let mut seq: u64 = 1;
    let mut ctrl_seq: u64 = 1;
    let mut last_pong_rx_seq: u64 = 0;
    let mut pending_pings: [(u64, u64); 4] = [(0, 0); 4];
    let mut pending_ping_idx: usize = 0;
    let session_start = Instant::now();
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    let mut last_pong = Instant::now();
    let mut last_rate_tick = Instant::now();
    let mut bytes_since_tick: u64 = 0;

    // Optional real-time local headphone monitor stream (never routes to virtual cables)
    let mut monitor_stream: Option<(crate::audio::AudioPlaybackHandle, ringbuf::HeapProd<f32>)> =
        None;
    let mut monitor_init_failed = false;

    while !stop.load(Ordering::Relaxed) {
        if capture_handle.device_disconnected.load(Ordering::Relaxed) {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                format!(
                    "Microphone '{}' was disconnected. Please reconnect and restart.",
                    capture_handle.device_name
                ),
            );
            break;
        }

        // Sync local headphone monitor stream with live toggle
        let want_monitor = dsp_state.monitor_enabled.load(Ordering::Relaxed);
        if want_monitor {
            if monitor_stream
                .as_ref()
                .is_some_and(|(h, _)| h.device_disconnected.load(Ordering::Relaxed))
            {
                monitor_stream = None;
            }
            if monitor_stream.is_none() && !monitor_init_failed {
                match start_host_monitor_playback(cfg.sample_rate, channels as usize, frame_samples)
                {
                    Ok(pair) => {
                        push_log(
                            &logs,
                            BannerLevel::Info,
                            format!(
                                "Local headphone monitor active on '{}'.",
                                pair.0.device_name
                            ),
                        );
                        monitor_stream = Some(pair);
                    }
                    Err(e) => {
                        monitor_init_failed = true;
                        push_log(
                            &logs,
                            BannerLevel::Warning,
                            format!("Local headphone monitor unavailable: {e}"),
                        );
                    }
                }
            }
        } else {
            if monitor_stream.is_some() {
                monitor_stream = None;
            }
            monitor_init_failed = false;
        }

        // Drain incoming control packets (Pong / Disconnect) with replay protection
        while let Ok((len, from)) = socket.recv_from(&mut recv_buf) {
            if from != target_addr {
                continue;
            }
            if let Ok((pkt_type, pseq, pt)) = cipher.decrypt_control(&recv_buf[..len]) {
                match pkt_type {
                    PacketType::Pong if pt.len() >= 8 => {
                        if pseq <= last_pong_rx_seq {
                            continue;
                        }
                        let sent_us = u64::from_le_bytes(pt[0..8].try_into().unwrap());
                        if !pending_pings
                            .iter()
                            .any(|&(s, ts)| s == pseq && ts == sent_us)
                        {
                            continue;
                        }
                        last_pong_rx_seq = pseq;
                        let now_us = session_start.elapsed().as_micros() as u64;
                        let rtt = now_us.saturating_sub(sent_us);
                        telemetry.rtt_us.store(rtt, Ordering::Relaxed);
                        last_pong = Instant::now();

                        let frame_ms = (frame_samples as f32 / cfg.sample_rate as f32) * 1000.0;
                        let est = frame_ms * (1.0 + cfg.jitter_target_packets as f32)
                            + (rtt as f32 / 2000.0);
                        telemetry.set_latency_ms(est);
                    }
                    PacketType::Disconnect => {
                        emit_banner(
                            &banner,
                            &logs,
                            BannerLevel::Info,
                            "Receiver closed the session cleanly.",
                        );
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    _ => {}
                }
            }
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        if last_ping.elapsed() >= Duration::from_secs(1) {
            let now_us = session_start.elapsed().as_micros() as u64;
            if let Ok(ping_pkt) =
                cipher.encrypt_control(PacketType::Ping, ctrl_seq, &now_us.to_le_bytes())
            {
                let _ = socket.send_to(&ping_pkt, target_addr);
                pending_pings[pending_ping_idx] = (ctrl_seq, now_us);
                pending_ping_idx = (pending_ping_idx + 1) % pending_pings.len();
                ctrl_seq = ctrl_seq.saturating_add(1);
            }
            last_ping = Instant::now();

            if last_pong.elapsed() > Duration::from_secs(8) {
                emit_banner(
                    &banner,
                    &logs,
                    BannerLevel::Warning,
                    "Connection to receiver timed out (no keepalive response).",
                );
                break;
            }
        }

        let dt = last_rate_tick.elapsed().as_secs_f32();
        if dt >= 1.0 {
            let kbps = (bytes_since_tick as f32 * 8.0) / (dt * 1000.0);
            telemetry.set_bitrate_kbps(kbps);
            bytes_since_tick = 0;
            last_rate_tick = Instant::now();
        }

        if audio_cons.occupied_len() >= samples_per_packet {
            let popped = audio_cons.pop_slice(&mut frame_f32);
            if popped < samples_per_packet {
                continue;
            }

            if let Some((ref mon_h, ref mut mon_prod)) = monitor_stream {
                if mon_prod.occupied_len() > samples_per_packet * 6 {
                    mon_h
                        .jitter
                        .skip_samples
                        .fetch_add(samples_per_packet * 3, Ordering::Relaxed);
                }
                let _ = mon_prod.push_slice(&frame_f32);
            }

            let payload_len = if let Some(ref mut enc) = opus_enc {
                match enc.encode(&frame_f32, frame_samples, &mut payload_buf) {
                    Ok(n) => n,
                    Err(_) => continue,
                }
            } else {
                let byte_len = samples_per_packet * 2;
                for (i, &s) in frame_f32.iter().enumerate() {
                    let q = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                    let b = q.to_le_bytes();
                    payload_buf[i * 2] = b[0];
                    payload_buf[i * 2 + 1] = b[1];
                }
                byte_len
            };

            let muted_flag = u8::from(dsp_state.is_effectively_muted());
            if cipher
                .encrypt_audio(
                    seq,
                    active_codec.id(),
                    channels,
                    muted_flag,
                    &payload_buf[..payload_len],
                    &mut wire_buf,
                )
                .is_ok()
            {
                if let Ok(sent) = socket.send_to(&wire_buf, target_addr) {
                    telemetry.packets_sent.fetch_add(1, Ordering::Relaxed);
                    bytes_since_tick = bytes_since_tick.saturating_add(sent as u64);
                }
                seq = seq.saturating_add(1);
            }
        } else {
            thread::sleep(Duration::from_micros(450));
        }
    }

    if let Ok(disc) = cipher.encrypt_control(PacketType::Disconnect, ctrl_seq, b"BYE!") {
        for _ in 0..3 {
            let _ = socket.send_to(&disc, target_addr);
        }
    }

    drop(monitor_stream);
    drop(cipher);
    drop(capture_handle);
    dsp_state.reset_meters();
    set_state(&state, ConnectionState::Disconnected);
}

// ============================================================================
// CLIENT (RECEIVER) SESSION ENGINE — DUAL-STACK IPv6 + IPv4
// ============================================================================

struct PendingChallenge {
    host_nonce: [u8; 16],
    server_challenge: [u8; 16],
    nonce_prefix: [u8; 4],
    created: Instant,
}

#[allow(clippy::too_many_arguments)]
fn run_client_session(
    cfg: AppConfig,
    password: Zeroizing<String>,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ConnectionState>>,
    banner: Arc<Mutex<Option<StatusBanner>>>,
    logs: Arc<Mutex<VecDeque<LogEntry>>>,
    telemetry: Arc<SharedTelemetry>,
    dsp_state: Arc<SharedDspState>,
) {
    // 1. Bind dual-stack IPv6 + IPv4 UDP listen socket (or respect user IP preference)
    let (socket, is_v6, is_dual_stack) =
        match create_low_latency_udp_socket(cfg.port, cfg.ip_preference) {
            Ok(s) => s,
            Err(e) => {
                emit_banner(&banner, &logs, BannerLevel::Error, e);
                set_state(&state, ConnectionState::Disconnected);
                return;
            }
        };

    // 2. Generate per-session random 16-byte salt & pre-derive Argon2id key once
    set_state(
        &state,
        ConnectionState::Handshaking {
            detail: "Preparing Argon2id session key...".to_string(),
        },
    );
    let mut session_salt = handshake::random_bytes_16();
    let mut listen_key = match SessionKey::derive(password.as_str(), &session_salt) {
        Ok(k) => k,
        Err(e) => {
            emit_banner(
                &banner,
                &logs,
                BannerLevel::Error,
                format!("Key derivation error: {e}"),
            );
            set_state(&state, ConnectionState::Disconnected);
            return;
        }
    };

    const MAX_PENDING_HANDSHAKES: usize = 256;
    const MAX_PENDING_PER_IP: usize = 4;
    let mut rate_limiter = AuthRateLimiter::default();
    let mut pending: HashMap<SocketAddr, PendingChallenge> = HashMap::new();
    let mut last_pending_prune = Instant::now();
    let mut recv_buf = [0u8; 4096];

    let stack_desc = if is_dual_stack {
        "IPv6 + IPv4 Dual-Stack [::]"
    } else if is_v6 {
        "IPv6-Only [::]"
    } else {
        "IPv4 0.0.0.0"
    };

    set_state(
        &state,
        ConnectionState::Listening {
            port: cfg.port,
            dual_stack: is_dual_stack,
        },
    );
    emit_banner(
        &banner,
        &logs,
        BannerLevel::Info,
        format!(
            "Listening on UDP:{} ({stack_desc}, key {}). Waiting for encrypted Host...",
            cfg.port,
            listen_key.fingerprint()
        ),
    );

    while !stop.load(Ordering::Relaxed) {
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

                // Bound pending handshake table globally and per source IP against UDP Hello floods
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

                let entry = pending.entry(src).or_insert_with(|| PendingChallenge {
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
                            for _ in 0..2 {
                                let _ = socket.send_to(ok_bytes, src);
                            }
                        }

                        // Derive a unique per-session 256-bit subkey instantaneously (no redundant Argon2id)
                        let Ok(stream_key) = listen_key.derive_session_subkey(
                            &host_nonce,
                            &server_challenge,
                            &nonce_prefix,
                        ) else {
                            continue;
                        };
                        let cipher = SessionCipher::new(stream_key, nonce_prefix);

                        run_client_active_stream(
                            &socket,
                            src,
                            &cfg,
                            audio_cfg,
                            cipher,
                            ok_pkt.as_deref(),
                            &stop,
                            &state,
                            &banner,
                            &logs,
                            &telemetry,
                            &dsp_state,
                        );

                        if !stop.load(Ordering::Relaxed) {
                            // Rotate per-session salt for the next incoming connection
                            let next_salt = handshake::random_bytes_16();
                            if let Ok(next_key) = SessionKey::derive(password.as_str(), &next_salt)
                            {
                                session_salt = next_salt;
                                listen_key = next_key;
                                pending.clear();
                            }
                            set_state(
                                &state,
                                ConnectionState::Listening {
                                    port: cfg.port,
                                    dual_stack: is_dual_stack,
                                },
                            );
                            dsp_state.reset_meters();
                        }
                    }
                    Err(_) => {
                        telemetry.auth_failures.fetch_add(1, Ordering::Relaxed);
                        let locked = rate_limiter.record_failure(norm_ip);
                        let reason = if locked {
                            AuthRejectReason::RateLimited
                        } else {
                            AuthRejectReason::WrongPassword
                        };
                        let rej = handshake::build_auth_reject(&pend.host_nonce, reason);
                        let _ = socket.send_to(&rej, src);
                        emit_banner(
                            &banner,
                            &logs,
                            BannerLevel::Warning,
                            format!(
                                "Rejected invalid password attempt from {norm_ip}{}",
                                if locked {
                                    " (rate-limited for 30s)"
                                } else {
                                    ""
                                }
                            ),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    drop(listen_key);
    dsp_state.reset_meters();
    set_state(&state, ConnectionState::Disconnected);
}

#[allow(clippy::too_many_arguments)]
fn run_client_active_stream(
    socket: &UdpSocket,
    peer: SocketAddr,
    cfg: &AppConfig,
    audio_cfg: HandshakeAudioConfig,
    cipher: SessionCipher,
    auth_ok_resend: Option<&[u8]>,
    stop: &Arc<AtomicBool>,
    state: &Arc<Mutex<ConnectionState>>,
    banner: &Arc<Mutex<Option<StatusBanner>>>,
    logs: &Arc<Mutex<VecDeque<LogEntry>>>,
    telemetry: &Arc<SharedTelemetry>,
    dsp_state: &Arc<SharedDspState>,
) {
    let sample_rate = audio_cfg.sample_rate.clamp(8000, 96000);
    let channels = (audio_cfg.channels as usize).clamp(1, 2);
    let frame_samples = (audio_cfg.frame_size as usize).clamp(64, 2048);
    let codec = CodecMode::from_id(audio_cfg.codec_id);
    let peer_display = format_peer(peer);

    let device = match crate::audio::resolve_output_device(cfg.output_device.as_deref()) {
        Ok(device) => device,
        Err(e) => {
            emit_banner(banner, logs, BannerLevel::Error, e.to_string());
            return;
        }
    };
    let (playback, mut audio_prod) = match start_client_playback(
        device,
        sample_rate,
        channels,
        frame_samples,
        cfg.jitter_target_packets,
        Arc::clone(dsp_state),
    ) {
        Ok(pair) => pair,
        Err(e) => {
            emit_banner(banner, logs, BannerLevel::Error, e.to_string());
            return;
        }
    };

    let mut opus_dec = if codec == CodecMode::Opus {
        OpusDecoder::new(sample_rate as i32, channels).ok()
    } else {
        None
    };

    let fingerprint = cipher.fingerprint().to_string();
    telemetry.reset_session(cfg.jitter_target_packets);

    set_state(
        state,
        ConnectionState::EncryptedLive {
            peer: peer_display.clone(),
            fingerprint: fingerprint.clone(),
            sample_rate,
            frame_samples,
            channels: channels as u8,
            codec,
        },
    );
    emit_banner(
        banner,
        logs,
        BannerLevel::Success,
        format!(
            "Encrypted Host connected from {peer_display} -> {} ({} Hz, key {fingerprint})",
            playback.device_name, playback.hw_sample_rate
        ),
    );

    let mut replay_window = ReplayWindow::new();
    let mut recv_buf = [0u8; 4096];
    let mut plaintext_buf = Vec::with_capacity(4096);
    let samples_per_packet = frame_samples * channels;
    let mut decode_f32 = vec![0.0f32; samples_per_packet.max(2048)];

    let stream_started = Instant::now();
    let mut last_packet_at = Instant::now();
    let mut last_rate_tick = Instant::now();
    let mut last_busy_reply = Instant::now() - Duration::from_secs(1);
    let mut bytes_since_tick: u64 = 0;
    let mut expected_next_seq: Option<u64> = None;

    let jitter_target = cfg.jitter_target_packets.clamp(2, 8);
    let mut last_request = None;

    while !stop.load(Ordering::Relaxed) {
        if playback.device_disconnected.load(Ordering::Relaxed) {
            emit_banner(
                banner,
                logs,
                BannerLevel::Error,
                format!("Output device '{}' was disconnected.", playback.device_name),
            );
            break;
        }

        let underruns = playback.jitter.underrun_count.load(Ordering::Relaxed);
        telemetry.underruns.store(underruns, Ordering::Relaxed);
        let fill_samples = playback.jitter.current_fill_samples.load(Ordering::Relaxed);
        let fill_pkts = fill_samples as f32 / samples_per_packet.max(1) as f32;
        telemetry.set_jitter_fill_packets(fill_pkts);

        let frame_ms = (frame_samples as f32 / sample_rate as f32) * 1000.0;
        telemetry.set_latency_ms(frame_ms * (1.0 + fill_pkts));

        let dt = last_rate_tick.elapsed().as_secs_f32();
        if dt >= 1.0 {
            let kbps = (bytes_since_tick as f32 * 8.0) / (dt * 1000.0);
            telemetry.set_bitrate_kbps(kbps);
            bytes_since_tick = 0;
            last_rate_tick = Instant::now();
        }

        if last_packet_at.elapsed() > Duration::from_secs(8) {
            emit_banner(
                banner,
                logs,
                BannerLevel::Info,
                format!("Host {peer_display} timed out. Listening for next connection..."),
            );
            break;
        }

        let Ok((len, src)) = socket.recv_from(&mut recv_buf) else {
            continue;
        };

        let pkt = &recv_buf[..len];
        if pkt.len() < 5 || pkt[0..4] != PROTOCOL_MAGIC {
            continue;
        }

        if src != peer {
            // Inform another Host trying to connect that this Receiver is already busy (rate-limited)
            if pkt[4] == PacketType::Hello as u8
                && last_busy_reply.elapsed() >= Duration::from_millis(250)
            {
                if let Ok(hn) = handshake::parse_hello(pkt) {
                    let rej = handshake::build_auth_reject(&hn, AuthRejectReason::SessionBusy);
                    let _ = socket.send_to(&rej, src);
                    last_busy_reply = Instant::now();
                }
            }
            continue;
        }

        match PacketType::from_u8(pkt[4]) {
            Some(PacketType::AuthResponse) => {
                // If initial AuthOk packets were lost over UDP, retransmit AuthOk during startup window
                if stream_started.elapsed() <= Duration::from_secs(4) {
                    if let Some(ok_bytes) = auth_ok_resend {
                        let _ = socket.send_to(ok_bytes, peer);
                    }
                }
            }
            Some(PacketType::Audio) => {
                let Ok(hdr) = SessionCipher::peek_audio_header(pkt) else {
                    continue;
                };

                if replay_window.check(hdr.seq) != ReplayCheck::Accept {
                    telemetry.replay_rejected.fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                let Ok(verified_hdr) = cipher.decrypt_audio_into(pkt, &mut plaintext_buf) else {
                    continue;
                };

                replay_window.commit(verified_hdr.seq);
                last_packet_at = Instant::now();
                telemetry.packets_received.fetch_add(1, Ordering::Relaxed);
                bytes_since_tick = bytes_since_tick.saturating_add(len as u64);

                if let Some(exp) = expected_next_seq {
                    if verified_hdr.seq > exp {
                        let gap = (verified_hdr.seq - exp).min(64);
                        telemetry.packets_lost.fetch_add(gap, Ordering::Relaxed);
                        expected_next_seq = Some(verified_hdr.seq + 1);
                    } else if verified_hdr.seq == exp {
                        expected_next_seq = Some(exp + 1);
                    }
                } else {
                    expected_next_seq = Some(verified_hdr.seq + 1);
                }

                let decoded_samples = if verified_hdr.codec_id == CodecMode::Opus.id() {
                    if let Some(ref mut dec) = opus_dec {
                        match dec.decode(&plaintext_buf, frame_samples, &mut decode_f32) {
                            Ok(frames) => frames * channels,
                            Err(_) => continue,
                        }
                    } else {
                        continue;
                    }
                } else {
                    let count = (plaintext_buf.len() / 2).min(decode_f32.len());
                    for i in 0..count {
                        let sample =
                            i16::from_le_bytes([plaintext_buf[i * 2], plaintext_buf[i * 2 + 1]]);
                        decode_f32[i] = sample as f32 / 32768.0;
                    }
                    count
                };

                let occupied = audio_prod.occupied_len();
                if occupied + decoded_samples > (jitter_target * 2 + 2) * samples_per_packet {
                    let excess = (occupied + decoded_samples)
                        .saturating_sub(jitter_target * samples_per_packet);
                    playback
                        .jitter
                        .skip_samples
                        .fetch_add(excess, Ordering::Relaxed);
                    telemetry.overflow_drops.fetch_add(1, Ordering::Relaxed);
                }

                let _ = audio_prod.push_slice(&decode_f32[..decoded_samples]);
            }
            Some(PacketType::Ping) => {
                if let Ok((PacketType::Ping, pseq, pt)) = cipher.decrypt_control(pkt) {
                    last_packet_at = Instant::now();
                    if last_request.is_some_and(|last| pseq <= last) {
                        continue;
                    }
                    last_request = Some(pseq);
                    if let Ok(pong) = cipher.encrypt_control(PacketType::Pong, pseq, &pt) {
                        let _ = socket.send_to(&pong, peer);
                    }
                }
            }
            Some(PacketType::Disconnect) if cipher.decrypt_control(pkt).is_ok() => {
                emit_banner(
                    banner,
                    logs,
                    BannerLevel::Info,
                    format!(
                        "Host {peer_display} disconnected cleanly. Listening for next connection..."
                    ),
                );
                break;
            }
            _ => {}
        }
    }

    drop(playback);
    drop(cipher);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_ipv6_and_ipv4_literals() {
        let bare_v6 =
            resolve_target_candidates("2001:db8::42", 48000, IpPreference::AutoDualStack).unwrap();
        assert_eq!(bare_v6[0], "[2001:db8::42]:48000".parse().unwrap());

        let bracketed =
            resolve_target_candidates("[::1]:49123", 48000, IpPreference::Ipv6Only).unwrap();
        assert_eq!(bracketed[0], "[::1]:49123".parse().unwrap());

        let v4 = resolve_target_candidates("127.0.0.1", 48000, IpPreference::Ipv4Only).unwrap();
        assert_eq!(v4[0], "127.0.0.1:48000".parse().unwrap());

        // Mismatched IP preference returns a clear error
        assert!(resolve_target_candidates("127.0.0.1", 48000, IpPreference::Ipv6Only).is_err());
        assert!(resolve_target_candidates("::1", 48000, IpPreference::Ipv4Only).is_err());
    }

    #[test]
    fn dual_stack_socket_receives_both_ipv6_and_ipv4() {
        let (server, is_v6, is_dual) =
            create_low_latency_udp_socket(0, IpPreference::AutoDualStack).unwrap();
        let port = server.local_addr().unwrap().port();
        server
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();

        if is_v6 {
            // Send over native IPv6 loopback
            let (c6, _, _) = create_low_latency_udp_socket(0, IpPreference::Ipv6Only).unwrap();
            let dst6: SocketAddr = format!("[::1]:{port}").parse().unwrap();
            c6.send_to(b"hello-v6", dst6).unwrap();

            let mut buf = [0u8; 32];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"hello-v6");
            assert!(from.is_ipv6());
        }

        if is_dual {
            // Send over IPv4 loopback into the exact same dual-stack IPv6 socket
            let (c4, _, _) = create_low_latency_udp_socket(0, IpPreference::Ipv4Only).unwrap();
            let dst4: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            c4.send_to(b"hello-v4", dst4).unwrap();

            let mut buf = [0u8; 32];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"hello-v4");
            assert_eq!(
                normalize_ip(from.ip()),
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            );
        }
    }
}
