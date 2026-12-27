use crate::config::{AppMode, CodecMode, FrameSize, IpPreference, PttKey, UiMode, VoicePreset};
use crate::crypto::generate_passphrase;
use crate::dsp::{db_to_linear, linear_to_db};
use crate::network::{BannerLevel, ConnectionState};
use crate::ui::icons::{icon_widget, FluentIcon};
use crate::ui::theme::{
    card_divider, icon_button, section_label, segmented_control, setting_row, studio_card,
    StudioPalette,
};
use crate::ui::widgets::{
    gain_reduction_meter, rotary_knob, signal_chain_node, sparkline_graph, toggle_switch,
    vertical_fader, vertical_vu_meter, waveform_scope,
};
use crate::ui::VoiceLinkApp;
use crate::upnp::{UpnpManager, UpnpStatus};
use egui::{
    Align, Color32, CornerRadius, Frame, Id, Layout, Margin, RichText, Sense, Stroke, Ui, Vec2,
};
use std::sync::atomic::Ordering;

// ============================================================================
// SIMPLE MODE — ONE-SCREEN CLEAN DASHBOARD (ZERO MIXER CLUTTER)
// ============================================================================

pub fn render_simple_dashboard(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let running = app.session.is_running();
    let state = app.session.state();
    let eff_muted = app.dsp_state.is_effectively_muted();
    let ts = app.tailscale.snapshot();
    let lan_peers = app.discovery.discovered_peers();

    // Center a clean, spacious 700px max-width column on the OLED canvas
    let col_w = ui.available_width().min(720.0);
    let side_pad = ((ui.available_width() - col_w) * 0.5).max(0.0);

    ui.horizontal(|ui| {
        if side_pad > 0.0 {
            ui.add_space(side_pad);
        }
        ui.allocate_ui_with_layout(
            Vec2::new(col_w, 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.set_max_width(col_w);

                // Main Unified Simple Card
                studio_card(ui, p, |ui| {
                    // 1. Big clear Role Selector
                    setting_row(
                        ui,
                        p,
                        "What should this PC do?",
                        if app.config.mode == AppMode::Host {
                            "Captures this PC's microphone and sends it to the other PC"
                        } else {
                            "Receives audio and outputs it into VB-CABLE as a virtual mic"
                        },
                        250.0,
                        |ui, _| {
                            let mut mode = app.config.mode;
                            if segmented_control(
                                ui,
                                p,
                                &[
                                    (AppMode::Host, "Send My Mic"),
                                    (AppMode::Client, "Receive as Mic"),
                                ],
                                &mut mode,
                                !running,
                            ) {
                                app.set_mode(mode);
                            }
                        },
                    );

                    card_divider(ui, p);

                    // 2. Single Relevant Device Picker (Mic on Host, Virtual Mic on Client)
                    if app.config.mode == AppMode::Host {
                        setting_row(
                            ui,
                            p,
                            "Microphone",
                            "Physical mic to stream",
                            310.0,
                            |ui, w| {
                                if icon_button(ui, p, FluentIcon::Refresh, "", false)
                                    .on_hover_text("Refresh microphones")
                                    .clicked()
                                {
                                    app.refresh_audio_devices();
                                }
                                let selected = app
                                    .config
                                    .input_device
                                    .clone()
                                    .unwrap_or_else(|| "System Default Microphone".to_string());
                                ui.add_enabled_ui(!running, |ui| {
                                    egui::ComboBox::from_id_salt("simple_input_combo")
                                        .selected_text(selected)
                                        .width((w - 42.0).clamp(160.0, 265.0))
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(
                                                    app.config.input_device.is_none(),
                                                    "System Default Microphone",
                                                )
                                                .clicked()
                                            {
                                                app.config.input_device = None;
                                                app.save_config_quiet();
                                            }
                                            for dev in &app.input_devices {
                                                let label = if dev.is_default {
                                                    format!("{} (Default)", dev.name)
                                                } else {
                                                    dev.name.clone()
                                                };
                                                let is_sel = app.config.input_device.as_deref()
                                                    == Some(dev.name.as_str());
                                                if ui.selectable_label(is_sel, label).clicked() {
                                                    app.config.input_device =
                                                        Some(dev.name.clone());
                                                    app.save_config_quiet();
                                                }
                                            }
                                        });
                                });
                            },
                        );
                    } else {
                        let pinging = app.ping_in_progress.load(Ordering::Relaxed);
                        setting_row(
                            ui,
                            p,
                            "Virtual Mic Output",
                            "Select CABLE Input, then pick CABLE Output in Discord/OBS",
                            360.0,
                            |ui, w| {
                                ui.add_enabled_ui(!running && !pinging, |ui| {
                                    let lbl = if pinging { "Ping..." } else { "Test Ping" };
                                    if icon_button(ui, p, FluentIcon::Speaker, lbl, pinging)
                                        .on_hover_text("Play a chime into VB-CABLE to test routing")
                                        .clicked()
                                    {
                                        app.trigger_virtual_mic_ping();
                                    }
                                });
                                let selected = app
                                    .config
                                    .output_device
                                    .clone()
                                    .unwrap_or_else(|| "Auto-Detect VB-CABLE".to_string());
                                ui.add_enabled_ui(!running, |ui| {
                                    egui::ComboBox::from_id_salt("simple_output_combo")
                                        .selected_text(selected)
                                        .width((w - 110.0).clamp(150.0, 245.0))
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(
                                                    app.config.output_device.is_none(),
                                                    "Auto-Detect VB-CABLE",
                                                )
                                                .clicked()
                                            {
                                                app.config.output_device = None;
                                                app.save_config_quiet();
                                            }
                                            for dev in &app.output_devices {
                                                let label = if dev.is_virtual_cable {
                                                    format!("[Virtual] {}", dev.name)
                                                } else if dev.is_default {
                                                    format!("{} (Default)", dev.name)
                                                } else {
                                                    dev.name.clone()
                                                };
                                                let is_sel = app.config.output_device.as_deref()
                                                    == Some(dev.name.as_str());
                                                if ui.selectable_label(is_sel, label).clicked() {
                                                    app.config.output_device =
                                                        Some(dev.name.clone());
                                                    app.save_config_quiet();
                                                }
                                            }
                                        });
                                });
                            },
                        );

                        if !app.output_devices.iter().any(|d| d.is_virtual_cable) {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Tip: VB-CABLE not detected yet — install VB-CABLE (vb-audio.com/Cable) so apps see a virtual microphone.",
                                )
                                .size(11.3)
                                .color(p.amber),
                            );
                        }
                    }

                    card_divider(ui, p);

                    // 3. Connection (Host: Target IP + clickable peer chips | Client: Copyable IP)
                    if app.config.mode == AppMode::Host {
                        setting_row(
                            ui,
                            p,
                            "Other PC's Address",
                            "Tailscale IP, LAN IP, IPv6, or MagicDNS (*.ts.net)",
                            310.0,
                            |ui, w| {
                                ui.add_enabled(
                                    !running,
                                    egui::DragValue::new(&mut app.config.port)
                                        .range(1024..=65535)
                                        .prefix(":")
                                        .speed(1),
                                );
                                ui.add_enabled(
                                    !running,
                                    egui::TextEdit::singleline(&mut app.config.target_host)
                                        .desired_width((w - 75.0).clamp(150.0, 230.0))
                                        .hint_text("100.x.y.z or 192.168.1.x"),
                                );
                            },
                        );

                        // One-click Tailscale & LAN peer chips right below address
                        if (ts.running && !ts.peers.is_empty()) || !lan_peers.is_empty() {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                ui.label(
                                    RichText::new("Found:")
                                        .size(11.2)
                                        .color(p.text_muted),
                                );
                                for peer in &ts.peers {
                                    if let Some(ip4) = peer.ipv4 {
                                        let dot = if peer.online {
                                            p.emerald
                                        } else {
                                            p.text_muted
                                        };
                                        let txt = format!("{} ({ip4})", peer.hostname);
                                        if peer_chip(ui, p, dot, "TS", &txt, !running, None) {
                                            app.config.target_host = ip4.to_string();
                                            app.save_config_quiet();
                                        }
                                    }
                                }
                                for peer in &lan_peers {
                                    if let Some(v4) = peer.ipv4 {
                                        let txt = format!("{} ({v4})", peer.display_name);
                                        if peer_chip(ui, p, p.accent, "LAN", &txt, !running, None)
                                        {
                                            app.config.target_host = v4.to_string();
                                            app.config.port = peer.port;
                                            app.save_config_quiet();
                                        }
                                    }
                                }
                            });
                        }
                    } else {
                        let lan_ip = UpnpManager::local_lan_ip_string();
                        let primary_ip = ts
                            .self_ipv4
                            .map(|ip| (format!("{ip}"), "Tailscale IP (works anywhere)"))
                            .unwrap_or_else(|| (lan_ip.clone(), "LAN IP (same Wi-Fi/router)"));

                        setting_row(
                            ui,
                            p,
                            "Share This Address",
                            primary_ip.1,
                            310.0,
                            |ui, _| {
                                if icon_button(ui, p, FluentIcon::Copy, "Copy IP", false).clicked()
                                {
                                    ui.ctx().copy_text(primary_ip.0.clone());
                                    app.session.set_banner(
                                        BannerLevel::Info,
                                        format!("Copied {} to clipboard.", primary_ip.0),
                                    );
                                }
                                Frame::new()
                                    .fill(p.surface_bg)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(10, 5))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}:{}",
                                                primary_ip.0, app.config.port
                                            ))
                                            .monospace()
                                            .size(12.2)
                                            .strong()
                                            .color(p.emerald),
                                        );
                                    });
                            },
                        );
                    }

                    card_divider(ui, p);

                    // 4. Passphrase Row
                    setting_row(
                        ui,
                        p,
                        "Passphrase",
                        "Same secret password on both PCs (ChaCha20-Poly1305)",
                        310.0,
                        |ui, w| {
                            ui.add_enabled_ui(!running, |ui| {
                                if icon_button(ui, p, FluentIcon::Key, "", false)
                                    .on_hover_text("Generate strong passphrase & copy")
                                    .clicked()
                                {
                                    let pw = generate_passphrase();
                                    ui.ctx().copy_text(pw.clone());
                                    *app.password = pw;
                                    app.show_password = true;
                                    if app.config.remember_password {
                                        app.sync_password_to_keyring();
                                    }
                                    app.session.set_banner(
                                        BannerLevel::Info,
                                        "Generated passphrase and copied to clipboard.",
                                    );
                                }
                            });
                            let eye = if app.show_password {
                                FluentIcon::EyeOff
                            } else {
                                FluentIcon::Eye
                            };
                            if icon_button(ui, p, eye, "", false).clicked() {
                                app.show_password = !app.show_password;
                            }
                            let pw_resp = ui.add_enabled(
                                !running,
                                egui::TextEdit::singleline(&mut *app.password)
                                    .password(!app.show_password)
                                    .desired_width((w - 82.0).clamp(140.0, 225.0))
                                    .hint_text("Enter shared passphrase"),
                            );
                            if pw_resp.lost_focus() && app.config.remember_password {
                                app.sync_password_to_keyring();
                            }
                        },
                    );

                    card_divider(ui, p);

                    // 5. Simple Live Horizontal Audio Bar + Primary Start / Stop CTA
                    let active_rms = if app.config.mode == AppMode::Host {
                        app.meters_smooth.tx_rms.max(app.meters_smooth.in_rms)
                    } else {
                        app.meters_smooth.out_rms
                    };
                    let level_db = linear_to_db(active_rms).clamp(-60.0, 0.0);
                    let norm = if eff_muted {
                        0.0
                    } else {
                        ((level_db + 60.0) / 60.0).clamp(0.0, 1.0)
                    };

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if eff_muted {
                                "LEVEL (MUTED)"
                            } else {
                                "LIVE LEVEL"
                            })
                            .size(10.5)
                            .strong()
                            .color(if eff_muted { p.rose } else { p.text_muted }),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let db_txt = if eff_muted || level_db <= -59.5 {
                                "-∞ dB".to_string()
                            } else {
                                format!("{level_db:+.0} dB")
                            };
                            ui.label(
                                RichText::new(db_txt)
                                    .monospace()
                                    .size(11.0)
                                    .color(p.text_muted),
                            );
                        });
                    });
                    ui.add_space(4.0);
                    let bar_w = ui.available_width();
                    let (bar_rect, _) =
                        ui.allocate_exact_size(Vec2::new(bar_w, 12.0), Sense::hover());
                    ui.painter().rect(
                        bar_rect,
                        CornerRadius::same(6),
                        p.chrome_bg,
                        Stroke::new(1.0_f32, p.border),
                        egui::StrokeKind::Inside,
                    );
                    if norm > 0.01 {
                        let inner = bar_rect.shrink(2.0);
                        let col = if norm > 0.90 {
                            p.rose
                        } else if norm > 0.72 {
                            p.amber
                        } else {
                            p.emerald
                        };
                        let fill = egui::Rect::from_min_size(
                            inner.min,
                            Vec2::new(inner.width() * norm, inner.height()),
                        );
                        ui.painter()
                            .rect_filled(fill, CornerRadius::same(4), col);
                    }

                    ui.add_space(14.0);

                    // Big Clear Primary Start / Stop Button
                    ui.horizontal(|ui| {
                        let btn_w = 210.0;
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(btn_w, 40.0), Sense::click());
                        let (fill, stroke, fg, label) = if running {
                            (
                                if resp.hovered() {
                                    p.rose.gamma_multiply(0.24)
                                } else {
                                    p.rose_soft
                                },
                                Stroke::new(1.5_f32, p.rose),
                                p.rose,
                                match app.config.mode {
                                    AppMode::Host => "Stop Streaming",
                                    AppMode::Client => "Stop Receiver",
                                },
                            )
                        } else {
                            (
                                if resp.hovered() {
                                    p.accent_hover
                                } else {
                                    p.accent
                                },
                                Stroke::NONE,
                                Color32::WHITE,
                                match app.config.mode {
                                    AppMode::Host => "Start Streaming Mic",
                                    AppMode::Client => "Start Virtual Mic",
                                },
                            )
                        };
                        ui.painter().rect(
                            rect,
                            CornerRadius::same(8),
                            fill,
                            stroke,
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(13.5),
                            fg,
                        );
                        if resp.clicked() {
                            if running {
                                app.stop_session();
                            } else {
                                app.start_session();
                            }
                        }

                        ui.add_space(8.0);
                        if let ConnectionState::EncryptedLive { peer, .. } = &state {
                            ui.label(
                                RichText::new(format!("Live • {peer}"))
                                    .monospace()
                                    .size(11.5)
                                    .color(p.emerald),
                            );
                        } else if let ConnectionState::Handshaking { detail } = &state {
                            ui.spinner();
                            ui.label(RichText::new(detail).size(12.0).color(p.text_muted));
                        } else if let ConnectionState::Listening { port, .. } = &state {
                            ui.label(
                                RichText::new(format!("Waiting for Sender on UDP:{port}..."))
                                    .size(12.0)
                                    .color(p.accent),
                            );
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if toggle_switch(ui, p, &mut app.config.remember_password).changed() {
                                app.save_config_quiet();
                                app.sync_password_to_keyring();
                            }
                            ui.label(
                                RichText::new("Remember key")
                                    .size(11.5)
                                    .color(p.text_muted),
                            );
                        });
                    });
                });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Want Mixer faders, 3-Band EQ, Noise Gate, Compressor, or Diagnostics?")
                            .size(11.8)
                            .color(p.text_muted),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Open Studio Mode →")
                                    .size(11.8)
                                    .strong()
                                    .color(p.accent),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        app.config.ui_mode = UiMode::Studio;
                        app.save_config_quiet();
                    }
                });
            },
        );
    });
}

