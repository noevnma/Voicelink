use egui::{
    pos2, vec2, Color32, CornerRadius, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use std::f32::consts::PI;

/// Crisp, DPI-independent Windows 11 Fluent vector icons drawn directly via `egui::Painter`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FluentIcon {
    Globe,
    Wifi,
    Microphone,
    MicrophoneOff,
    Speaker,
    Sliders,
    ShieldLock,
    Activity,
    Send,
    Receive,
    Play,
    Stop,
    Copy,
    Refresh,
    Key,
    Sun,
    Moon,
    Contrast,
    Tray,
    Radar,
    Bolt,
    Keyboard,
    Eye,
    EyeOff,
    CheckCircle,
    InfoCircle,
    WarningTriangle,
    ErrorCircle,
    Lock,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    Headphones,
    HeadphonesOff,
    Trash,
    Mixer,
    Phone,
    PhoneOff,
    MessageSquare,
    Settings,
    ScreenShare,
    ScreenShareOff,
    WindowApp,
    Maximize,
    Minimize,
    Camera,
    CameraOff,
    Pin,
    ZoomIn,
    ZoomOut,
    Sparkles,
}

/// Allocate space and paint a centered Fluent vector icon of `size x size`.
pub fn icon_widget(ui: &mut Ui, icon: FluentIcon, size: f32, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint_icon(ui.painter(), rect, icon, color);
    }
    resp
}

