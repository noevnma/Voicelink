pub mod icons;
pub mod p2p_page;
pub mod pages;
pub mod theme;
pub mod widgets;

use crate::audio::{
    list_input_devices, list_output_devices, play_output_test_ping, AudioDeviceInfo,
};
use crate::config::{
    delete_saved_password, load_saved_password, save_password, AppConfig, AppMode, CodecMode,
    ThemeMode, UiMode, VoicePreset,
};
use crate::discovery::LanDiscovery;
use crate::dsp::{ChannelMeterSnapshot, SharedDspState, SCOPE_LEN};
use crate::network::{BannerLevel, ConnectionState, SessionManager};
use crate::p2p_call::{GlobalHotkeyEngine, P2pCallManager, P2pCallState};
use crate::tailscale::TailscaleManager;
use crate::ui::icons::{icon_widget, paint_icon, FluentIcon};
use crate::ui::p2p_page::P2pUiState;
use crate::ui::theme::{
    apply_studio_theme, icon_button, install_studio_fonts, segmented_control, studio_banner,
    StudioPalette,
};
use crate::ui::widgets::status_pill;
use crate::upnp::UpnpManager;
use egui::{
    Align, Color32, CornerRadius, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind,
    Vec2,
};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(any(windows, target_os = "macos"))]
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
#[cfg(any(windows, target_os = "macos"))]
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavPage {
    Mixer,
    VoiceFx,
    AudioDevices,
    Connection,
    Security,
    Diagnostics,
}

impl NavPage {
    const ALL: [(NavPage, &'static str, FluentIcon); 6] = [
        (NavPage::Mixer, "Mixer", FluentIcon::Mixer),
        (NavPage::VoiceFx, "Voice FX", FluentIcon::Sliders),
        (
            NavPage::AudioDevices,
            "Audio Devices",
            FluentIcon::Microphone,
        ),
        (NavPage::Connection, "Connection", FluentIcon::Globe),
        (NavPage::Security, "Security", FluentIcon::ShieldLock),
        (NavPage::Diagnostics, "Diagnostics", FluentIcon::Activity),
    ];
}

pub struct VoiceLinkApp {
    pub config: AppConfig,
    pub password: Zeroizing<String>,
    pub show_password: bool,
    pub page: NavPage,

    pub dsp_state: Arc<SharedDspState>,
    pub session: SessionManager,
    pub p2p_call: P2pCallManager,
    pub p2p_ui: P2pUiState,
    pub p2p_hotkeys: GlobalHotkeyEngine,
    pub upnp: UpnpManager,
    pub discovery: LanDiscovery,
    pub tailscale: TailscaleManager,

    pub input_devices: Vec<AudioDeviceInfo>,
    pub output_devices: Vec<AudioDeviceInfo>,
    pub ping_in_progress: Arc<AtomicBool>,
    ping_result: Arc<Mutex<Option<(BannerLevel, String)>>>,

    // Smoothed 3-channel metering + waveform scope
    pub meters_smooth: ChannelMeterSnapshot,
    pub meters_peak: ChannelMeterSnapshot,
    pub clip_hold_in: f32,
    pub clip_hold_tx: f32,
    pub clip_hold_out: f32,
    pub scope_samples: [f32; SCOPE_LEN],

    pub latency_history: VecDeque<f32>,
    last_history_tick: Instant,
    last_frame: Instant,

    // Cached theme palette & debounced config disk writes
    applied_theme: Option<ThemeMode>,
    cached_palette: StudioPalette,
    config_dirty_since: Cell<Option<Instant>>,

    // Native tray handle + Win32 HWND for bulletproof Hide/Restore from Tray
    #[cfg(any(windows, target_os = "macos"))]
    _tray_icon: Option<TrayIcon>,
    #[cfg(any(windows, target_os = "macos"))]
    tray_thread: Option<std::thread::JoinHandle<()>>,
    tray_stop: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
    p2p_active_flag: Arc<AtomicBool>,
    #[cfg(windows)]
    win_hwnd: Option<isize>,
}

impl VoiceLinkApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_studio_fonts(&cc.egui_ctx);

        let config = AppConfig::load();
        let dsp_state = Arc::new(SharedDspState::default());
        dsp_state.sync_from_config(&config);

        let session = SessionManager::new(Arc::clone(&dsp_state));
        let p2p_call = P2pCallManager::new();
        p2p_call.live.sync_from_config(&config.p2p_call);
        let p2p_ui = P2pUiState::new(config.p2p_call.port);
        let p2p_hotkeys = GlobalHotkeyEngine::default();

