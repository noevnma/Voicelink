use crate::config::ThemeMode;
use crate::network::BannerLevel;
use crate::ui::icons::{icon_widget, paint_icon, FluentIcon};
use egui::{
    pos2, Align, Color32, CornerRadius, FontDefinitions, Frame, Layout, Margin, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, Visuals,
};

/// Pure-Black OLED & Windows 11 Studio Sound App design tokens.
#[derive(Debug, Clone, Copy)]
pub struct StudioPalette {
    pub canvas_bg: Color32,
    pub chrome_bg: Color32,
    pub card_bg: Color32,
    pub surface_bg: Color32,
    pub hover_bg: Color32,
    pub border: Color32,
    pub border_subtle: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub emerald: Color32,
    pub emerald_soft: Color32,
    pub amber: Color32,
    pub amber_soft: Color32,
    pub rose: Color32,
    pub rose_soft: Color32,
    pub is_dark: bool,
}

impl StudioPalette {
    pub fn from_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::OledBlack => Self {
                canvas_bg: Color32::from_rgb(9, 9, 11),         // #09090B
                chrome_bg: Color32::from_rgb(0, 0, 0),          // #000000 Pure OLED Black
                card_bg: Color32::from_rgb(17, 17, 20),         // #111114
                surface_bg: Color32::from_rgb(23, 23, 28),      // #17171C
                hover_bg: Color32::from_rgb(28, 28, 34),        // #1C1C22
                border: Color32::from_rgb(29, 29, 34),          // #1D1D22 Crisp 1px
                border_subtle: Color32::from_rgb(24, 24, 29),   // #18181D
                text_primary: Color32::from_rgb(244, 244, 245), // #F4F4F5
                text_muted: Color32::from_rgb(156, 163, 175),   // #9CA3AF
                accent: Color32::from_rgb(59, 130, 246),        // #3B82F6
                accent_hover: Color32::from_rgb(96, 165, 250),
                accent_soft: Color32::from_rgba_unmultiplied(59, 130, 246, 36),
                emerald: Color32::from_rgb(16, 185, 129), // #10B981
                emerald_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 30),
                amber: Color32::from_rgb(245, 158, 11), // #F59E0B
                amber_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 30),
                rose: Color32::from_rgb(239, 68, 68), // #EF4444
                rose_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 32),
                is_dark: true,
            },
            ThemeMode::DarkSlate => Self {
                canvas_bg: Color32::from_rgb(20, 22, 27),
                chrome_bg: Color32::from_rgb(15, 17, 21),
                card_bg: Color32::from_rgb(28, 31, 38),
                surface_bg: Color32::from_rgb(35, 39, 47),
                hover_bg: Color32::from_rgb(42, 47, 57),
                border: Color32::from_rgb(47, 52, 64),
                border_subtle: Color32::from_rgb(38, 42, 52),
                text_primary: Color32::from_rgb(244, 244, 246),
                text_muted: Color32::from_rgb(156, 163, 175),
                accent: Color32::from_rgb(0, 120, 212), // #0078D4
                accent_hover: Color32::from_rgb(28, 142, 230),
                accent_soft: Color32::from_rgba_unmultiplied(0, 120, 212, 38),
                emerald: Color32::from_rgb(16, 185, 129),
                emerald_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 30),
                amber: Color32::from_rgb(245, 158, 11),
                amber_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 30),
                rose: Color32::from_rgb(239, 68, 68),
                rose_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 32),
                is_dark: true,
            },
            ThemeMode::Light => Self {
                canvas_bg: Color32::from_rgb(244, 245, 247),
                chrome_bg: Color32::from_rgb(255, 255, 255),
                card_bg: Color32::from_rgb(255, 255, 255),
                surface_bg: Color32::from_rgb(246, 247, 249),
                hover_bg: Color32::from_rgb(238, 240, 244),
                border: Color32::from_rgb(226, 229, 234),
                border_subtle: Color32::from_rgb(235, 237, 241),
                text_primary: Color32::from_rgb(17, 24, 39),
                text_muted: Color32::from_rgb(107, 114, 128),
                accent: Color32::from_rgb(0, 120, 212),
                accent_hover: Color32::from_rgb(0, 102, 184),
                accent_soft: Color32::from_rgba_unmultiplied(0, 120, 212, 24),
                emerald: Color32::from_rgb(5, 150, 105),
                emerald_soft: Color32::from_rgba_unmultiplied(5, 150, 105, 22),
                amber: Color32::from_rgb(217, 119, 6),
                amber_soft: Color32::from_rgba_unmultiplied(217, 119, 6, 24),
                rose: Color32::from_rgb(220, 38, 38),
                rose_soft: Color32::from_rgba_unmultiplied(220, 38, 38, 22),
                is_dark: false,
            },
        }
    }
}