// ============================================================================
// PAGE 1 — MIXER (DEFAULT HOME CONSOLE)
// ============================================================================

pub fn render_mixer_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let eff_muted = app.dsp_state.is_effectively_muted();
    let out_muted = app.dsp_state.output_muted.load(Ordering::Relaxed);
    let state = app.session.state();

    // 1. Top Card: Smooth Real-Time Rolling Waveform Scope
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            section_label(ui, p, "Live Audio Scope");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let meta = match &state {
                    ConnectionState::EncryptedLive { peer, codec, .. } => {
                        let c = match codec {
                            CodecMode::Pcm16 => "PCM16",
                            CodecMode::Opus => "Opus 64k",
                        };
                        format!("{peer}  •  {c}")
                    }
                    ConnectionState::Listening { port, .. } => {
                        format!("Listening UDP:{port}")
                    }
                    _ => match app.config.mode {
                        AppMode::Host => app
                            .config
                            .input_device
                            .clone()
                            .unwrap_or_else(|| "System Default Microphone".to_string()),
                        AppMode::Client => app
                            .config
                            .output_device
                            .clone()
                            .unwrap_or_else(|| "Auto-Detect VB-CABLE Input".to_string()),
                    },
                };
                ui.label(
                    RichText::new(meta)
                        .monospace()
                        .size(11.0)
                        .color(p.text_muted),
                );
            });
        });
        ui.add_space(6.0);
        waveform_scope(ui, p, &app.scope_samples, eff_muted, 68.0);
    });

    ui.add_space(12.0);

    // 2. Main Section: 3 Equal Side-by-Side Vertical Channel Strips (strictly bounded, zero clipping)
    let mut in_db = linear_to_db(app.config.input_gain).clamp(-24.0, 12.0);
    let mut mic_muted = app.dsp_state.muted.load(Ordering::Relaxed);
    let in_lvl_db = linear_to_db(app.meters_smooth.in_rms).clamp(-60.0, 0.0);
    let in_pk_db = linear_to_db(app.meters_peak.in_peak).clamp(-60.0, 0.0);

    let mut tx_db = linear_to_db(app.config.tx_gain).clamp(-24.0, 12.0);
    let tx_lvl_db = linear_to_db(app.meters_smooth.tx_rms).clamp(-60.0, 0.0);
    let tx_pk_db = linear_to_db(app.meters_peak.tx_peak).clamp(-60.0, 0.0);

    let mut out_db = linear_to_db(app.config.output_gain).clamp(-24.0, 12.0);
    let out_lvl_db = linear_to_db(app.meters_smooth.out_rms).clamp(-60.0, 0.0);
    let out_pk_db = linear_to_db(app.meters_peak.out_peak).clamp(-60.0, 0.0);
    let pinging = app.ping_in_progress.load(Ordering::Relaxed);
    let running = app.session.is_running();

    let in_subtitle = if app.config.mode == AppMode::Host {
        "Host Mic (Pre-DSP)"
    } else {
        "Incoming Stream"
    };

    ui.columns(3, |cols| {
        // Strip A: Input
        channel_strip_card(
            &mut cols[0],
            p,
            "INPUT",
            in_subtitle,
            in_lvl_db,
            in_pk_db,
            app.clip_hold_in > 0.0,
            None,
            &mut in_db,
            "Gain",
            |ui| {
                ui.columns(2, |bcols| {
                    bcols[0].vertical_centered(|ui| {
                        if strip_pill_button(
                            ui,
                            p,
                            if mic_muted { "MUTED" } else { "MUTE" },
                            mic_muted,
                            p.rose,
                        )
                        .clicked()
                        {
                            mic_muted = !mic_muted;
                            app.dsp_state.muted.store(mic_muted, Ordering::Relaxed);
                        }
                    });
                    bcols[1].vertical_centered(|ui| {
                        let mut ptt = app.config.ptt_enabled;
                        if strip_pill_button(ui, p, "PTT", ptt, p.accent).clicked() {
                            ptt = !ptt;
                            app.config.ptt_enabled = ptt;
                            app.dsp_state.ptt_enabled.store(ptt, Ordering::Relaxed);
                            app.save_config_quiet();
                        }
                    });
                });
            },
        );

        // Strip B: Processed / TX
        channel_strip_card(
            &mut cols[1],
            p,
            "PROCESSED / TX",
            "Post-DSP + Comp GR",
            tx_lvl_db,
            tx_pk_db,
            app.clip_hold_tx > 0.0,
            Some(app.meters_smooth.comp_gr_db),
            &mut tx_db,
            "TX Trim",
            |ui| {
                let gate_txt = if app.config.gate_enabled {
                    if app.meters_smooth.gate_open {
                        "GATE OPEN"
                    } else {
                        "GATE CLOSED"
                    }
                } else {
                    "GATE BYPASS"
                };
                let gate_col = if !app.config.gate_enabled {
                    p.text_muted
                } else if app.meters_smooth.gate_open {
                    p.emerald
                } else {
                    p.amber
                };
                Frame::new()
                    .fill(p.surface_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (dr, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                            ui.painter().circle_filled(dr.center(), 3.2, gate_col);
                            ui.label(
                                RichText::new(gate_txt)
                                    .monospace()
                                    .size(10.0)
                                    .color(gate_col),
                            );
                        });
                    });
            },
        );

        // Strip C: Virtual Output
        channel_strip_card(
            &mut cols[2],
            p,
            "VIRTUAL OUTPUT",
            "CABLE Input / Virtual Mic",
            out_lvl_db,
            out_pk_db,
            app.clip_hold_out > 0.0,
            None,
            &mut out_db,
            "Out Trim",
            |ui| {
                ui.columns(2, |bcols| {
                    bcols[0].vertical_centered(|ui| {
                        let mut om = out_muted;
                        if strip_pill_button(ui, p, if om { "MUTED" } else { "MUTE" }, om, p.rose)
                            .clicked()
                        {
                            om = !om;
                            app.dsp_state.output_muted.store(om, Ordering::Relaxed);
                        }
                    });
                    bcols[1].vertical_centered(|ui| {
                        ui.add_enabled_ui(!running && !pinging, |ui| {
                            let lbl = if pinging { "PING..." } else { "TEST PING" };
                            if strip_pill_button(ui, p, lbl, pinging, p.accent)
                                .on_hover_text("Play a chime into CABLE Input to test VB-CABLE")
                                .clicked()
                            {
                                app.trigger_virtual_mic_ping();
                            }
                        });
                    });
                });
            },
        );
    });

    let new_in_lin = if in_db <= -23.8 {
        0.0
    } else {
        db_to_linear(in_db)
    };
    if (new_in_lin - app.config.input_gain).abs() > 0.002 {
        app.config.input_gain = new_in_lin;
        app.dsp_state.set_gain(new_in_lin);
        app.save_config_quiet();
    }

    let new_tx_lin = if tx_db <= -23.8 {
        0.0
    } else {
        db_to_linear(tx_db)
    };
    if (new_tx_lin - app.config.tx_gain).abs() > 0.002 {
        app.config.tx_gain = new_tx_lin;
        app.dsp_state.set_tx_gain(new_tx_lin);
        app.save_config_quiet();
    }

    let new_out_lin = if out_db <= -23.8 {
        0.0
    } else {
        db_to_linear(out_db)
    };
    if (new_out_lin - app.config.output_gain).abs() > 0.002 {
        app.config.output_gain = new_out_lin;
        app.dsp_state.set_output_gain(new_out_lin);
        app.save_config_quiet();
    }

    ui.add_space(14.0);

    // 3. Bottom Bar: Horizontal Clickable Signal Chain
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            section_label(ui, p, "Signal Chain (Click Modules to Toggle)");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Zero-Allocation Real-Time Pipeline")
                        .size(11.0)
                        .color(p.text_muted),
                );
            });
        });
        ui.add_space(8.0);

        let is_live = matches!(state, ConnectionState::EncryptedLive { .. });
        let mut always_on = true;

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

            signal_chain_node(ui, p, "Mic", &mut always_on, !eff_muted, false);
            chain_arrow(ui, p);

            if signal_chain_node(ui, p, "HPF", &mut app.config.hpf_enabled, true, true) {
                app.dsp_state
                    .hpf_enabled
                    .store(app.config.hpf_enabled, Ordering::Relaxed);
                app.config.preset = VoicePreset::Custom;
                app.save_config_quiet();
            }
            chain_arrow(ui, p);

            if signal_chain_node(
                ui,
                p,
                "Gate",
                &mut app.config.gate_enabled,
                app.meters_smooth.gate_open,
                true,
            ) {
                app.dsp_state
                    .gate_enabled
                    .store(app.config.gate_enabled, Ordering::Relaxed);
                app.config.preset = VoicePreset::Custom;
                app.save_config_quiet();
            }
            chain_arrow(ui, p);

            if signal_chain_node(ui, p, "EQ", &mut app.config.eq_enabled, true, true) {
                app.dsp_state
                    .eq_enabled
                    .store(app.config.eq_enabled, Ordering::Relaxed);
                app.config.preset = VoicePreset::Custom;
                app.save_config_quiet();
            }
            chain_arrow(ui, p);

            if signal_chain_node(
                ui,
                p,
                "Comp",
                &mut app.config.comp_enabled,
                app.meters_smooth.comp_gr_db > 0.3,
                true,
            ) {
                app.dsp_state
                    .comp_enabled
                    .store(app.config.comp_enabled, Ordering::Relaxed);
                app.config.preset = VoicePreset::Custom;
                app.save_config_quiet();
            }
            chain_arrow(ui, p);

            if signal_chain_node(
                ui,
                p,
                "Limiter",
                &mut app.config.limiter_enabled,
                true,
                true,
            ) {
                app.dsp_state
                    .limiter_enabled
                    .store(app.config.limiter_enabled, Ordering::Relaxed);
                app.config.preset = VoicePreset::Custom;
                app.save_config_quiet();
            }
            chain_arrow(ui, p);

            signal_chain_node(ui, p, "Encrypt", &mut always_on, is_live, false);
            chain_arrow(ui, p);

            signal_chain_node(ui, p, "UDP", &mut always_on, is_live, false);
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn channel_strip_card(
    ui: &mut Ui,
    p: &StudioPalette,
    title: &str,
    subtitle: &str,
    level_db: f32,
    peak_db: f32,
    clipping: bool,
    gr_db: Option<f32>,
    fader_db: &mut f32,
    fader_label: &str,
    footer_controls: impl FnOnce(&mut Ui),
) {
    let avail = ui.available_width();
    let inner_w = (avail - 24.0).max(160.0);
    Frame::new()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 12))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(title)
                        .size(11.5)
                        .strong()
                        .color(p.text_primary),
                );
                ui.label(RichText::new(subtitle).size(10.5).color(p.text_muted));
                ui.add_space(8.0);

                // Fixed-width centered horizontal meter + optional GR + fader (zero overflow!)
                let row_w = if gr_db.is_some() { 164.0 } else { 122.0 };
                ui.allocate_ui_with_layout(
                    Vec2::new(row_w, 178.0),
                    Layout::left_to_right(Align::TOP),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        vertical_vu_meter(ui, p, level_db, peak_db, clipping, 148.0);
                        if let Some(gr) = gr_db {
                            gain_reduction_meter(ui, p, gr, 128.0);
                        }
                        vertical_fader(
                            ui,
                            p,
                            fader_db,
                            -24.0..=12.0,
                            0.0,
                            fader_label,
                            "dB",
                            136.0,
                        );
                    },
                );

                ui.add_space(8.0);
                footer_controls(ui);
            });
        });
}

