#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod camera;
mod config;
mod crypto;
mod discovery;
mod dsp;
mod network;
mod p2p_call;
mod screen;
mod tailscale;
mod ui;
mod upnp;

use crate::ui::VoiceLinkApp;

fn main() -> eframe::Result<()> {
    let icon = build_window_icon();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VoiceLink — Encrypted Sound Console")
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([1080.0, 680.0])
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(
        "VoiceLink",
        native_options,
        Box::new(|cc| {
            apply_windows_mica_and_dark_frame(cc);
            Ok(Box::new(VoiceLinkApp::new(cc)))
        }),
    )
}

/// Apply native Windows 11 immersive dark title bar and subtle Mica backdrop when supported.
#[cfg(windows)]
fn apply_windows_mica_and_dark_frame(cc: &eframe::CreationContext<'_>) {
    let _ = window_vibrancy::apply_mica(cc, Some(true));
}

#[cfg(not(windows))]
fn apply_windows_mica_and_dark_frame(_cc: &eframe::CreationContext<'_>) {}

/// Crisp 64x64 embedded window icon (Windows 11 accent blue rounded badge with white mic glyph).
fn build_window_icon() -> egui::IconData {
    let size = 64usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 31.5;
            let dy = y as f32 - 31.5;
            let ax = dx.abs();
            let ay = dy.abs();
            let in_rounded_sq = ax <= 28.0
                && ay <= 28.0
                && !((ax > 18.0 && ay > 18.0) && ((ax - 18.0).hypot(ay - 18.0) > 10.0));

            let idx = (y * size + x) * 4;
            if in_rounded_sq {
                let in_capsule = ax <= 6.5 && (-15.0..=3.0).contains(&dy);
                let in_u_arc = {
                    let r = dx.hypot(dy - 2.0);
                    dy >= 1.0 && (10.5..=13.5).contains(&r)
                };
                let in_stem = ax <= 2.0 && (13.0..=19.5).contains(&dy);
                let in_base = ax <= 9.0 && (18.5..=21.5).contains(&dy);

                if in_capsule || in_u_arc || in_stem || in_base {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 0;
                    rgba[idx + 1] = 120;
                    rgba[idx + 2] = 212;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}