        let mut password = Zeroizing::new(String::new());
        if config.remember_password {
            match load_saved_password() {
                Ok(Some(pw)) => {
                    *password = pw;
                }
                Ok(None) => {}
                Err(e) => {
                    session.set_banner(BannerLevel::Warning, e);
                }
            }
        }

        let input_devices = list_input_devices();
        let output_devices = list_output_devices();

        #[cfg(windows)]
        let win_hwnd = extract_win32_hwnd(cc);

        let tray_stop = Arc::new(AtomicBool::new(false));
        let quit_requested = Arc::new(AtomicBool::new(false));
        let p2p_active_flag = Arc::new(AtomicBool::new(false));

        #[cfg(any(windows, target_os = "macos"))]
        let (tray_icon, tray_thread) = match setup_system_tray(
            cc.egui_ctx.clone(),
            Arc::clone(&dsp_state),
            Arc::clone(&p2p_call.live),
            Arc::clone(&p2p_active_flag),
            Arc::clone(&tray_stop),
            Arc::clone(&quit_requested),
            #[cfg(windows)]
            win_hwnd,
        ) {
            Some((icon, handle)) => (Some(icon), Some(handle)),
            None => (None, None),
        };

        let mut latency_history = VecDeque::with_capacity(64);
        for _ in 0..40 {
            latency_history.push_back(0.0);
        }

        let initial_palette = apply_studio_theme(&cc.egui_ctx, config.theme);
        let initial_theme = config.theme;

        let mut app = Self {
            config,
            password,
            show_password: false,
            page: NavPage::Mixer,
            dsp_state,
            session,
            p2p_call,
            p2p_ui,
            p2p_hotkeys,
            upnp: UpnpManager::new(),
            discovery: LanDiscovery::new(),
            tailscale: TailscaleManager::new(),
            input_devices,
            output_devices,
            ping_in_progress: Arc::new(AtomicBool::new(false)),
            ping_result: Arc::new(Mutex::new(None)),
            meters_smooth: ChannelMeterSnapshot::default(),
            meters_peak: ChannelMeterSnapshot::default(),
            clip_hold_in: 0.0,
            clip_hold_tx: 0.0,
            clip_hold_out: 0.0,
            scope_samples: [0.0; SCOPE_LEN],
            latency_history,
            last_history_tick: Instant::now(),
            last_frame: Instant::now(),
            applied_theme: Some(initial_theme),
            cached_palette: initial_palette,
            config_dirty_since: Cell::new(None),
            #[cfg(any(windows, target_os = "macos"))]
            _tray_icon: tray_icon,
            #[cfg(any(windows, target_os = "macos"))]
            tray_thread,
            tray_stop,
            quit_requested,
            p2p_active_flag,
            #[cfg(windows)]
            win_hwnd,
        };