fn strip_pill_button(
    ui: &mut Ui,
    p: &StudioPalette,
    label: &str,
    active: bool,
    active_col: Color32,
) -> egui::Response {
    let fill = if active {
        active_col.gamma_multiply(0.20)
    } else {
        p.surface_bg
    };
    let border = if active { active_col } else { p.border };
    let fg = if active { active_col } else { p.text_muted };
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .monospace()
                .size(10.2)
                .strong()
                .color(fg),
        )
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(56.0, 24.0)),
    )
}

fn chain_arrow(ui: &mut Ui, p: &StudioPalette) {
    ui.label(RichText::new("→").size(12.0).color(p.text_muted));
}

// ============================================================================
// PAGE 2 — VOICE FX (PRO MODULAR DSP RACK — STRICT COLUMN GRID, ZERO CLIPPING)
// ============================================================================

pub fn render_voice_fx_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let gate_open = app.meters_smooth.gate_open;
    let comp_gr = app.meters_smooth.comp_gr_db;

    // Row 1: High-Pass Filter | Noise Gate
    ui.columns(2, |cols| {
        // Module 1: High-Pass Filter
        let mut hpf_on = app.config.hpf_enabled;
        if fx_rack_card(
            &mut cols[0],
            p,
            "High-Pass Filter",
            "2nd-order Butterworth rumble & AC hum cut",
            &mut hpf_on,
            |ui| {
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    if rotary_knob(
                        ui,
                        p,
                        &mut app.config.hpf_cutoff_hz,
                        60.0..=150.0,
                        85.0,
                        "Cutoff",
                        "Hz",
                        68.0,
                    ) {
                        app.dsp_state.set_hpf_cutoff_hz(app.config.hpf_cutoff_hz);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("Double-click knob to reset • Shift+drag for fine tune")
                            .size(10.5)
                            .color(p.text_muted),
                    );
                });
            },
        ) {
            app.config.hpf_enabled = hpf_on;
            app.dsp_state.hpf_enabled.store(hpf_on, Ordering::Relaxed);
            app.config.preset = VoicePreset::Custom;
            app.save_config_quiet();
        }

        // Module 2: Noise Gate
        let mut gate_on = app.config.gate_enabled;
        if fx_rack_card(
            &mut cols[1],
            p,
            "Noise Gate",
            "Hysteresis gate silences room & keyboard noise",
            &mut gate_on,
            |ui| {
                ui.add_space(10.0);
                ui.columns(3, |kcols| {
                    if rotary_knob(
                        &mut kcols[0],
                        p,
                        &mut app.config.gate_threshold_db,
                        -65.0..=-10.0,
                        -46.0,
                        "Threshold",
                        "dB",
                        64.0,
                    ) {
                        app.dsp_state
                            .set_gate_threshold_db(app.config.gate_threshold_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    if rotary_knob(
                        &mut kcols[1],
                        p,
                        &mut app.config.gate_release_ms,
                        20.0..=500.0,
                        140.0,
                        "Release",
                        "ms",
                        64.0,
                    ) {
                        app.dsp_state
                            .set_gate_release_ms(app.config.gate_release_ms);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    kcols[2].vertical_centered(|ui| {
                        ui.add_space(20.0);
                        let led_col = if !app.config.gate_enabled {
                            p.border
                        } else if gate_open {
                            p.emerald
                        } else {
                            p.rose
                        };
                        let (lr, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                        ui.painter()
                            .circle_filled(lr.center(), 7.5, led_col.gamma_multiply(0.28));
                        ui.painter().circle_filled(lr.center(), 4.5, led_col);
                        ui.add_space(6.0);
                        let state_lbl = if !app.config.gate_enabled {
                            "BYPASS"
                        } else if gate_open {
                            "OPEN"
                        } else {
                            "CLOSED"
                        };
                        ui.label(
                            RichText::new(state_lbl)
                                .monospace()
                                .size(10.5)
                                .strong()
                                .color(led_col),
                        );
                    });
                });
            },
        ) {
            app.config.gate_enabled = gate_on;
            app.dsp_state.gate_enabled.store(gate_on, Ordering::Relaxed);
            app.config.preset = VoicePreset::Custom;
            app.save_config_quiet();
        }
    });

    ui.add_space(16.0);

    // Row 2: 3-Band Voice EQ | Compressor & Soft Limiter
    ui.columns(2, |cols| {
        // Module 3: 3-Band Voice EQ
        let mut eq_on = app.config.eq_enabled;
        if fx_rack_card(
            &mut cols[0],
            p,
            "3-Band Voice EQ",
            "Low (100 Hz) • Mid (1.2 kHz) • High (6 kHz)",
            &mut eq_on,
            |ui| {
                ui.add_space(12.0);
                ui.columns(3, |kcols| {
                    if rotary_knob(
                        &mut kcols[0],
                        p,
                        &mut app.config.eq_low_db,
                        -12.0..=12.0,
                        0.0,
                        "Low 100Hz",
                        "dB",
                        62.0,
                    ) {
                        app.dsp_state.set_eq_low_db(app.config.eq_low_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    if rotary_knob(
                        &mut kcols[1],
                        p,
                        &mut app.config.eq_mid_db,
                        -12.0..=12.0,
                        0.0,
                        "Mid 1.2k",
                        "dB",
                        62.0,
                    ) {
                        app.dsp_state.set_eq_mid_db(app.config.eq_mid_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    if rotary_knob(
                        &mut kcols[2],
                        p,
                        &mut app.config.eq_high_db,
                        -12.0..=12.0,
                        0.0,
                        "High 6k",
                        "dB",
                        62.0,
                    ) {
                        app.dsp_state.set_eq_high_db(app.config.eq_high_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }
                });
            },
        ) {
            app.config.eq_enabled = eq_on;
            app.dsp_state.eq_enabled.store(eq_on, Ordering::Relaxed);
            app.config.preset = VoicePreset::Custom;
            app.save_config_quiet();
        }

        // Module 4: Compressor & Soft Limiter
        let mut comp_on = app.config.comp_enabled;
        if fx_rack_card(
            &mut cols[1],
            p,
            "Compressor & Limiter",
            "Evens out voice dynamics with tanh ceiling",
            &mut comp_on,
            |ui| {
                ui.add_space(6.0);
                ui.columns(4, |kcols| {
                    if rotary_knob(
                        &mut kcols[0],
                        p,
                        &mut app.config.comp_threshold_db,
                        -40.0..=0.0,
                        -18.0,
                        "Thresh",
                        "dB",
                        56.0,
                    ) {
                        app.dsp_state
                            .set_comp_threshold_db(app.config.comp_threshold_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    if rotary_knob(
                        &mut kcols[1],
                        p,
                        &mut app.config.comp_ratio,
                        1.2..=12.0,
                        3.0,
                        "Ratio",
                        ":1",
                        56.0,
                    ) {
                        app.dsp_state.set_comp_ratio(app.config.comp_ratio);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    if rotary_knob(
                        &mut kcols[2],
                        p,
                        &mut app.config.comp_makeup_db,
                        0.0..=18.0,
                        2.0,
                        "Makeup",
                        "dB",
                        56.0,
                    ) {
                        app.dsp_state.set_comp_makeup_db(app.config.comp_makeup_db);
                        app.config.preset = VoicePreset::Custom;
                        app.save_config_quiet();
                    }

                    kcols[3].vertical_centered(|ui| {
                        gain_reduction_meter(ui, p, comp_gr, 74.0);
                    });
                });

                card_divider(ui, p);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Soft Limiter (tanh ceiling)")
                            .size(12.0)
                            .color(p.text_primary),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, p, &mut app.config.limiter_enabled).changed() {
                            app.dsp_state
                                .limiter_enabled
                                .store(app.config.limiter_enabled, Ordering::Relaxed);
                            app.save_config_quiet();
                        }
                    });
                });
            },
        ) {
            app.config.comp_enabled = comp_on;
            app.dsp_state.comp_enabled.store(comp_on, Ordering::Relaxed);
            app.config.preset = VoicePreset::Custom;
            app.save_config_quiet();
        }
    });
}

fn fx_rack_card(
    ui: &mut Ui,
    p: &StudioPalette,
    title: &str,
    subtitle: &str,
    enabled: &mut bool,
    body: impl FnOnce(&mut Ui),
) -> bool {
    let mut toggled = false;
    let avail = ui.available_width();
    let inner_w = (avail - 32.0).max(240.0);
    let border_col = if *enabled {
        p.accent.gamma_multiply(0.45)
    } else {
        p.border
    };
    Frame::new()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, border_col))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(195.0);
            ui.horizontal(|ui| {
                let text_w = (inner_w - 50.0).max(160.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(text_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_max_width(text_w);
                        ui.label(
                            RichText::new(title)
                                .size(14.0)
                                .strong()
                                .color(p.text_primary),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle).size(11.0).color(p.text_muted),
                            )
                            .wrap(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if toggle_switch(ui, p, enabled).changed() {
                        toggled = true;
                    }
                });
            });
            card_divider(ui, p);
            ui.add_enabled_ui(*enabled, body);
        });
    toggled
}