/// Paint a Fluent vector icon inside `rect` with clean anti-aliased strokes.
pub fn paint_icon(painter: &Painter, rect: Rect, icon: FluentIcon, color: Color32) {
    let s = rect.width().min(rect.height());
    let c = rect.center();
    let sw = (s * 0.105).clamp(1.25, 2.2);
    let stroke = Stroke::new(sw, color);

    // Helper: normalized [-1, 1] coordinates mapped into icon rect
    let pt = |nx: f32, ny: f32| pos2(c.x + nx * s * 0.44, c.y + ny * s * 0.44);

    match icon {
        FluentIcon::Globe => {
            let r = s * 0.41;
            painter.circle_stroke(c, r, stroke);
            // Equator & meridian lines
            painter.line_segment([pos2(c.x - r, c.y), pos2(c.x + r, c.y)], stroke);
            painter.line_segment([pos2(c.x, c.y - r), pos2(c.x, c.y + r)], stroke);
            // Curved inner longitudes approximated cleanly
            let ellipse_pts = |sign: f32| -> Vec<Pos2> {
                (0..=10)
                    .map(|i| {
                        let a = -PI * 0.5 + (i as f32 / 10.0) * PI;
                        pos2(c.x + sign * r * 0.48 * a.cos(), c.y + r * a.sin())
                    })
                    .collect()
            };
            painter.add(egui::Shape::line(ellipse_pts(1.0), stroke));
            painter.add(egui::Shape::line(ellipse_pts(-1.0), stroke));
        }

        FluentIcon::Wifi => {
            let base = pos2(c.x, c.y + s * 0.30);
            painter.circle_filled(base, sw * 0.85, color);
            for (rad_f, segs) in [(0.34f32, 10), (0.58, 12), (0.82, 14)] {
                let r = s * 0.50 * rad_f;
                let pts: Vec<Pos2> = (0..=segs)
                    .map(|i| {
                        let a = -PI * 0.76 + (i as f32 / segs as f32) * (PI * 0.52);
                        pos2(base.x + r * a.cos(), base.y + r * a.sin())
                    })
                    .collect();
                painter.add(egui::Shape::line(pts, stroke));
            }
        }

        FluentIcon::Microphone => {
            // Capsule
            let cap = Rect::from_min_max(pt(-0.34, -0.92), pt(0.34, 0.14));
            painter.rect_stroke(
                cap,
                CornerRadius::same((s * 0.20) as u8),
                stroke,
                StrokeKind::Middle,
            );
            // U-cradle arc
            let arc_pts: Vec<Pos2> = (0..=12)
                .map(|i| {
                    let a = 0.0 + (i as f32 / 12.0) * PI;
                    pos2(
                        c.x + s * 0.28 * a.cos(),
                        c.y + s * 0.02 + s * 0.24 * a.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(arc_pts, stroke));
            // Stem + Base
            painter.line_segment([pt(0.0, 0.58), pt(0.0, 0.92)], stroke);
            painter.line_segment([pt(-0.42, 0.92), pt(0.42, 0.92)], stroke);
        }

        FluentIcon::MicrophoneOff => {
            paint_icon(
                painter,
                rect,
                FluentIcon::Microphone,
                color.gamma_multiply(0.55),
            );
            // Crisp diagonal slash
            painter.line_segment(
                [pt(-0.85, -0.82), pt(0.85, 0.82)],
                Stroke::new(sw * 1.25, color),
            );
        }

        FluentIcon::Speaker => {
            // Speaker cone polygon
            let cone = vec![
                pt(-0.88, -0.30),
                pt(-0.40, -0.30),
                pt(0.10, -0.78),
                pt(0.10, 0.78),
                pt(-0.40, 0.30),
                pt(-0.88, 0.30),
            ];
            painter.add(egui::Shape::closed_line(cone, stroke));
            // Sound waves
            for rad in [0.22f32, 0.42] {
                let r = s * rad;
                let pts: Vec<Pos2> = (0..=8)
                    .map(|i| {
                        let a = -0.75 + (i as f32 / 8.0) * 1.5;
                        pos2(c.x + s * 0.08 + r * a.cos(), c.y + r * a.sin())
                    })
                    .collect();
                painter.add(egui::Shape::line(pts, stroke));
            }
        }

        FluentIcon::Sliders => {
            let rows = [(-0.56f32, -0.25f32), (0.0, 0.32), (0.56, -0.10)];
            let knob_r = s * 0.11;
            for (y, kx) in rows {
                let p_left = pt(-0.88, y);
                let p_right = pt(0.88, y);
                let k = pt(kx, y);
                painter.line_segment([p_left, pos2(k.x - knob_r, k.y)], stroke);
                painter.line_segment([pos2(k.x + knob_r, k.y), p_right], stroke);
                painter.circle_stroke(k, knob_r, stroke);
            }
        }

        FluentIcon::ShieldLock => {
            let shield = vec![
                pt(0.0, -0.92),
                pt(0.80, -0.58),
                pt(0.76, 0.12),
                pt(0.42, 0.66),
                pt(0.0, 0.94),
                pt(-0.42, 0.66),
                pt(-0.76, 0.12),
                pt(-0.80, -0.58),
            ];
            painter.add(egui::Shape::closed_line(shield, stroke));
            // Mini keyhole dot + check/bar inside
            painter.circle_filled(pt(0.0, -0.06), sw * 0.95, color);
            painter.line_segment([pt(0.0, -0.02), pt(0.0, 0.34)], stroke);
        }

        FluentIcon::Lock => {
            // Shackle arc
            let shackle: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let a = PI + (i as f32 / 10.0) * PI;
                    pos2(
                        c.x + s * 0.20 * a.cos(),
                        c.y - s * 0.08 + s * 0.22 * a.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(shackle, stroke));
            // Body
            let body = Rect::from_min_max(pt(-0.66, -0.14), pt(0.66, 0.86));
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Middle);
            painter.circle_filled(pt(0.0, 0.36), sw * 0.8, color);
        }

        FluentIcon::Activity => {
            let wave = vec![
                pt(-0.92, 0.08),
                pt(-0.46, 0.08),
                pt(-0.22, -0.74),
                pt(0.16, 0.72),
                pt(0.46, -0.16),
                pt(0.66, 0.08),
                pt(0.92, 0.08),
            ];
            painter.add(egui::Shape::line(wave, stroke));
        }

        FluentIcon::Send => {
            let arrow = vec![pt(-0.84, 0.0), pt(0.84, 0.0)];
            painter.add(egui::Shape::line(arrow, stroke));
            let head = vec![pt(0.24, -0.56), pt(0.84, 0.0), pt(0.24, 0.56)];
            painter.add(egui::Shape::line(head, stroke));
        }

        FluentIcon::Receive => {
            painter.line_segment([pt(0.0, -0.82), pt(0.0, 0.54)], stroke);
            let head = vec![pt(-0.48, 0.08), pt(0.0, 0.56), pt(0.48, 0.08)];
            painter.add(egui::Shape::line(head, stroke));
            painter.line_segment([pt(-0.74, 0.86), pt(0.74, 0.86)], stroke);
        }

        FluentIcon::Play => {
            let tri = vec![pt(-0.46, -0.68), pt(0.72, 0.0), pt(-0.46, 0.68)];
            painter.add(egui::Shape::convex_polygon(tri, color, Stroke::NONE));
        }

        FluentIcon::Stop => {
            let sq = Rect::from_center_size(c, Vec2::splat(s * 0.56));
            painter.rect_filled(sq, CornerRadius::same(3), color);
        }

        FluentIcon::Copy => {
            let back = Rect::from_min_max(pt(-0.74, -0.78), pt(0.26, 0.34));
            let front = Rect::from_min_max(pt(-0.24, -0.32), pt(0.76, 0.80));
            painter.rect_stroke(
                back,
                CornerRadius::same(2),
                Stroke::new(sw, color.gamma_multiply(0.65)),
                StrokeKind::Middle,
            );
            painter.rect_stroke(front, CornerRadius::same(2), stroke, StrokeKind::Middle);
        }

        FluentIcon::Refresh => {
            let r = s * 0.36;
            let pts: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = -0.35 + (i as f32 / 16.0) * (PI * 1.62);
                    pos2(c.x + r * a.cos(), c.y + r * a.sin())
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
            // Arrow tip at top-right
            let tip = pos2(c.x + r * (-0.35f32).cos(), c.y + r * (-0.35f32).sin());
            painter.add(egui::Shape::line(
                vec![
                    tip + vec2(-s * 0.20, -s * 0.02),
                    tip,
                    tip + vec2(-s * 0.02, -s * 0.22),
                ],
                stroke,
            ));
        }

        FluentIcon::Key => {
            let head = pt(-0.42, 0.0);
            painter.circle_stroke(head, s * 0.20, stroke);
            painter.line_segment([pt(0.02, 0.0), pt(0.88, 0.0)], stroke);
            painter.line_segment([pt(0.54, 0.0), pt(0.54, 0.36)], stroke);
            painter.line_segment([pt(0.84, 0.0), pt(0.84, 0.32)], stroke);
        }

        FluentIcon::Sun => {
            painter.circle_stroke(c, s * 0.20, stroke);
            for i in 0..8 {
                let a = (i as f32 / 8.0) * PI * 2.0;
                let p0 = pos2(c.x + s * 0.31 * a.cos(), c.y + s * 0.31 * a.sin());
                let p1 = pos2(c.x + s * 0.43 * a.cos(), c.y + s * 0.43 * a.sin());
                painter.line_segment([p0, p1], stroke);
            }
        }

        FluentIcon::Moon => {
            let pts: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = -0.8 + (i as f32 / 16.0) * (PI * 1.45);
                    pos2(c.x + s * 0.36 * a.cos(), c.y + s * 0.36 * a.sin())
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
            let inner: Vec<Pos2> = (0..=12)
                .map(|i| {
                    let a = -0.65 + (i as f32 / 12.0) * (PI * 1.15);
                    pos2(
                        c.x + s * 0.14 + s * 0.26 * a.cos(),
                        c.y - s * 0.06 + s * 0.26 * a.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(inner, stroke));
        }

        FluentIcon::Contrast => {
            let r = s * 0.38;
            painter.circle_stroke(c, r, stroke);
            // Filled half circle on right
            let mut half: Vec<Pos2> = (0..=12)
                .map(|i| {
                    let a = -PI * 0.5 + (i as f32 / 12.0) * PI;
                    pos2(c.x + r * a.cos(), c.y + r * a.sin())
                })
                .collect();
            half.push(pos2(c.x, c.y + r));
            half.push(pos2(c.x, c.y - r));
            painter.add(egui::Shape::convex_polygon(half, color, Stroke::NONE));
        }

        FluentIcon::Tray => {
            let frame = Rect::from_min_max(pt(-0.82, -0.72), pt(0.82, 0.72));
            painter.rect_stroke(frame, CornerRadius::same(3), stroke, StrokeKind::Middle);
            painter.line_segment([pt(-0.76, 0.28), pt(0.76, 0.28)], stroke);
            painter.circle_filled(pt(0.46, 0.50), sw * 0.75, color);
        }

        FluentIcon::Radar => {
            let r = s * 0.40;
            painter.circle_stroke(c, r, stroke);
            painter.circle_stroke(
                c,
                r * 0.54,
                Stroke::new(sw * 0.85, color.gamma_multiply(0.65)),
            );
            painter.circle_filled(c, sw * 0.9, color);
            painter.line_segment([c, pos2(c.x + r * 0.72, c.y - r * 0.68)], stroke);
        }

        FluentIcon::Bolt => {
            let bolt = vec![
                pt(0.14, -0.90),
                pt(-0.62, 0.08),
                pt(-0.02, 0.08),
                pt(-0.16, 0.90),
                pt(0.62, -0.10),
                pt(0.02, -0.10),
            ];
            painter.add(egui::Shape::closed_line(bolt, stroke));
        }

        FluentIcon::Keyboard => {
            let body = Rect::from_min_max(pt(-0.90, -0.56), pt(0.90, 0.58));
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Middle);
            for gx in [-0.52f32, -0.18, 0.18, 0.52] {
                painter.circle_filled(pt(gx, -0.16), sw * 0.65, color);
            }
            painter.line_segment([pt(-0.46, 0.24), pt(0.46, 0.24)], stroke);
        }

        FluentIcon::Eye => {
            let top: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let t = i as f32 / 10.0;
                    let x = -0.88 + t * 1.76;
                    let y = -(t * (1.0 - t)) * 2.2;
                    pt(x, y)
                })
                .collect();
            let bot: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let t = i as f32 / 10.0;
                    let x = -0.88 + t * 1.76;
                    let y = (t * (1.0 - t)) * 2.2;
                    pt(x, y)
                })
                .collect();
            painter.add(egui::Shape::line(top, stroke));
            painter.add(egui::Shape::line(bot, stroke));
            painter.circle_filled(c, s * 0.13, color);
        }

        FluentIcon::EyeOff => {
            paint_icon(painter, rect, FluentIcon::Eye, color.gamma_multiply(0.55));
            painter.line_segment(
                [pt(-0.82, -0.78), pt(0.82, 0.78)],
                Stroke::new(sw * 1.15, color),
            );
        }

        FluentIcon::CheckCircle => {
            painter.circle_stroke(c, s * 0.42, stroke);
            painter.add(egui::Shape::line(
                vec![pt(-0.44, 0.04), pt(-0.10, 0.38), pt(0.48, -0.34)],
                stroke,
            ));
        }

        FluentIcon::InfoCircle => {
            painter.circle_stroke(c, s * 0.42, stroke);
            painter.circle_filled(pt(0.0, -0.38), sw * 0.85, color);
            painter.line_segment([pt(0.0, -0.04), pt(0.0, 0.48)], stroke);
        }

        FluentIcon::WarningTriangle => {
            let tri = vec![pt(0.0, -0.86), pt(0.86, 0.76), pt(-0.86, 0.76)];
            painter.add(egui::Shape::closed_line(tri, stroke));
            painter.line_segment([pt(0.0, -0.28), pt(0.0, 0.24)], stroke);
            painter.circle_filled(pt(0.0, 0.50), sw * 0.8, color);
        }

        FluentIcon::ErrorCircle => {
            painter.circle_stroke(c, s * 0.42, stroke);
            painter.line_segment([pt(-0.36, -0.36), pt(0.36, 0.36)], stroke);
            painter.line_segment([pt(0.36, -0.36), pt(-0.36, 0.36)], stroke);
        }

        FluentIcon::ChevronRight => {
            painter.add(egui::Shape::line(
                vec![pt(-0.22, -0.52), pt(0.32, 0.0), pt(-0.22, 0.52)],
                stroke,
            ));
        }

        FluentIcon::ChevronDown => {
            painter.add(egui::Shape::line(
                vec![pt(-0.52, -0.22), pt(0.0, 0.32), pt(0.52, -0.22)],
                stroke,
            ));
        }

        FluentIcon::ChevronUp => {
            painter.add(egui::Shape::line(
                vec![pt(-0.52, 0.22), pt(0.0, -0.32), pt(0.52, 0.22)],
                stroke,
            ));
        }

        FluentIcon::Headphones => {
            let arc: Vec<Pos2> = (0..=14)
                .map(|i| {
                    let a = PI + (i as f32 / 14.0) * PI;
                    pos2(
                        c.x + s * 0.36 * a.cos(),
                        c.y + s * 0.04 + s * 0.36 * a.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(arc, stroke));
            let left_cup = Rect::from_min_max(pt(-0.88, 0.04), pt(-0.46, 0.78));
            let right_cup = Rect::from_min_max(pt(0.46, 0.04), pt(0.88, 0.78));
            painter.rect_stroke(left_cup, CornerRadius::same(2), stroke, StrokeKind::Middle);
            painter.rect_stroke(right_cup, CornerRadius::same(2), stroke, StrokeKind::Middle);
        }

        FluentIcon::HeadphonesOff => {
            paint_icon(
                painter,
                rect,
                FluentIcon::Headphones,
                color.gamma_multiply(0.55),
            );
            painter.line_segment(
                [pt(-0.85, -0.82), pt(0.85, 0.82)],
                Stroke::new(sw * 1.25, color),
            );
        }

        FluentIcon::Phone => {
            let handset = vec![
                pt(-0.74, -0.58),
                pt(-0.34, -0.78),
                pt(-0.14, -0.30),
                pt(-0.36, -0.06),
                pt(0.06, 0.36),
                pt(0.30, 0.14),
                pt(0.78, 0.34),
                pt(0.58, 0.74),
                pt(0.14, 0.72),
                pt(-0.38, 0.38),
                pt(-0.72, -0.14),
            ];
            painter.add(egui::Shape::closed_line(handset, stroke));
        }

        FluentIcon::PhoneOff => {
            // Horizontal hang-up receiver silhouette
            let arc: Vec<Pos2> = (0..=14)
                .map(|i| {
                    let a = PI + (i as f32 / 14.0) * PI;
                    pos2(
                        c.x + s * 0.40 * a.cos(),
                        c.y + s * 0.16 + s * 0.24 * a.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(arc, Stroke::new(sw * 1.2, color)));
            painter.rect_filled(
                Rect::from_min_max(pt(-0.92, 0.06), pt(-0.46, 0.42)),
                CornerRadius::same(2),
                color,
            );
            painter.rect_filled(
                Rect::from_min_max(pt(0.46, 0.06), pt(0.92, 0.42)),
                CornerRadius::same(2),
                color,
            );
        }

        FluentIcon::MessageSquare => {
            let box_pts = vec![
                pt(-0.82, -0.68),
                pt(0.82, -0.68),
                pt(0.82, 0.42),
                pt(-0.22, 0.42),
                pt(-0.68, 0.80),
                pt(-0.56, 0.42),
                pt(-0.82, 0.42),
            ];
            painter.add(egui::Shape::closed_line(box_pts, stroke));
            painter.line_segment([pt(-0.44, -0.26), pt(0.44, -0.26)], stroke);
            painter.line_segment([pt(-0.44, 0.08), pt(0.18, 0.08)], stroke);
        }

        FluentIcon::Settings => {
            painter.circle_stroke(c, s * 0.19, stroke);
            painter.circle_stroke(c, s * 0.34, Stroke::new(sw * 0.85, color));
            for i in 0..8 {
                let a = (i as f32 / 8.0) * PI * 2.0;
                let p0 = pos2(c.x + s * 0.34 * a.cos(), c.y + s * 0.34 * a.sin());
                let p1 = pos2(c.x + s * 0.44 * a.cos(), c.y + s * 0.44 * a.sin());
                painter.line_segment([p0, p1], Stroke::new(sw * 1.15, color));
            }
        }

        FluentIcon::Trash => {
            painter.line_segment([pt(-0.76, -0.52), pt(0.76, -0.52)], stroke);
            painter.line_segment([pt(-0.28, -0.82), pt(0.28, -0.82)], stroke);
            let body = Rect::from_min_max(pt(-0.56, -0.52), pt(0.56, 0.84));
            painter.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Middle);
            painter.line_segment([pt(-0.18, -0.18), pt(-0.18, 0.54)], stroke);
            painter.line_segment([pt(0.18, -0.18), pt(0.18, 0.54)], stroke);
        }

        FluentIcon::Mixer => {
            let cols = [(-0.56f32, -0.22f32), (0.0, 0.28), (0.56, -0.36)];
            let knob_r = s * 0.10;
            for (x, ky) in cols {
                let top = pt(x, -0.86);
                let bot = pt(x, 0.86);
                let k = pt(x, ky);
                painter.line_segment([top, pos2(k.x, k.y - knob_r)], stroke);
                painter.line_segment([pos2(k.x, k.y + knob_r), bot], stroke);
                painter.circle_filled(k, knob_r, color);
            }
        }

        FluentIcon::ScreenShare => {
            // Monitor bezel
            let screen = Rect::from_min_max(pt(-0.88, -0.74), pt(0.88, 0.42));
            painter.rect_stroke(screen, CornerRadius::same(3), stroke, StrokeKind::Middle);
            // Stand stem & base
            painter.line_segment([pt(0.0, 0.42), pt(0.0, 0.80)], stroke);
            painter.line_segment([pt(-0.44, 0.80), pt(0.44, 0.80)], stroke);
            // Upward broadcast arrow inside display
            painter.line_segment([pt(0.0, 0.18), pt(0.0, -0.44)], stroke);
            painter.add(egui::Shape::line(
                vec![pt(-0.30, -0.14), pt(0.0, -0.46), pt(0.30, -0.14)],
                stroke,
            ));
        }

        FluentIcon::ScreenShareOff => {
            paint_icon(
                painter,
                rect,
                FluentIcon::ScreenShare,
                color.gamma_multiply(0.55),
            );
            painter.line_segment(
                [pt(-0.86, -0.82), pt(0.86, 0.82)],
                Stroke::new(sw * 1.25, color),
            );
        }

        FluentIcon::WindowApp => {
            let win = Rect::from_min_max(pt(-0.86, -0.70), pt(0.86, 0.72));
            painter.rect_stroke(win, CornerRadius::same(3), stroke, StrokeKind::Middle);
            painter.line_segment([pt(-0.82, -0.26), pt(0.82, -0.26)], stroke);
            painter.circle_filled(pt(-0.56, -0.48), sw * 0.65, color);
            painter.circle_filled(pt(-0.28, -0.48), sw * 0.65, color);
        }

        FluentIcon::Maximize => {
            let b = 0.78_f32;
            let l = 0.34_f32;
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                painter.add(egui::Shape::line(
                    vec![pt(sx * b, sy * l), pt(sx * b, sy * b), pt(sx * l, sy * b)],
                    stroke,
                ));
            }
        }

        FluentIcon::Minimize => {
            let b = 0.82_f32;
            let i = 0.34_f32;
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                painter.add(egui::Shape::line(
                    vec![pt(sx * i, sy * b), pt(sx * i, sy * i), pt(sx * b, sy * i)],
                    stroke,
                ));
            }
        }

        FluentIcon::Camera => {
            let body = Rect::from_min_max(pt(-0.88, -0.58), pt(0.32, 0.58));
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Middle);
            let lens = vec![
                pt(0.32, -0.22),
                pt(0.88, -0.56),
                pt(0.88, 0.56),
                pt(0.32, 0.22),
            ];
            painter.add(egui::Shape::closed_line(lens, stroke));
        }

        FluentIcon::CameraOff => {
            paint_icon(
                painter,
                rect,
                FluentIcon::Camera,
                color.gamma_multiply(0.55),
            );
            painter.line_segment(
                [pt(-0.86, -0.82), pt(0.86, 0.82)],
                Stroke::new(sw * 1.25, color),
            );
        }

        FluentIcon::Pin => {
            // Crisp diagonal pushpin silhouette
            painter.add(egui::Shape::closed_line(
                vec![
                    pt(-0.20, -0.88),
                    pt(0.76, 0.08),
                    pt(0.46, 0.20),
                    pt(0.08, -0.18),
                    pt(-0.24, 0.28),
                    pt(-0.46, 0.06),
                    pt(-0.08, -0.32),
                    pt(-0.32, -0.58),
                ],
                stroke,
            ));
            painter.line_segment(
                [pt(-0.35, 0.17), pt(-0.82, 0.82)],
                Stroke::new(sw * 1.1, color),
            );
        }

        FluentIcon::ZoomIn => {
            let lc = pos2(c.x - s * 0.07, c.y - s * 0.07);
            let r = s * 0.28;
            painter.circle_stroke(lc, r, stroke);
            painter.line_segment([lc + vec2(r * 0.72, r * 0.72), pt(0.84, 0.84)], stroke);
            painter.line_segment(
                [lc + vec2(-r * 0.45, 0.0), lc + vec2(r * 0.45, 0.0)],
                stroke,
            );
            painter.line_segment(
                [lc + vec2(0.0, -r * 0.45), lc + vec2(0.0, r * 0.45)],
                stroke,
            );
        }

        FluentIcon::ZoomOut => {
            let lc = pos2(c.x - s * 0.07, c.y - s * 0.07);
            let r = s * 0.28;
            painter.circle_stroke(lc, r, stroke);
            painter.line_segment([lc + vec2(r * 0.72, r * 0.72), pt(0.84, 0.84)], stroke);
            painter.line_segment(
                [lc + vec2(-r * 0.45, 0.0), lc + vec2(r * 0.45, 0.0)],
                stroke,
            );
        }

        FluentIcon::Sparkles => {
            let star = vec![
                pt(0.0, -0.88),
                pt(0.22, -0.22),
                pt(0.88, 0.0),
                pt(0.22, 0.22),
                pt(0.0, 0.88),
                pt(-0.22, 0.22),
                pt(-0.88, 0.0),
                pt(-0.22, -0.22),
            ];
            painter.add(egui::Shape::closed_line(star, stroke));
        }
    }
}