        app.sync_discovery_state();
        app
    }

    pub fn refresh_audio_devices(&mut self) {
        self.input_devices = list_input_devices();
        self.output_devices = list_output_devices();
    }

    pub fn native_hwnd(&self) -> Option<usize> {
        #[cfg(windows)]
        {
            self.win_hwnd.map(|h| h as usize)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Mark configuration dirty; flushed to disk after a short debounce so dragging
    /// sliders/faders never rewrites `config.toml` every frame.
    pub fn save_config_quiet(&self) {
        self.config_dirty_since.set(Some(Instant::now()));
    }

    pub fn flush_config_now(&self) {
        self.config_dirty_since.set(None);
        let _ = self.config.save();
    }

    pub fn sync_password_to_keyring(&self) {
        if self.config.remember_password {
            if !self.password.is_empty() {
                if let Err(e) = save_password(self.password.as_str()) {
                    self.session.set_banner(BannerLevel::Warning, e);
                }
            }
        } else if let Err(e) = delete_saved_password() {
            self.session.set_banner(BannerLevel::Warning, e);
        }
    }

    pub fn apply_preset(&mut self, preset: VoicePreset) {
        self.config.apply_preset(preset);
        self.dsp_state.sync_from_config(&self.config);
        self.save_config_quiet();
    }

    pub fn set_mode(&mut self, mode: AppMode) {
        if self.config.mode == mode {
            return;
        }
        if self.session.is_running() {
            self.stop_session();
        }
        self.config.mode = mode;
        self.upnp.unmap_async();
        self.save_config_quiet();
        self.sync_discovery_state();
    }

    pub fn sync_discovery_state(&mut self) {
        if !self.config.lan_discovery_enabled {
            self.discovery.stop_browsing();
            self.discovery.stop_advertising();
            return;
        }

        match self.config.mode {
            AppMode::Host => {
                self.discovery.stop_advertising();
                self.discovery.start_browsing();
            }
            AppMode::Client => {
                self.discovery.stop_browsing();
                if self.session.is_running() {
                    self.discovery.start_advertising(self.config.port);
                } else {
                    self.discovery.stop_advertising();
                }
            }
        }
    }

    pub fn start_session(&mut self) {
        self.flush_config_now();
        if self.config.remember_password {
            self.sync_password_to_keyring();
        }

        if self.config.mode == AppMode::Client && self.config.upnp_enabled {
            self.upnp.map_udp_port_async(self.config.port);
        }

        self.session
            .start(self.config.clone(), self.password.as_str().to_string());

        if self.config.mode == AppMode::Client && self.config.lan_discovery_enabled {
            self.discovery.start_advertising(self.config.port);
        }
    }

    pub fn stop_session(&mut self) {
        self.session.stop();
        self.upnp.unmap_async();
        if self.config.mode == AppMode::Client {
            self.discovery.stop_advertising();
        }
    }

    /// Hide the main window cleanly into the Windows System Tray (restorable anytime via background tray thread!).
    #[cfg(any(windows, target_os = "macos"))]
    pub fn hide_to_tray(&self, ctx: &egui::Context) {
        #[cfg(windows)]
        if let Some(hwnd) = self.win_hwnd {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                    hwnd as _,
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            }
            ctx.request_repaint();
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    /// Play a short two-tone ping directly into the configured virtual mic output (e.g. VB-CABLE Input).
    pub fn trigger_virtual_mic_ping(&self) {
        if self.ping_in_progress.swap(true, Ordering::SeqCst) {
            return;
        }
        let device = self.config.output_device.clone();
        let dsp = Arc::clone(&self.dsp_state);
        let busy = Arc::clone(&self.ping_in_progress);
        let result_slot = Arc::clone(&self.ping_result);

        std::thread::spawn(move || {
            let outcome = match play_output_test_ping(device.as_deref(), Arc::clone(&dsp)) {
                Ok((name, true)) => (
                    BannerLevel::Success,
                    format!(
                        "Played test ping into '{name}'. Watch CABLE Output in Discord or Windows Sound Settings!"
                    ),
                ),
                Ok((name, false)) => (
                    BannerLevel::Warning,
                    format!(
                        "Played test ping into '{name}' (not a virtual cable). Pick 'CABLE Input' under Audio Devices."
                    ),
                ),
                Err(e) => (BannerLevel::Error, format!("VB-CABLE test failed: {e}")),
            };
            dsp.reset_meters();
            if let Ok(mut slot) = result_slot.lock() {
                *slot = Some(outcome);
            }
            busy.store(false, Ordering::SeqCst);
        });
    }

    fn poll_ptt(&self, _ctx: &egui::Context) {
        if !self.config.ptt_enabled {
            return;
        }
        #[cfg(not(windows))]
        {
            let pressed = _ctx.input(|i| i.focused && i.key_down(egui::Key::F9));
            self.dsp_state.ptt_pressed.store(pressed, Ordering::Relaxed);
        }
        #[cfg(windows)]
        {
            let vk = self.config.ptt_key.win_vk();
            let pressed = unsafe {
                (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk) as u16)
                    & 0x8000
                    != 0
            };
            self.dsp_state.ptt_pressed.store(pressed, Ordering::Relaxed);
        }
    }

    fn update_meters(&mut self, dt: f32) {
        let snap = self.dsp_state.read_channel_meters();
        self.dsp_state.read_scope(&mut self.scope_samples);

        let smooth_step = |cur: &mut f32, target: f32| {
            if target > *cur {
                *cur = target;
            } else {
                *cur = (*cur - dt * 1.45).max(target).max(0.0);
            }
        };
        let peak_step = |cur: &mut f32, target: f32| {
            if target >= *cur {
                *cur = target;
            } else {
                *cur = (*cur - dt * 0.45).max(0.0);
            }
        };

        smooth_step(&mut self.meters_smooth.in_rms, snap.in_rms);
        smooth_step(&mut self.meters_smooth.tx_rms, snap.tx_rms);
        smooth_step(&mut self.meters_smooth.out_rms, snap.out_rms);

        // Smooth GR bar decay
        if snap.comp_gr_db > self.meters_smooth.comp_gr_db {
            self.meters_smooth.comp_gr_db = snap.comp_gr_db;
        } else {
            self.meters_smooth.comp_gr_db = (self.meters_smooth.comp_gr_db - dt * 18.0).max(0.0);
        }
        self.meters_smooth.gate_open = snap.gate_open;

        peak_step(&mut self.meters_peak.in_peak, snap.in_peak);
        peak_step(&mut self.meters_peak.tx_peak, snap.tx_peak);
        peak_step(&mut self.meters_peak.out_peak, snap.out_peak);

        if snap.in_clip {
            self.clip_hold_in = 1.2;
        } else {
            self.clip_hold_in = (self.clip_hold_in - dt).max(0.0);
        }
        if snap.tx_clip {
            self.clip_hold_tx = 1.2;
        } else {
            self.clip_hold_tx = (self.clip_hold_tx - dt).max(0.0);
        }
        if snap.out_clip {
            self.clip_hold_out = 1.2;
        } else {
            self.clip_hold_out = (self.clip_hold_out - dt).max(0.0);
        }

        if self.last_history_tick.elapsed() >= Duration::from_millis(500) {
            self.last_history_tick = Instant::now();
            if self.latency_history.len() >= 60 {
                self.latency_history.pop_front();
            }
            let lat = if self.session.is_running() {
                self.session.telemetry.latency_ms()
            } else {
                0.0
            };
            self.latency_history.push_back(lat);
        }
    }

    fn cycle_theme(&mut self) {
        self.config.theme = match self.config.theme {
            ThemeMode::OledBlack => ThemeMode::DarkSlate,
            ThemeMode::DarkSlate => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::OledBlack,
        };
        self.save_config_quiet();
    }

    fn theme_meta(&self) -> (FluentIcon, &'static str) {
        match self.config.theme {
            ThemeMode::OledBlack => (FluentIcon::Contrast, "OLED"),
            ThemeMode::DarkSlate => (FluentIcon::Moon, "Slate"),
            ThemeMode::Light => (FluentIcon::Sun, "Light"),
        }
    }

    // ------------------------------------------------------------------------
    // TOP CONTROL BAR (Compact, Fixed 54px)
    // ------------------------------------------------------------------------
    fn render_top_bar(&mut self, ctx: &egui::Context, p: &StudioPalette) {
        let running = self.session.is_running();
        let state = self.session.state();

        egui::TopBottomPanel::top("studio_top_bar")
            .exact_height(54.0)
            .frame(
                Frame::new()
                    .fill(p.chrome_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .inner_margin(Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    // Left: Brand Badge + Simple/Studio Toggle (+ Host/Client & Preset in Studio)
                    Frame::new()
                        .fill(p.accent)
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::same(6))
                        .show(ui, |ui| {
                            icon_widget(ui, FluentIcon::Microphone, 15.0, Color32::WHITE);
                        });
                    ui.label(
                        RichText::new("VoiceLink")
                            .size(15.5)
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.add_space(6.0);

                    let mut ui_mode = self.config.ui_mode;
                    let p2p_tab_label = if self.p2p_call.is_active() {
                        "P2P Call • Live"
                    } else {
                        "P2P Call"
                    };
                    if segmented_control(
                        ui,
                        p,
                        &[
                            (UiMode::Simple, "Simple"),
                            (UiMode::Studio, "Studio"),
                            (UiMode::P2pCall, p2p_tab_label),
                        ],
                        &mut ui_mode,
                        true,
                    ) {
                        self.config.ui_mode = ui_mode;
                        self.save_config_quiet();
                    }

                    if self.config.ui_mode == UiMode::Studio {
                        ui.add_space(6.0);
                        let mut mode = self.config.mode;
                        if segmented_control(
                            ui,
                            p,
                            &[
                                (AppMode::Host, "Host (Send)"),
                                (AppMode::Client, "Client (Recv)"),
                            ],
                            &mut mode,
                            !running,
                        ) {
                            self.set_mode(mode);
                        }

                        ui.add_space(8.0);
                        egui::ComboBox::from_id_salt("top_preset_combo")
                            .selected_text(format!("Preset: {}", self.config.preset.label()))
                            .width(155.0)
                            .show_ui(ui, |ui| {
                                for preset in VoicePreset::SELECTABLE {
                                    if ui
                                        .selectable_label(
                                            self.config.preset == preset,
                                            preset.label(),
                                        )
                                        .clicked()
                                    {
                                        self.apply_preset(preset);
                                    }
                                }
                            });
                    }

                    // Right: Status Pill + Monitor Headphones + Master Mute + Theme + Hide to Tray
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Working Hide-to-Tray button
                        #[cfg(target_os = "linux")]
                        if icon_button(ui, p, FluentIcon::Tray, "", false)
                            .on_hover_text("Minimize VoiceLink")
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        #[cfg(any(windows, target_os = "macos"))]
                        if self._tray_icon.is_some()
                            && icon_button(ui, p, FluentIcon::Tray, "", false)
                                .on_hover_text("Hide to System Tray (click tray icon to restore)")
                                .clicked()
                        {
                            self.hide_to_tray(ctx);
                        }

                        // Subtle theme cycle icon
                        let (t_icon, t_name) = self.theme_meta();
                        if icon_button(ui, p, t_icon, "", false)
                            .on_hover_text(format!("Theme: {t_name} (click to switch)"))
                            .clicked()
                        {
                            self.cycle_theme();
                        }

                        if self.config.ui_mode == UiMode::P2pCall {
                            // Live P2P Call Status Pill
                            let (scol, stxt, pulsing) = match self.p2p_call.state() {
                                P2pCallState::Idle => (p.text_muted, "P2P Idle", false),
                                P2pCallState::Starting => (p.amber, "Starting", false),
                                P2pCallState::WaitingForPeer { .. } => {
                                    (p.accent, "Waiting for Peer", true)
                                }
                                P2pCallState::Connecting { .. } => (p.amber, "Connecting", true),
                                P2pCallState::InCall { .. } => (p.emerald, "In Call • E2EE", true),
                            };
                            status_pill(ui, p, scol, stxt, pulsing);
                        } else {
                            // Master Mute Button
                            let muted = self.dsp_state.muted.load(Ordering::Relaxed);
                            let mute_fill = if muted { p.rose_soft } else { p.surface_bg };
                            let mute_stroke = if muted { p.rose } else { p.border };
                            let mute_fg = if muted { p.rose } else { p.text_primary };
                            let mute_resp = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(if muted { "MUTED" } else { "Mute" })
                                            .size(11.8)
                                            .strong()
                                            .color(mute_fg),
                                    )
                                    .fill(mute_fill)
                                    .stroke(Stroke::new(1.0_f32, mute_stroke))
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(62.0, 28.0)),
                                )
                                .on_hover_text("Master Mute");
                            if mute_resp.clicked() {
                                self.dsp_state.muted.store(!muted, Ordering::Relaxed);
                            }

                            // Monitor Headphones Toggle
                            let mon = self.config.monitor_enabled;
                            if icon_button(ui, p, FluentIcon::Headphones, "", mon)
                                .on_hover_text(if mon {
                                    "Monitor Headphones: ON"
                                } else {
                                    "Monitor Headphones: OFF"
                                })
                                .clicked()
                            {
                                self.config.monitor_enabled = !mon;
                                self.dsp_state
                                    .monitor_enabled
                                    .store(self.config.monitor_enabled, Ordering::Relaxed);
                                self.save_config_quiet();
                            }

                            // Live Status Pill
                            let (scol, stxt, pulsing) = match &state {
                                ConnectionState::Disconnected => (p.text_muted, "Idle", false),
                                ConnectionState::Starting => (p.amber, "Starting", false),
                                ConnectionState::Listening { .. } => (p.accent, "Listening", false),
                                ConnectionState::Handshaking { .. } => {
                                    (p.amber, "Handshaking", false)
                                }
                                ConnectionState::EncryptedLive { .. } => {
                                    (p.emerald, "Encrypted & Live", true)
                                }
                            };
                            status_pill(ui, p, scol, stxt, pulsing);
                        }
                    });
                });
            });
    }

    // ------------------------------------------------------------------------
    // LEFT NAVIGATION RAIL (200px fixed, pinned bottom Start / Stop button)
    // ------------------------------------------------------------------------
    fn render_nav_rail(&mut self, ctx: &egui::Context, p: &StudioPalette) {
        let running = self.session.is_running();

        egui::SidePanel::left("studio_nav_rail")
            .resizable(false)
            .exact_width(200.0)
            .frame(
                Frame::new()
                    .fill(p.chrome_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .inner_margin(Margin::symmetric(12, 16)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;

                for (page, label, icon) in NavPage::ALL {
                    let active = self.page == page;
                    let desired = Vec2::new(ui.available_width(), 38.0);
                    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());

                    if resp.clicked() {
                        self.page = page;
                    }

                    let bg = if active {
                        p.card_bg
                    } else if resp.hovered() {
                        p.surface_bg
                    } else {
                        Color32::TRANSPARENT
                    };

                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, CornerRadius::same(7), bg);
                    }

                    if active {
                        let bar = Rect::from_min_size(
                            egui::pos2(rect.left() + 2.0, rect.center().y - 9.0),
                            Vec2::new(3.0, 18.0),
                        );
                        ui.painter()
                            .rect_filled(bar, CornerRadius::same(2), p.accent);
                    }

                    let ir = Rect::from_center_size(
                        egui::pos2(rect.left() + 22.0, rect.center().y),
                        Vec2::splat(16.0),
                    );
                    paint_icon(
                        ui.painter(),
                        ir,
                        icon,
                        if active {
                            p.accent
                        } else if resp.hovered() {
                            p.text_primary
                        } else {
                            p.text_muted
                        },
                    );

                    ui.painter().text(
                        egui::pos2(rect.left() + 42.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(13.2),
                        if active { p.text_primary } else { p.text_muted },
                    );
                }

                // Pinned Bottom: Full-Width Primary Start / Stop Button
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    let btn_w = ui.available_width();
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(btn_w, 40.0), Sense::click());

                    if ui.is_rect_visible(rect) {
                        let (fill, stroke, fg, icon, label) = if running {
                            let f = if resp.hovered() {
                                p.rose.gamma_multiply(0.24)
                            } else {
                                p.rose_soft
                            };
                            (
                                f,
                                Stroke::new(1.5_f32, p.rose),
                                p.rose,
                                FluentIcon::Stop,
                                match self.config.mode {
                                    AppMode::Host => "Stop Stream",
                                    AppMode::Client => "Stop Receiver",
                                },
                            )
                        } else {
                            let f = if resp.hovered() {
                                p.accent_hover
                            } else {
                                p.accent
                            };
                            (
                                f,
                                Stroke::NONE,
                                Color32::WHITE,
                                FluentIcon::Play,
                                match self.config.mode {
                                    AppMode::Host => "Start Stream",
                                    AppMode::Client => "Start Receiver",
                                },
                            )
                        };

                        ui.painter().rect(
                            rect,
                            CornerRadius::same(7),
                            fill,
                            stroke,
                            StrokeKind::Inside,
                        );

                        let galley = ui.painter().layout_no_wrap(
                            label.to_string(),
                            egui::FontId::proportional(13.2),
                            fg,
                        );
                        let icon_s = 13.5;
                        let total_w = icon_s + 8.0 + galley.size().x;
                        let sx = rect.center().x - total_w * 0.5;
                        let ir = Rect::from_center_size(
                            egui::pos2(sx + icon_s * 0.5, rect.center().y),
                            Vec2::splat(icon_s),
                        );
                        paint_icon(ui.painter(), ir, icon, fg);
                        ui.painter().galley(
                            egui::pos2(ir.right() + 8.0, rect.center().y - galley.size().y * 0.5),
                            galley,
                            fg,
                        );
                    }

                    if resp.clicked() {
                        if running {
                            self.stop_session();
                        } else {
                            self.start_session();
                        }
                    }
                });
            });
    }

    // ------------------------------------------------------------------------
    // SLIM LIVE FOOTER STRIP (28px, Tabular Monospace)
    // ------------------------------------------------------------------------
    fn render_footer(&self, ctx: &egui::Context, p: &StudioPalette) {
        let state = self.session.state();
        let t = &self.session.telemetry;

        egui::TopBottomPanel::bottom("studio_footer")
            .exact_height(28.0)
            .frame(
                Frame::new()
                    .fill(p.chrome_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .inner_margin(Margin::symmetric(16, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let is_live = matches!(state, ConnectionState::EncryptedLive { .. });
                    icon_widget(
                        ui,
                        if is_live {
                            FluentIcon::Lock
                        } else {
                            FluentIcon::ShieldLock
                        },
                        12.0,
                        if is_live { p.emerald } else { p.text_muted },
                    );

                    let codec_str = match self.config.codec {
                        CodecMode::Pcm16 => "PCM16",
                        CodecMode::Opus => "Opus",
                    };

                    let line = match &state {
                        ConnectionState::EncryptedLive {
                            sample_rate,
                            frame_samples,
                            codec,
                            ..
                        } => {
                            let c = match codec {
                                CodecMode::Pcm16 => "PCM16",
                                CodecMode::Opus => "Opus",
                            };
                            format!(
                                "{} kHz  •  {} smp  •  ~{:.1} ms  •  {:.0} kbps {}  •  ChaCha20",
                                sample_rate / 1000,
                                frame_samples,
                                t.latency_ms(),
                                t.bitrate_kbps(),
                                c
                            )
                        }
                        ConnectionState::Listening { port, dual_stack } => {
                            let stack = if *dual_stack { "IPv6+IPv4" } else { "UDP" };
                            format!(
                                "{} kHz  •  Listening {stack}:{port}  •  Argon2id + ChaCha20",
                                self.config.sample_rate / 1000
                            )
                        }
                        ConnectionState::Handshaking { detail } => detail.clone(),
                        ConnectionState::Starting => {
                            "Initializing audio & UDP socket...".to_string()
                        }
                        ConnectionState::Disconnected => format!(
                            "{} kHz  •  {} smp  •  Idle  •  {}  •  ChaCha20",
                            self.config.sample_rate / 1000,
                            self.config.effective_frame_samples(),
                            codec_str
                        ),
                    };

                    ui.label(
                        RichText::new(line)
                            .monospace()
                            .size(11.0)
                            .color(p.text_muted),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.dsp_state.is_effectively_muted() {
                            ui.label(
                                RichText::new("MASTER MUTED")
                                    .monospace()
                                    .size(10.5)
                                    .strong()
                                    .color(p.rose),
                            );
                        } else if is_live {
                            ui.label(
                                RichText::new(format!("RTT {:.1} ms", t.rtt_ms()))
                                    .monospace()
                                    .size(10.8)
                                    .color(p.text_muted),
                            );
                        }
                    });
                });
            });
    }
}