// ============================================================================
// PAGE 3 — AUDIO DEVICES
// ============================================================================

pub fn render_audio_devices_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let running = app.session.is_running();

    // Helpful notice if Client has no virtual audio cable installed
    if app.config.mode == AppMode::Client && !app.output_devices.iter().any(|d| d.is_virtual_cable)
    {
        Frame::new()
            .fill(p.amber_soft)
            .stroke(Stroke::new(1.0_f32, p.amber.gamma_multiply(0.45)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 28.0).max(120.0));
                ui.horizontal(|ui| {
                    icon_widget(ui, FluentIcon::WarningTriangle, 15.0, p.amber);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "No virtual microphone cable detected. Install VB-CABLE (Windows) or BlackHole (macOS) so Discord/OBS can select CABLE Output as a mic.",
                            )
                            .size(12.0)
                            .color(p.text_primary),
                        )
                        .wrap(),
                    );
                });
            });
        ui.add_space(14.0);
    }

    // Card 1: Audio I/O Routing
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            section_label(ui, p, "Audio Routing");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, p, FluentIcon::Refresh, "Refresh Devices", false).clicked() {
                    app.refresh_audio_devices();
                }
                let pinging = app.ping_in_progress.load(Ordering::Relaxed);
                ui.add_enabled_ui(!running && !pinging, |ui| {
                    let lbl = if pinging {
                        "Pinging..."
                    } else {
                        "Test VB-CABLE"
                    };
                    if icon_button(ui, p, FluentIcon::Speaker, lbl, pinging).clicked() {
                        app.trigger_virtual_mic_ping();
                    }
                });
            });
        });
        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Host Input Microphone",
            "Physical microphone captured when running in Host (Send) mode",
            280.0,
            |ui, w| {
                let selected = app
                    .config
                    .input_device
                    .clone()
                    .unwrap_or_else(|| "System Default Microphone".to_string());
                ui.add_enabled_ui(!running, |ui| {
                    egui::ComboBox::from_id_salt("dev_input_combo")
                        .selected_text(selected)
                        .width(w.min(280.0))
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    app.config.input_device.is_none(),
                                    "System Default Microphone",
                                )
                                .clicked()
                            {
                                app.config.input_device = None;
                                app.save_config_quiet();
                            }
                            for dev in &app.input_devices {
                                let label = if dev.is_default {
                                    format!("{} (Default)", dev.name)
                                } else {
                                    dev.name.clone()
                                };
                                let is_sel =
                                    app.config.input_device.as_deref() == Some(dev.name.as_str());
                                if ui.selectable_label(is_sel, label).clicked() {
                                    app.config.input_device = Some(dev.name.clone());
                                    app.save_config_quiet();
                                }
                            }
                        });
                });
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Client Virtual Mic Output",
            "Select CABLE Input (VB-CABLE), BlackHole, or PipeWire null-sink",
            280.0,
            |ui, w| {
                let selected = app
                    .config
                    .output_device
                    .clone()
                    .unwrap_or_else(|| "Auto-Detect Virtual Cable".to_string());
                ui.add_enabled_ui(!running, |ui| {
                    egui::ComboBox::from_id_salt("dev_output_combo")
                        .selected_text(selected)
                        .width(w.min(280.0))
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    app.config.output_device.is_none(),
                                    "Auto-Detect Virtual Cable",
                                )
                                .clicked()
                            {
                                app.config.output_device = None;
                                app.save_config_quiet();
                            }
                            for dev in &app.output_devices {
                                let label = if dev.is_virtual_cable {
                                    format!("[Virtual] {}", dev.name)
                                } else if dev.is_default {
                                    format!("{} (Default)", dev.name)
                                } else {
                                    dev.name.clone()
                                };
                                let is_sel =
                                    app.config.output_device.as_deref() == Some(dev.name.as_str());
                                if ui.selectable_label(is_sel, label).clicked() {
                                    app.config.output_device = Some(dev.name.clone());
                                    app.save_config_quiet();
                                }
                            }
                        });
                });
            },
        );
    });

    ui.add_space(16.0);

    // Card 2: Stream Format & Buffering
    studio_card(ui, p, |ui| {
        section_label(ui, p, "Stream Format & Latency");
        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Sample Rate",
            "Studio 48 kHz voice pipeline (auto-resamples mismatched hardware)",
            120.0,
            |ui, _| {
                Frame::new()
                    .fill(p.surface_bg)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{} Hz", app.config.sample_rate))
                                .monospace()
                                .size(12.0)
                                .color(p.text_primary),
                        );
                    });
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Frame / Block Size",
            "Samples per encrypted UDP packet (128 ≈ 2.7 ms, 256 ≈ 5.3 ms, 512 ≈ 10.7 ms)",
            220.0,
            |ui, _| {
                let mut fs = app.config.frame_size;
                if segmented_control(
                    ui,
                    p,
                    &[
                        (FrameSize::Samples128, "128"),
                        (FrameSize::Samples256, "256"),
                        (FrameSize::Samples512, "512"),
                    ],
                    &mut fs,
                    !running,
                ) {
                    app.config.frame_size = fs;
                    app.config.preset = VoicePreset::Custom;
                    app.save_config_quiet();
                }
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Channels & Codec",
            "Mono PCM16 for ultra-low LAN latency; Opus 64k for WAN/Tailscale",
            280.0,
            |ui, _| {
                let mut codec = app.config.codec;
                if segmented_control(
                    ui,
                    p,
                    &[(CodecMode::Pcm16, "PCM16"), (CodecMode::Opus, "Opus 64k")],
                    &mut codec,
                    !running,
                ) {
                    app.config.codec = codec;
                    app.config.preset = VoicePreset::Custom;
                    app.save_config_quiet();
                }
                ui.add_space(6.0);
                let mut ch = app.config.stereo;
                if segmented_control(
                    ui,
                    p,
                    &[(false, "Mono"), (true, "Stereo")],
                    &mut ch,
                    !running,
                ) {
                    app.config.stereo = ch;
                    app.save_config_quiet();
                }
            },
        );

        card_divider(ui, p);

        let jitter_ms = app.config.jitter_target_packets as f32
            * app.config.frame_size.duration_ms(app.config.sample_rate);
        setting_row(
            ui,
            p,
            "Client Jitter Buffer Target",
            &format!("Lock-free SPSC depth: ~{jitter_ms:.1} ms with smooth fade-out PLC"),
            220.0,
            |ui, _| {
                ui.add_enabled_ui(!running, |ui| {
                    let resp = ui.add(
                        egui::Slider::new(&mut app.config.jitter_target_packets, 2..=8)
                            .suffix(" pkts"),
                    );
                    if resp.changed() {
                        app.config.preset = VoicePreset::Custom;
                    }
                    if resp.drag_stopped() {
                        app.save_config_quiet();
                    }
                });
            },
        );
    });

    ui.add_space(16.0);

    // Card 3: Monitoring & Push-to-Talk
    studio_card(ui, p, |ui| {
        section_label(ui, p, "Monitoring & Hotkeys");
        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Local Headphone Monitor",
            "Hear your processed mic audio through physical headphones in Host mode",
            50.0,
            |ui, _| {
                if toggle_switch(ui, p, &mut app.config.monitor_enabled).changed() {
                    app.dsp_state
                        .monitor_enabled
                        .store(app.config.monitor_enabled, Ordering::Relaxed);
                    app.save_config_quiet();
                }
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Push-to-Talk",
            if cfg!(windows) {
                "Hold the selected global hotkey to transmit"
            } else {
                "Hold F9 while the VoiceLink window is focused to transmit"
            },
            250.0,
            |ui, _| {
                if toggle_switch(ui, p, &mut app.config.ptt_enabled).changed() {
                    app.dsp_state
                        .ptt_enabled
                        .store(app.config.ptt_enabled, Ordering::Relaxed);
                    app.save_config_quiet();
                }
                if cfg!(windows) && app.config.ptt_enabled {
                    ui.add_space(8.0);
                    egui::ComboBox::from_id_salt("ptt_key_dev_combo")
                        .selected_text(app.config.ptt_key.label())
                        .width(175.0)
                        .show_ui(ui, |ui| {
                            for key in PttKey::ALL {
                                if ui
                                    .selectable_label(app.config.ptt_key == key, key.label())
                                    .clicked()
                                {
                                    app.config.ptt_key = key;
                                    app.save_config_quiet();
                                }
                            }
                        });
                }
            },
        );
    });
}