/// Install crisp native Windows 11 Segoe UI + Consolas fonts when present.
pub fn install_studio_fonts(ctx: &egui::Context) {
    #[allow(unused_mut)]
    let mut fonts = FontDefinitions::default();

    #[cfg(windows)]
    {
        use egui::{FontData, FontFamily};
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf") {
            fonts.font_data.insert(
                "segoe_ui".to_owned(),
                std::sync::Arc::new(FontData::from_owned(bytes)),
            );
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "segoe_ui".to_owned());
            }
        }
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\consola.ttf") {
            fonts.font_data.insert(
                "consolas".to_owned(),
                std::sync::Arc::new(FontData::from_owned(bytes)),
            );
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.insert(0, "consolas".to_owned());
            }
        }
    }

    ctx.set_fonts(fonts);
}

/// Apply pure-black OLED / Studio `Visuals` and spacing tokens (zero heavy drop shadows).
pub fn apply_studio_theme(ctx: &egui::Context, mode: ThemeMode) -> StudioPalette {
    let p = StudioPalette::from_mode(mode);
    let mut visuals = if p.is_dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    visuals.panel_fill = p.canvas_bg;
    visuals.window_fill = p.card_bg;
    visuals.extreme_bg_color = p.surface_bg;
    visuals.faint_bg_color = p.card_bg;
    visuals.override_text_color = Some(p.text_primary);
    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);

    let cr6 = CornerRadius::same(6);
    visuals.widgets.noninteractive.bg_fill = p.card_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = cr6;

    visuals.widgets.inactive.bg_fill = p.surface_bg;
    visuals.widgets.inactive.weak_bg_fill = p.hover_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.inactive.corner_radius = cr6;

    visuals.widgets.hovered.bg_fill = p.hover_bg;
    visuals.widgets.hovered.weak_bg_fill = p.hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
    visuals.widgets.hovered.corner_radius = cr6;

    visuals.widgets.active.bg_fill = p.accent;
    visuals.widgets.active.weak_bg_fill = p.accent;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent_hover);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = cr6;

    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    visuals.popup_shadow = egui::epaint::Shadow::NONE;
    visuals.window_shadow = egui::epaint::Shadow::NONE;

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 10.0);
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    style.spacing.interact_size = Vec2::new(34.0, 28.0);
    ctx.set_style(style);

    p
}

/// Studio elevated module card (`10px` radius, crisp `1px` border, zero drop shadow).
pub fn studio_card<R>(
    ui: &mut Ui,
    p: &StudioPalette,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let avail = ui.available_width().max(120.0);
    Frame::new()
        .fill(p.card_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width((avail - 36.0).max(80.0));
            add_contents(ui)
        })
        .inner
}

/// Subtle `1px` divider line inside a card.
pub fn card_divider(ui: &mut Ui, p: &StudioPalette) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0_f32, p.border),
    );
    ui.add_space(4.0);
}

/// Crisp section heading label.
pub fn section_label(ui: &mut Ui, p: &StudioPalette, text: &str) {
    ui.label(
        RichText::new(text.to_ascii_uppercase())
            .size(10.8)
            .strong()
            .color(p.text_muted),
    );
}

/// Clean Windows 11-style setting row with automatic wrapping & zero clipping.
pub fn setting_row(
    ui: &mut Ui,
    p: &StudioPalette,
    title: &str,
    subtitle: &str,
    control_w: f32,
    add_control: impl FnOnce(&mut Ui, f32),
) {
    let avail = ui.available_width();
    let stack = avail < (control_w + 220.0);

    if stack {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(13.2).color(p.text_primary));
            if !subtitle.is_empty() {
                ui.add(
                    egui::Label::new(RichText::new(subtitle).size(11.5).color(p.text_muted)).wrap(),
                );
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                add_control(ui, avail.min(control_w.max(180.0)));
            });
        });
    } else {
        let left_w = (avail - control_w - 16.0).max(160.0);
        ui.horizontal(|ui| {
            ui.set_min_height(34.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.label(RichText::new(title).size(13.2).color(p.text_primary));
                    if !subtitle.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle).size(11.5).color(p.text_muted),
                            )
                            .wrap(),
                        );
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                add_control(ui, control_w);
            });
        });
    }
}