impl eframe::App for VoiceLinkApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.p2p_call.live.screen.set_repaint_ctx(ctx.clone());
        self.p2p_call.live.camera.set_repaint_ctx(ctx.clone());

        if self.quit_requested.load(Ordering::Relaxed) {
            self.p2p_call.mic_test.stop();
            self.p2p_call.leave_call();
            self.stop_session();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        // Intercept window close button when System Tray Background Mode is enabled
        #[cfg(any(windows, target_os = "macos"))]
        if ctx.input(|i| i.viewport().close_requested())
            && self.config.minimize_to_tray
            && self._tray_icon.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
            return;
        }

        // Flush debounced config saves once edits settle
        if let Some(since) = self.config_dirty_since.get() {
            if since.elapsed() >= Duration::from_millis(350) {
                self.flush_config_now();
            }
        }

        self.p2p_active_flag
            .store(self.p2p_call.is_active(), Ordering::Relaxed);

        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;

        self.update_meters(dt);
        if self.config.ui_mode != UiMode::P2pCall && self.p2p_call.mic_test.is_running() {
            self.p2p_call.mic_test.stop();
        }
        p2p_page::tick_p2p_ui(self, ctx, dt);

        if let Some((lvl, msg)) = self.ping_result.lock().ok().and_then(|mut s| s.take()) {
            self.session.set_banner(lvl, msg);
        }

        let video_live = self.p2p_call.live.screen.is_sharing()
            || self.p2p_call.live.screen.has_active_video_stage()
            || self.p2p_call.live.camera.is_capturing()
            || self.p2p_call.live.camera.latest_peer_frame().is_some();

        if video_live {
            ctx.request_repaint_after(Duration::from_millis(8));
        } else if self.session.is_running()
            || self.config.ptt_enabled
            || self.ping_in_progress.load(Ordering::Relaxed)
            || self.p2p_call.is_active()
            || self.p2p_call.mic_test.is_running()
            || self.p2p_ui.recording_hotkey.is_some()
            || self.config_dirty_since.get().is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(24));
        } else {
            ctx.request_repaint_after(Duration::from_millis(160));
        }

        // Only rebuild egui Visuals/Style when the user switches themes (not every frame!)
        if self.applied_theme != Some(self.config.theme) {
            self.cached_palette = apply_studio_theme(ctx, self.config.theme);
            self.applied_theme = Some(self.config.theme);
        }
        let palette = self.cached_palette;

        p2p_page::render_popout_stream_window(self, ctx, &palette);

        self.render_top_bar(ctx, &palette);
        if self.config.ui_mode != UiMode::P2pCall {
            self.render_footer(ctx, &palette);
        }
        if self.config.ui_mode == UiMode::Studio {
            self.render_nav_rail(ctx, &palette);
        }

        let central_margin = if self.config.ui_mode == UiMode::P2pCall {
            Margin::symmetric(20, 14)
        } else {
            Margin::symmetric(24, 20)
        };

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(palette.canvas_bg)
                    .inner_margin(central_margin),
            )
            .show(ctx, |ui| {
                if self.config.ui_mode == UiMode::P2pCall {
                    p2p_page::render_p2p_page(self, ui, &palette);
                } else {
                    if let Some(banner) = self.session.banner() {
                        if studio_banner(ui, &palette, &banner.level, &banner.message) {
                            self.session.clear_banner();
                        }
                        ui.add_space(12.0);
                    }

                    egui::ScrollArea::vertical()
                        .auto_shrink([false; 2])
                        .show(ui, |ui| {
                            if self.config.ui_mode == UiMode::Simple {
                                pages::render_simple_dashboard(self, ui, &palette);
                            } else {
                                match self.page {
                                    NavPage::Mixer => pages::render_mixer_page(self, ui, &palette),
                                    NavPage::VoiceFx => {
                                        pages::render_voice_fx_page(self, ui, &palette)
                                    }
                                    NavPage::AudioDevices => {
                                        pages::render_audio_devices_page(self, ui, &palette)
                                    }
                                    NavPage::Connection => {
                                        pages::render_connection_page(self, ui, &palette)
                                    }
                                    NavPage::Security => {
                                        pages::render_security_page(self, ui, &palette)
                                    }
                                    NavPage::Diagnostics => {
                                        pages::render_diagnostics_page(self, ui, &palette)
                                    }
                                }
                            }
                        });
                }
            });
        self.poll_ptt(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray_stop.store(true, Ordering::Relaxed);
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(handle) = self.tray_thread.take() {
            let _ = handle.join();
        }
        self.p2p_call.mic_test.stop();
        self.p2p_call.leave_call();
        self.stop_session();
        self.flush_config_now();
    }
}