// ============================================================================
// PAGE 4 — CONNECTION
// ============================================================================

pub fn render_connection_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let running = app.session.is_running();

    // 1. Target Endpoint Card
    studio_card(ui, p, |ui| {
        section_label(
            ui,
            p,
            if app.config.mode == AppMode::Host {
                "Target Receiver (Host Mode)"
            } else {
                "Local Receiver Listener (Client Mode)"
            },
        );
        card_divider(ui, p);

        if app.config.mode == AppMode::Host {
            setting_row(
                ui,
                p,
                "Target IP / Hostname",
                "Enter LAN IP, Tailscale IP (100.x.y.z), MagicDNS (*.ts.net), IPv6, or DDNS",
                290.0,
                |ui, w| {
                    ui.add_enabled(
                        !running,
                        egui::TextEdit::singleline(&mut app.config.target_host)
                            .desired_width(w.min(290.0))
                            .hint_text("100.x.y.z, pc.ts.net, or 192.168.1.100"),
                    );
                },
            );
            card_divider(ui, p);
        }

        setting_row(
            ui,
            p,
            "UDP Port & IP Stack",
            "Dual-stack Auto tries IPv6 first with automatic IPv4 fallback",
            320.0,
            |ui, _| {
                let mut pref = app.config.ip_preference;
                if segmented_control(
                    ui,
                    p,
                    &[
                        (IpPreference::AutoDualStack, "Auto"),
                        (IpPreference::Ipv6Only, "IPv6"),
                        (IpPreference::Ipv4Only, "IPv4"),
                    ],
                    &mut pref,
                    !running,
                ) {
                    app.config.ip_preference = pref;
                    app.save_config_quiet();
                }
                ui.add_space(8.0);
                ui.add_enabled(
                    !running,
                    egui::DragValue::new(&mut app.config.port)
                        .range(1024..=65535)
                        .prefix("UDP ")
                        .speed(1),
                );
            },
        );
    });

    ui.add_space(16.0);

    // 2. Copyable This-PC Address Cards (strict 3-column layout, zero clipping)
    let local_lan = UpnpManager::local_lan_ip_string();
    let local_v6 = UpnpManager::local_global_ipv6();
    let ts = app.tailscale.snapshot();

    let (v6_val, v6_copy, v6_col, v6_sub) = match local_v6 {
        Some(ip) => (
            format!("[{ip}]"),
            ip.to_string(),
            p.emerald,
            "Direct WAN (No NAT)",
        ),
        None => (
            "Not detected".to_string(),
            String::new(),
            p.text_muted,
            "No global IPv6 prefix",
        ),
    };

    let (ts_val, ts_copy, ts_col, ts_sub) = if ts.running {
        let ip_s = ts
            .self_ipv4
            .map(|ip| ip.to_string())
            .or_else(|| ts.self_ipv6.map(|ip| format!("[{ip}]")))
            .unwrap_or_else(|| "Connected".to_string());
        let sub = ts
            .self_dns_name
            .clone()
            .unwrap_or_else(|| "Zero port-forwarding".to_string());
        (ip_s.clone(), ip_s, p.emerald, sub)
    } else {
        (
            "Not active".to_string(),
            String::new(),
            p.text_muted,
            "Install Tailscale for WAN".to_string(),
        )
    };

    ui.columns(3, |cols| {
        address_copy_card(
            &mut cols[0],
            p,
            FluentIcon::Wifi,
            "LAN IPv4",
            &format!("{local_lan}:{}", app.config.port),
            &local_lan,
            p.accent,
            "Same Wi-Fi / Ethernet",
            &app.session,
        );
        address_copy_card(
            &mut cols[1],
            p,
            FluentIcon::Globe,
            "IPv6 Address",
            &v6_val,
            &v6_copy,
            v6_col,
            v6_sub,
            &app.session,
        );
        address_copy_card(
            &mut cols[2],
            p,
            FluentIcon::ShieldLock,
            "Tailscale IP",
            &ts_val,
            &ts_copy,
            ts_col,
            &ts_sub,
            &app.session,
        );
    });

    ui.add_space(16.0);

    // 3. Discovery Peers (Tailscale Online Peers + LAN mDNS Chips)
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            section_label(ui, p, "Quick-Connect Peers (Tailscale & LAN mDNS)");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, p, FluentIcon::Refresh, "Rescan", false).clicked() {
                    app.tailscale.refresh_async();
                    app.discovery.clear_peers();
                    app.discovery.start_browsing();
                }
                if toggle_switch(ui, p, &mut app.config.lan_discovery_enabled).changed() {
                    app.save_config_quiet();
                    app.sync_discovery_state();
                }
                ui.label(RichText::new("mDNS").size(11.5).color(p.text_muted));
            });
        });
        card_divider(ui, p);

        let lan_peers = app.discovery.discovered_peers();
        let has_ts_peers = ts.running && !ts.peers.is_empty();

        if !has_ts_peers && lan_peers.is_empty() {
            ui.label(
                RichText::new(if app.config.mode == AppMode::Client {
                    format!("Advertising this receiver on LAN • {}", app.discovery.status_note())
                } else {
                    "No LAN or Tailscale peers discovered yet. Start VoiceLink in Client mode on the target PC or enter its IP above."
                        .to_string()
                })
                .size(12.0)
                .color(p.text_muted),
            );
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                // Tailscale Peer Chips (hover shows OS, MagicDNS, IPv6, Direct P2P)
                for peer in &ts.peers {
                    let target_opt = peer
                        .ipv4
                        .map(|ip| ip.to_string())
                        .or_else(|| peer.ipv6.map(|ip| ip.to_string()));
                    if let Some(target_ip) = target_opt {
                        let dot = if peer.online { p.emerald } else { p.text_muted };
                        let mode_tag = if peer.direct { "TS•P2P" } else { "TS" };
                        let chip_txt = format!("{}  ({target_ip})", peer.hostname);
                        let tip = format!(
                            "{} ({})\nMagicDNS: {}\nIPv6: {}",
                            peer.hostname,
                            if peer.os.is_empty() { "peer" } else { &peer.os },
                            peer.dns_name.as_deref().unwrap_or("—"),
                            peer.ipv6
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                        );
                        if peer_chip(ui, p, dot, mode_tag, &chip_txt, !running, Some(&tip)) {
                            app.config.target_host = target_ip;
                            app.save_config_quiet();
                        }
                    }
                }
                // LAN mDNS Peer Chips
                for peer in &lan_peers {
                    if let Some(v4) = peer.ipv4 {
                        let chip_txt = format!("{}  ({}:{})", peer.display_name, v4, peer.port);
                        if peer_chip(ui, p, p.accent, "LAN", &chip_txt, !running, None) {
                            app.config.target_host = v4.to_string();
                            app.config.port = peer.port;
                            app.save_config_quiet();
                        }
                    } else if let Some(v6) = peer.ipv6 {
                        let chip_txt = format!("{}  ([{}]:{})", peer.display_name, v6, peer.port);
                        if peer_chip(ui, p, p.accent, "LANv6", &chip_txt, !running, None) {
                            app.config.target_host = v6.to_string();
                            app.config.port = peer.port;
                            app.save_config_quiet();
                        }
                    }
                }
            });
        }
    });

    ui.add_space(16.0);

    // 4. UPnP & STUN Reachability Row with Expandable "Error Details"
    studio_card(ui, p, |ui| {
        let upnp_status = app.upnp.status();
        let details_id = Id::new("upnp_err_details_open");
        let mut show_details = ui.ctx().data_mut(|d| *d.get_temp_mut_or(details_id, false));

        ui.horizontal(|ui| {
            section_label(ui, p, "UPnP Port Forwarding & STUN Reachability");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, p, FluentIcon::Radar, "Test NAT", false).clicked() {
                    app.upnp.test_reachability_async(app.config.port);
                }
                if app.config.upnp_enabled
                    && icon_button(ui, p, FluentIcon::Refresh, "Retry UPnP", false).clicked()
                {
                    app.upnp.map_udp_port_async(app.config.port);
                }
                if toggle_switch(ui, p, &mut app.config.upnp_enabled).changed() {
                    app.save_config_quiet();
                    if !app.config.upnp_enabled {
                        app.upnp.unmap_async();
                    } else if running && app.config.mode == AppMode::Client {
                        app.upnp.map_udp_port_async(app.config.port);
                    }
                }
                ui.label(RichText::new("Auto UPnP").size(11.5).color(p.text_muted));
            });
        });

        card_divider(ui, p);

        match &upnp_status {
            UpnpStatus::Idle => {
                ui.label(
                    RichText::new("UPnP maps your UDP port automatically when Client Receiver starts (unmaps cleanly on exit).")
                        .size(12.0)
                        .color(p.text_muted),
                );
            }
            UpnpStatus::Mapping => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!(
                            "Mapping UDP:{} via router UPnP...",
                            app.config.port
                        ))
                        .size(12.0)
                        .color(p.text_primary),
                    );
                });
            }
            UpnpStatus::Mapped {
                external_ip,
                external_port,
            } => {
                let ext = format!("{external_ip}:{external_port}");
                ui.horizontal(|ui| {
                    icon_widget(ui, FluentIcon::CheckCircle, 14.0, p.emerald);
                    ui.label(
                        RichText::new(format!("UPnP Active: {ext}"))
                            .monospace()
                            .size(12.2)
                            .color(p.emerald),
                    );
                    if icon_button(ui, p, FluentIcon::Copy, "Copy", false).clicked() {
                        ui.ctx().copy_text(ext.clone());
                        app.session
                            .set_banner(BannerLevel::Info, format!("Copied {ext} to clipboard."));
                    }
                });
            }
            UpnpStatus::Failed { reason, local_ip } => {
                ui.horizontal(|ui| {
                    icon_widget(ui, FluentIcon::WarningTriangle, 14.0, p.amber);
                    ui.label(
                        RichText::new(format!(
                            "UPnP unavailable — forward UDP {} → {local_ip} manually, or use Tailscale / IPv6.",
                            app.config.port
                        ))
                        .size(12.0)
                        .color(p.amber),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let lbl = if show_details {
                            "Hide Error Details"
                        } else {
                            "Error Details"
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(lbl).size(11.2).color(p.text_muted))
                                    .fill(p.surface_bg)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .corner_radius(CornerRadius::same(5)),
                            )
                            .clicked()
                        {
                            show_details = !show_details;
                            ui.ctx().data_mut(|d| d.insert_temp(details_id, show_details));
                        }
                    });
                });
                if show_details {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(p.chrome_bg)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width() - 20.0).max(120.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(reason)
                                        .monospace()
                                        .size(11.0)
                                        .color(p.text_muted),
                                )
                                .wrap(),
                            );
                        });
                }
            }
        }

        if let Some(report) = app.upnp.reachability_report() {
            ui.add_space(8.0);
            let col = if report.in_progress {
                p.text_muted
            } else if report.cgnat_warning {
                p.amber
            } else if report.is_ok {
                p.emerald
            } else {
                p.rose
            };
            Frame::new()
                .fill(p.chrome_bg)
                .stroke(Stroke::new(1.0_f32, col.gamma_multiply(0.4)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width((ui.available_width() - 24.0).max(120.0));
                    ui.horizontal(|ui| {
                        if report.in_progress {
                            ui.spinner();
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(&report.reachable_summary)
                                    .size(11.8)
                                    .color(col),
                            )
                            .wrap(),
                        );
                    });
                    if report.public_ipv6_endpoint.is_some()
                        || report.public_ipv4_endpoint.is_some()
                    {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if let Some(ep6) = &report.public_ipv6_endpoint {
                                if icon_button(ui, p, FluentIcon::Copy, "Copy Public IPv6", false)
                                    .clicked()
                                {
                                    ui.ctx().copy_text(ep6.clone());
                                    app.session
                                        .set_banner(BannerLevel::Info, format!("Copied {ep6}."));
                                }
                            }
                            if let Some(ep4) = &report.public_ipv4_endpoint {
                                if icon_button(ui, p, FluentIcon::Copy, "Copy Public IPv4", false)
                                    .clicked()
                                {
                                    ui.ctx().copy_text(ep4.clone());
                                    app.session
                                        .set_banner(BannerLevel::Info, format!("Copied {ep4}."));
                                }
                            }
                        });
                    }
                });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn address_copy_card(
    ui: &mut Ui,
    p: &StudioPalette,
    icon: FluentIcon,
    title: &str,
    display: &str,
    copy_value: &str,
    accent: Color32,
    subtitle: &str,
    session: &crate::network::SessionManager,
) {
    let avail = ui.available_width();
    Frame::new()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width((avail - 28.0).max(140.0));
            ui.horizontal(|ui| {
                icon_widget(ui, icon, 14.0, accent);
                ui.label(RichText::new(title).size(11.8).strong().color(p.text_muted));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !copy_value.is_empty()
                        && icon_button(ui, p, FluentIcon::Copy, "", false)
                            .on_hover_text(format!("Copy {copy_value}"))
                            .clicked()
                    {
                        ui.ctx().copy_text(copy_value.to_string());
                        session
                            .set_banner(BannerLevel::Info, format!("Copied {title}: {copy_value}"));
                    }
                });
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(display)
                        .monospace()
                        .size(12.2)
                        .strong()
                        .color(if copy_value.is_empty() {
                            p.text_muted
                        } else {
                            p.text_primary
                        }),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(RichText::new(subtitle).size(10.8).color(p.text_muted)).truncate(),
            );
        });
}