/// Clean outline action button with leading Fluent icon (`6px` radius).
pub fn icon_button(
    ui: &mut Ui,
    p: &StudioPalette,
    icon: FluentIcon,
    label: &str,
    active: bool,
) -> Response {
    let fg = if active { p.accent } else { p.text_primary };
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_string(), egui::FontId::proportional(12.2), fg);
    let icon_s = 13.5;
    let pad_x = if label.is_empty() { 8.0 } else { 11.0 };
    let gap = if label.is_empty() { 0.0 } else { 6.0 };
    let w = pad_x * 2.0 + icon_s + gap + galley.size().x;
    let h = 28.0;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if active {
            p.accent_soft
        } else if resp.hovered() {
            p.hover_bg
        } else {
            p.surface_bg
        };
        let border = if active || resp.hovered() {
            p.accent
        } else {
            p.border
        };

        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            fill,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );

        let ir = Rect::from_center_size(
            pos2(rect.left() + pad_x + icon_s * 0.5, rect.center().y),
            Vec2::splat(icon_s),
        );
        paint_icon(
            ui.painter(),
            ir,
            icon,
            if active || resp.hovered() {
                p.accent
            } else {
                p.text_muted
            },
        );
        if !label.is_empty() {
            ui.painter().galley(
                pos2(ir.right() + gap, rect.center().y - galley.size().y * 0.5),
                galley,
                fg,
            );
        }
    }
    resp
}

/// Crisp segmented pill control (`6px` radius).
pub fn segmented_control<T: Copy + PartialEq>(
    ui: &mut Ui,
    p: &StudioPalette,
    options: &[(T, &str)],
    current: &mut T,
    enabled: bool,
) -> bool {
    let mut changed = false;
    Frame::new()
        .fill(p.surface_bg)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for &(val, label) in options {
                        let selected = *current == val;
                        let fill = if selected {
                            p.accent
                        } else {
                            Color32::TRANSPARENT
                        };
                        let fg = if selected {
                            Color32::WHITE
                        } else {
                            p.text_muted
                        };
                        let resp = ui.add(
                            egui::Button::new(RichText::new(label).size(12.0).color(fg))
                                .fill(fill)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(4))
                                .min_size(Vec2::new(56.0, 24.0)),
                        );
                        if resp.clicked() && !selected {
                            *current = val;
                            changed = true;
                        }
                    }
                });
            });
        });
    changed
}

/// Inline notification InfoBar banner with dismiss button.
pub fn studio_banner(ui: &mut Ui, p: &StudioPalette, level: &BannerLevel, message: &str) -> bool {
    let (bg, accent, icon) = match level {
        BannerLevel::Info => (p.accent_soft, p.accent, FluentIcon::InfoCircle),
        BannerLevel::Success => (p.emerald_soft, p.emerald, FluentIcon::CheckCircle),
        BannerLevel::Warning => (p.amber_soft, p.amber, FluentIcon::WarningTriangle),
        BannerLevel::Error => (p.rose_soft, p.rose, FluentIcon::ErrorCircle),
    };

    let mut dismissed = false;
    let avail = ui.available_width();
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.5)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(14, 9))
        .show(ui, |ui| {
            ui.set_width((avail - 28.0).max(80.0));
            ui.horizontal(|ui| {
                icon_widget(ui, icon, 15.0, accent);
                let text_w = (ui.available_width() - 28.0).max(80.0);
                ui.allocate_ui(Vec2::new(text_w, 0.0), |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(message).size(12.2).color(p.text_primary))
                            .wrap(),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("×").size(16.0).color(p.text_muted))
                                .frame(false)
                                .min_size(Vec2::splat(22.0)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Dismiss")
                        .clicked()
                    {
                        dismissed = true;
                    }
                });
            });
        });
    dismissed
}