#[cfg(windows)]
fn extract_win32_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = cc.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Set up native System Tray icon AND spawn a dedicated background listener thread so
/// tray clicks & menu items ALWAYS work even while the window is hidden (`SW_HIDE`).
#[cfg(any(windows, target_os = "macos"))]
fn setup_system_tray(
    egui_ctx: egui::Context,
    dsp_state: Arc<SharedDspState>,
    p2p_live: Arc<crate::p2p_call::P2pLiveState>,
    p2p_active: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    quit_flag: Arc<AtomicBool>,
    #[cfg(windows)] win_hwnd: Option<isize>,
) -> Option<(TrayIcon, std::thread::JoinHandle<()>)> {
    let menu = Menu::new();
    let show_item = MenuItem::new("Show VoiceLink", true, None);
    let mute_item = MenuItem::new("Toggle Master Mute", true, None);
    let quit_item = MenuItem::new("Exit VoiceLink", true, None);

    let show_id = show_item.id().clone();
    let mute_id = mute_item.id().clone();
    let quit_id = quit_item.id().clone();

    let _ = menu.append(&show_item);
    let _ = menu.append(&mute_item);
    let _ = menu.append(&quit_item);

    let icon = build_tray_rgba_icon()?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("VoiceLink — Encrypted Low-Latency Mic")
        .with_icon(icon)
        .build()
        .ok()?;

    let handle = std::thread::spawn(move || {
        let restore_window = || {
            #[cfg(windows)]
            if let Some(hwnd) = win_hwnd {
                unsafe {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
                    };
                    ShowWindow(hwnd as _, SW_SHOW);
                    if IsIconic(hwnd as _) != 0 {
                        ShowWindow(hwnd as _, SW_RESTORE);
                    }
                    SetForegroundWindow(hwnd as _);
                }
            }
            egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            egui_ctx.request_repaint();
        };

        while !stop_flag.load(Ordering::Relaxed) {
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                // Only restore on LEFT-click release or double-click so right-click menu never loses focus!
                if matches!(
                    ev,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                ) {
                    restore_window();
                }
            }

            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if ev.id == show_id {
                    restore_window();
                } else if ev.id == mute_id {
                    if p2p_active.load(Ordering::Relaxed) {
                        p2p_live.toggle_mute();
                    } else {
                        let cur = dsp_state.muted.load(Ordering::Relaxed);
                        dsp_state.muted.store(!cur, Ordering::Relaxed);
                    }
                    egui_ctx.request_repaint();
                } else if ev.id == quit_id {
                    quit_flag.store(true, Ordering::Relaxed);
                    restore_window();
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            }

            std::thread::sleep(Duration::from_millis(60));
        }
    });

    Some((tray_icon, handle))
}

#[cfg(any(windows, target_os = "macos"))]
fn build_tray_rgba_icon() -> Option<Icon> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            if dist <= 14.0 {
                let in_capsule = dx.abs() <= 3.5 && (-7.0..=2.0).contains(&dy);
                let in_stem = dx.abs() <= 1.2 && (2.0..=8.5).contains(&dy);
                let in_base = dx.abs() <= 5.0 && (7.5..=9.5).contains(&dy);
                if in_capsule || in_stem || in_base {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 59;
                    rgba[idx + 1] = 130;
                    rgba[idx + 2] = 246;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    Icon::from_rgba(rgba, size as u32, size as u32).ok()
}