fn peer_chip(
    ui: &mut Ui,
    p: &StudioPalette,
    dot_col: Color32,
    tag: &str,
    text: &str,
    enabled: bool,
    tooltip: Option<&str>,
) -> bool {
    let mut clicked = false;
    ui.add_enabled_ui(enabled, |ui| {
        let mut resp = Frame::new()
            .fill(p.surface_bg)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dr, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                    ui.painter().circle_filled(dr.center(), 3.2, dot_col);
                    ui.label(
                        RichText::new(tag)
                            .monospace()
                            .size(9.8)
                            .strong()
                            .color(dot_col),
                    );
                    ui.label(
                        RichText::new(text)
                            .monospace()
                            .size(11.2)
                            .color(p.text_primary),
                    );
                });
            })
            .response
            .interact(Sense::click());
        if let Some(tip) = tooltip {
            resp = resp.on_hover_text(tip);
        }
        if resp.clicked() {
            clicked = true;
        }
    });
    clicked
}

// ============================================================================
// PAGE 5 — SECURITY
// ============================================================================

pub fn render_security_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    let running = app.session.is_running();

    // 1. Encryption Overview Card
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            Frame::new()
                .fill(p.accent_soft)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    icon_widget(ui, FluentIcon::ShieldLock, 22.0, p.accent);
                });
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ChaCha20-Poly1305 • Argon2id • 128-pkt Anti-Replay")
                            .size(14.0)
                            .strong()
                            .color(p.text_primary),
                    );
                    if let ConnectionState::EncryptedLive { fingerprint, .. } = app.session.state()
                    {
                        Frame::new()
                            .fill(p.emerald_soft)
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("KEY {fingerprint}"))
                                        .monospace()
                                        .size(10.8)
                                        .strong()
                                        .color(p.emerald),
                                );
                            });
                    }
                });
                ui.label(
                    RichText::new(
                        "Mutual challenge-response authentication, 96-bit domain-separated nonces, per-IP rate limiting, and automatic RAM zeroize on disconnect.",
                    )
                    .size(11.8)
                    .color(p.text_muted),
                );
            });
        });
    });

    ui.add_space(16.0);

    // 2. Passphrase & Keyring Card
    studio_card(ui, p, |ui| {
        section_label(ui, p, "Session Passphrase & Storage");
        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Session Passphrase",
            "Must match on both Host (Send) and Client (Receive) PCs",
            310.0,
            |ui, w| {
                let eye = if app.show_password {
                    FluentIcon::EyeOff
                } else {
                    FluentIcon::Eye
                };
                if icon_button(ui, p, eye, "", false)
                    .on_hover_text(if app.show_password { "Hide" } else { "Show" })
                    .clicked()
                {
                    app.show_password = !app.show_password;
                }
                let pw_resp = ui.add_enabled(
                    !running,
                    egui::TextEdit::singleline(&mut *app.password)
                        .password(!app.show_password)
                        .desired_width((w - 42.0).clamp(140.0, 265.0))
                        .hint_text("Enter shared passphrase"),
                );
                if pw_resp.lost_focus() && app.config.remember_password {
                    app.sync_password_to_keyring();
                }
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Generate Strong Passphrase",
            "Creates a ~110-bit random secret via OS CSPRNG and copies it to clipboard",
            190.0,
            |ui, _| {
                ui.add_enabled_ui(!running, |ui| {
                    if icon_button(ui, p, FluentIcon::Key, "Generate & Copy", false).clicked() {
                        let pw = generate_passphrase();
                        ui.ctx().copy_text(pw.clone());
                        *app.password = pw;
                        app.show_password = true;
                        if app.config.remember_password {
                            app.sync_password_to_keyring();
                        }
                        app.session.set_banner(
                            BannerLevel::Info,
                            "Generated strong passphrase and copied it to clipboard.",
                        );
                    }
                });
            },
        );

        card_divider(ui, p);

        setting_row(
            ui,
            p,
            "Remember Password (OS Keyring)",
            "Opt-in storage via Windows Credential Manager / Keychain — never plaintext TOML",
            50.0,
            |ui, _| {
                if toggle_switch(ui, p, &mut app.config.remember_password).changed() {
                    app.save_config_quiet();
                    app.sync_password_to_keyring();
                }
            },
        );

        card_divider(ui, p);

        #[cfg(any(windows, target_os = "macos"))]
        setting_row(
            ui,
            p,
            "Close Button Hides to Tray",
            "When ON, clicking × keeps VoiceLink running in the notification area instead of exiting",
            50.0,
            |ui, _| {
                if toggle_switch(ui, p, &mut app.config.minimize_to_tray).changed() {
                    app.save_config_quiet();
                }
            },
        );
    });

    ui.add_space(16.0);

    // 3. Defense Counters
    let auth_fails = app.session.telemetry.auth_failures.load(Ordering::Relaxed);
    let replays = app
        .session
        .telemetry
        .replay_rejected
        .load(Ordering::Relaxed);

    ui.columns(2, |cols| {
        kpi_stat_card(
            &mut cols[0],
            p,
            "FAILED AUTH ATTEMPTS",
            &auth_fails.to_string(),
            "Rate-limited per IP (5 fails → 30s lock)",
            if auth_fails > 0 { p.amber } else { p.emerald },
        );
        kpi_stat_card(
            &mut cols[1],
            p,
            "REPLAYED PACKETS BLOCKED",
            &replays.to_string(),
            "128-packet sliding anti-replay window",
            p.text_primary,
        );
    });
}

// ============================================================================
// PAGE 6 — DIAGNOSTICS
// ============================================================================

pub fn render_diagnostics_page(app: &mut VoiceLinkApp, ui: &mut Ui, p: &StudioPalette) {
    if app.p2p_call.is_active() {
        let pt = &app.p2p_call.telemetry;
        let p_rtt = pt.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let p_sent = pt.packets_sent.load(Ordering::Relaxed);
        let p_recv = pt.packets_received.load(Ordering::Relaxed);
        let p_lost = pt.packets_lost.load(Ordering::Relaxed);
        let p_pfs = pt.pfs_active.load(Ordering::Relaxed);
        let scr_rx_fps = app.p2p_call.live.screen.measured_rx_fps();
        let scr_tx_fps = app.p2p_call.live.screen.measured_tx_fps();
        let scr_rx_mbps = app.p2p_call.live.screen.rx_bitrate_mbps();
        let scr_tx_mbps = app.p2p_call.live.screen.tx_bitrate_mbps();
        let cam_rx_fps = app.p2p_call.live.camera.measured_rx_fps();
        let cam_tx_fps = app.p2p_call.live.camera.measured_tx_fps();
        let cam_rx_mbps = app.p2p_call.live.camera.rx_bitrate_mbps();
        let cam_tx_mbps = app.p2p_call.live.camera.tx_bitrate_mbps();

        section_label(
            ui,
            p,
            if p_pfs {
                "LIVE P2P CALL TELEMETRY (CHACHA20-POLY1305 + X25519 PFS)"
            } else {
                "LIVE P2P CALL TELEMETRY (CHACHA20-POLY1305)"
            },
        );
        ui.add_space(6.0);
        ui.columns(3, |cols| {
            kpi_stat_card(
                &mut cols[0],
                p,
                "P2P RTT / PING",
                &format!("{p_rtt:.1} ms"),
                "Encrypted P2P keepalive",
                if p_rtt > 80.0 { p.amber } else { p.emerald },
            );
            kpi_stat_card(
                &mut cols[1],
                p,
                "P2P PACKETS",
                &format!("{p_sent} / {p_recv}"),
                &format!("Sent / Recv (Lost: {p_lost})"),
                if p_lost > 100 { p.amber } else { p.accent },
            );
            kpi_stat_card(
                &mut cols[2],
                p,
                "VIDEO / CAM LIVE",
                &if scr_tx_fps > 0.5 || scr_rx_fps > 0.5 {
                    format!("{:.0} FPS", scr_tx_fps.max(scr_rx_fps))
                } else if cam_tx_fps > 0.5 || cam_rx_fps > 0.5 {
                    format!("{:.0} FPS", cam_tx_fps.max(cam_rx_fps))
                } else {
                    "Idle".to_string()
                },
                &format!(
                    "Scr {:.1}/{:.1} Mbps • Cam {:.1}/{:.1}",
                    scr_tx_mbps, scr_rx_mbps, cam_tx_mbps, cam_rx_mbps
                ),
                p.emerald,
            );
        });
        ui.add_space(14.0);
    }

    let t = &app.session.telemetry;
    let latency = t.latency_ms();
    let rtt = t.rtt_ms();
    let loss = t.packet_loss_pct();
    let bitrate = t.bitrate_kbps();
    let underruns = t.underruns.load(Ordering::Relaxed);
    let auth_errs = t.auth_failures.load(Ordering::Relaxed);

    // 1. 2x3 KPI Stat Grid (strict 3-column rows, zero clipping)
    ui.columns(3, |cols| {
        kpi_stat_card(
            &mut cols[0],
            p,
            "LATENCY",
            &format!("{latency:.1} ms"),
            "Audio + Jitter + Network",
            if latency > 45.0 { p.amber } else { p.accent },
        );
        kpi_stat_card(
            &mut cols[1],
            p,
            "RTT / PING",
            &format!("{rtt:.1} ms"),
            "Encrypted keepalive RTT",
            if rtt > 80.0 { p.amber } else { p.emerald },
        );
        kpi_stat_card(
            &mut cols[2],
            p,
            "PACKET LOSS",
            &format!("{loss:.2}%"),
            "UDP sequence gap tracker",
            if loss > 1.0 { p.rose } else { p.emerald },
        );
    });

    ui.add_space(12.0);

    ui.columns(3, |cols| {
        kpi_stat_card(
            &mut cols[0],
            p,
            "BITRATE",
            &format!("{bitrate:.0} kbps"),
            "Encrypted wire throughput",
            p.text_primary,
        );
        kpi_stat_card(
            &mut cols[1],
            p,
            "UNDERRUNS",
            &underruns.to_string(),
            &format!("Overflows: {}", t.overflow_drops.load(Ordering::Relaxed)),
            if underruns > 0 {
                p.amber
            } else {
                p.text_primary
            },
        );
        kpi_stat_card(
            &mut cols[2],
            p,
            "AUTH ERRORS",
            &auth_errs.to_string(),
            &format!(
                "Replays dropped: {}",
                t.replay_rejected.load(Ordering::Relaxed)
            ),
            if auth_errs > 0 { p.rose } else { p.emerald },
        );
    });

    ui.add_space(16.0);

    // 2. Live Latency / Jitter Sparkline Graph
    studio_card(ui, p, |ui| {
        ui.horizontal(|ui| {
            section_label(ui, p, "Latency & Jitter Timeline (30s)");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let fill = t.jitter_fill_packets();
                let target = t.jitter_target_packets.load(Ordering::Relaxed).max(1);
                ui.label(
                    RichText::new(format!("Jitter Buffer: {fill:.1} / {target} pkts"))
                        .monospace()
                        .size(11.0)
                        .color(p.text_muted),
                );
            });
        });
        ui.add_space(8.0);
        let hist: Vec<f32> = app.latency_history.iter().copied().collect();
        sparkline_graph(ui, p, &hist, 25.0, p.accent, "ms", 84.0);
    });

    ui.add_space(16.0);

    // 3. Connection & Security Event Log with Clear & Copy buttons
    studio_card(ui, p, |ui| {
        let logs = app.session.logs();
        ui.horizontal(|ui| {
            section_label(ui, p, "Connection & Security Event Log");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, p, FluentIcon::Trash, "Clear", false).clicked() {
                    app.session.clear_logs();
                }
                if icon_button(ui, p, FluentIcon::Copy, "Copy", false).clicked() {
                    let dump = logs
                        .iter()
                        .map(|e| format!("[{}] {}", e.timestamp, e.message))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.ctx().copy_text(dump);
                    app.session
                        .set_banner(BannerLevel::Info, "Copied event log to clipboard.");
                }
            });
        });
        card_divider(ui, p);

        if logs.is_empty() {
            ui.label(
                RichText::new(
                    "No events recorded yet. Start a Host or Client session to monitor activity.",
                )
                .size(12.0)
                .color(p.text_muted),
            );
        } else {
            egui::ScrollArea::vertical()
                .max_height(170.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for entry in logs {
                        let col = match entry.level {
                            BannerLevel::Info => p.text_muted,
                            BannerLevel::Success => p.emerald,
                            BannerLevel::Warning => p.amber,
                            BannerLevel::Error => p.rose,
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&entry.timestamp)
                                    .monospace()
                                    .size(10.8)
                                    .color(p.text_muted),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.message).size(11.8).color(col),
                                )
                                .wrap(),
                            );
                        });
                    }
                });
        }
    });
}

fn kpi_stat_card(
    ui: &mut Ui,
    p: &StudioPalette,
    title: &str,
    value: &str,
    subtitle: &str,
    value_col: Color32,
) {
    let avail = ui.available_width();
    Frame::new()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width((avail - 32.0).max(120.0));
            ui.label(RichText::new(title).size(10.5).strong().color(p.text_muted));
            ui.add_space(4.0);
            ui.label(
                RichText::new(value)
                    .monospace()
                    .size(24.0)
                    .strong()
                    .color(value_col),
            );
            ui.add_space(2.0);
            ui.label(RichText::new(subtitle).size(11.0).color(p.text_muted));
        });
}
