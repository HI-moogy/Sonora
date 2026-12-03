//! Icons drawn with shapes rather than emoji or font symbols, so they look
//! the same on every PC, take the theme's colors, and match Sonora's style:
//! the clip player's rounded buttons (the main one in the coral accent like
//! the app icon), and icons on ordinary buttons, fields and notes.

use eframe::egui::{self, pos2, vec2, Color32, CornerRadius, Pos2, Rect, Sense, Shape, Stroke, StrokeKind};

use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// Back to the start: a bar and a left-pointing triangle.
    ToStart,
    /// Skip back: two left-pointing triangles.
    Back,
    Play,
    Pause,
    /// Skip forward: two right-pointing triangles.
    Forward,
    /// To the end: a right-pointing triangle and a bar.
    ToEnd,
    /// The previous or next item: one triangle.
    Previous,
    Next,
    /// Split here: scissors.
    Split,
    /// Settings: a gear.
    Settings,
    /// Close: a cross.
    Close,
    /// Search: a magnifying glass.
    Search,
    /// A warning: an amber triangle with an exclamation mark (its own colors).
    Warning,
    /// Go back to where you came from: an arrow pointing left.
    Return,
}

/// A triangle pointing left or right, `size` tall, centered on `center`.
fn triangle(center: Pos2, size: f32, right: bool, color: Color32) -> Shape {
    let half = size / 2.0;
    let width = size * 0.85;
    let (tip, back) = if right { (center.x + width / 2.0, center.x - width / 2.0) } else { (center.x - width / 2.0, center.x + width / 2.0) };
    Shape::convex_polygon(
        vec![pos2(back, center.y - half), pos2(tip, center.y), pos2(back, center.y + half)],
        color,
        Stroke::NONE,
    )
}

/// Draws `icon` about `size` across, centered on `center`.
pub fn paint(painter: &egui::Painter, icon: Icon, center: Pos2, size: f32, color: Color32) {
    let s = size;
    let line = |width: f32| Stroke::new((s * width).max(1.2), color);
    match icon {
        Icon::Settings => {
            painter.circle_stroke(center, s * 0.27, line(0.13));
            for tooth in 0..8 {
                let direction = egui::Vec2::angled(tooth as f32 * std::f32::consts::FRAC_PI_4);
                painter.line_segment([center + direction * s * 0.30, center + direction * s * 0.48], line(0.17));
            }
        }
        Icon::Close => {
            let d = s * 0.36;
            painter.line_segment([center + vec2(-d, -d), center + vec2(d, d)], line(0.12));
            painter.line_segment([center + vec2(-d, d), center + vec2(d, -d)], line(0.12));
        }
        Icon::Search => {
            painter.circle_stroke(center + vec2(-s * 0.08, -s * 0.08), s * 0.29, line(0.12));
            painter.line_segment([center + vec2(s * 0.14, s * 0.14), center + vec2(s * 0.44, s * 0.44)], line(0.14));
        }
        Icon::Warning => {
            let amber = theme::warning();
            let mark = Stroke::new((s * 0.12).max(1.2), theme::text_on(amber));
            let triangle = vec![center + vec2(0.0, -s * 0.46), center + vec2(s * 0.52, s * 0.44), center + vec2(-s * 0.52, s * 0.44)];
            painter.add(Shape::convex_polygon(triangle, amber, Stroke::NONE));
            painter.line_segment([center + vec2(0.0, -s * 0.14), center + vec2(0.0, s * 0.14)], mark);
            painter.circle_filled(center + vec2(0.0, s * 0.28), (s * 0.065).max(0.8), mark.color);
        }
        Icon::Return => {
            let head = vec![center + vec2(-s * 0.02, -s * 0.36), center + vec2(-s * 0.40, 0.0), center + vec2(-s * 0.02, s * 0.36)];
            painter.add(Shape::line(head, line(0.12)));
            painter.line_segment([center + vec2(-s * 0.40, 0.0), center + vec2(s * 0.42, 0.0)], line(0.12));
        }
        Icon::Play => {
            // Nudged right: a triangle's visual center is left of its box's.
            painter.add(triangle(center + vec2(s * 0.08, 0.0), s, true, color));
        }
        Icon::Pause => {
            for dx in [-0.22, 0.22] {
                let bar = Rect::from_center_size(center + vec2(s * dx, 0.0), vec2(s * 0.24, s));
                painter.rect_filled(bar, CornerRadius::same(2), color);
            }
        }
        Icon::Back | Icon::Forward => {
            let right = icon == Icon::Forward;
            for dx in [-0.26, 0.26] {
                painter.add(triangle(center + vec2(s * dx, 0.0), s * 0.8, right, color));
            }
        }
        Icon::ToStart | Icon::ToEnd => {
            let side = if icon == Icon::ToEnd { 1.0 } else { -1.0 };
            let bar = Rect::from_center_size(center + vec2(side * s * 0.38, 0.0), vec2(s * 0.16, s * 0.8));
            painter.rect_filled(bar, CornerRadius::same(1), color);
            painter.add(triangle(center + vec2(-side * s * 0.08, 0.0), s * 0.8, icon == Icon::ToEnd, color));
        }
        Icon::Split => {
            // Two blades crossing, each ending in a finger ring on the left.
            let stroke = Stroke::new((s * 0.14).max(1.5), color);
            for side in [-1.0, 1.0] {
                let ring = center + vec2(-s * 0.32, side * s * 0.28);
                painter.circle_stroke(ring, s * 0.17, stroke);
                painter.line_segment([ring + vec2(s * 0.14, -side * s * 0.08), center + vec2(s * 0.5, -side * s * 0.34)], stroke);
            }
        }
        Icon::Previous | Icon::Next => {
            let right = icon == Icon::Next;
            let nudge = if right { 0.08 } else { -0.08 };
            painter.add(triangle(center + vec2(s * nudge, 0.0), s, right, color));
        }
    }
}

/// Colors for a button: its fill, its outline and its icon.
fn colors(accent: bool, enabled: bool, hovered: bool) -> (Color32, Stroke, Color32) {
    let on_accent = theme::on_accent();
    match (accent, enabled) {
        (true, true) => (if hovered { theme::accent().linear_multiply(1.1) } else { theme::accent() }, Stroke::NONE, on_accent),
        (true, false) => (theme::accent().linear_multiply(0.35), Stroke::NONE, on_accent),
        (false, true) => (if hovered { theme::raised_hover() } else { theme::raised() }, Stroke::new(1.0, theme::border()), theme::text()),
        (false, false) => (theme::raised().linear_multiply(0.5), Stroke::new(1.0, theme::border()), theme::text_muted()),
    }
}

/// Draws a button of `size` and returns its response.
fn round_button(ui: &mut egui::Ui, icon: Icon, size: egui::Vec2, radius: u8, accent: bool, icon_size: f32, enabled: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect.expand(1.0));
        let (fill, stroke, color) = colors(accent, enabled, enabled && response.hovered());
        painter.rect(rect, CornerRadius::same(radius), fill, stroke, StrokeKind::Inside);
        let pressed = response.is_pointer_button_down_on();
        let center = rect.center() + if pressed { vec2(0.0, 1.0) } else { vec2(0.0, 0.0) };
        paint(&painter, icon, center, icon_size, color);
    }
    response
}

/// A rounded button showing `icon`. `primary` fills it with the accent
/// color (the main action, like play).
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, primary: bool, enabled: bool) -> egui::Response {
    if primary {
        round_button(ui, icon, vec2(46.0, 38.0), 19, true, 15.0, enabled)
    } else {
        round_button(ui, icon, vec2(38.0, 32.0), 8, false, 12.0, enabled)
    }
}

/// A big square accent button, `size` wide, beside something it moves
/// through (the previous and next clip, either side of the video).
pub fn big_icon_button(ui: &mut egui::Ui, icon: Icon, size: f32, enabled: bool) -> egui::Response {
    round_button(ui, icon, vec2(size, size), 12, true, size * 0.36, enabled)
}

/// The height of an ordinary text button, so icon buttons line up with them.
fn button_height(ui: &egui::Ui) -> f32 {
    let text = ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y;
    text.max(ui.spacing().interact_size.y)
}

/// An ordinary button (framed like "Save clip") showing only `icon`;
/// `selected` while what it opens is open. `label` names it for screen
/// readers.
pub fn small_button(ui: &mut egui::Ui, icon: Icon, selected: bool, label: &str) -> egui::Response {
    let height = button_height(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(height * 1.3, height), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, label));
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact_selectable(&response, selected);
        let rect = rect.expand(visuals.expansion);
        ui.painter().rect(rect, visuals.corner_radius, visuals.weak_bg_fill, visuals.bg_stroke, StrokeKind::Inside);
        paint(ui.painter(), icon, rect.center(), height * 0.58, visuals.text_color());
    }
    response
}

/// A frameless close button (a cross), for a panel's corner.
pub fn close_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let side = button_height(ui);
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        if response.hovered() {
            ui.painter().rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
        }
        let color = if response.hovered() { visuals.text_color() } else { theme::text_muted() };
        paint(ui.painter(), Icon::Close, rect.center(), side * 0.42, color);
    }
    response
}

/// An ordinary button with `icon` before its `text`, like "← Clips".
pub fn labeled_button(ui: &mut egui::Ui, icon: Icon, text: &str) -> egui::Response {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER);
    let padding = ui.spacing().button_padding;
    let icon_size = galley.size().y * 0.8;
    let gap = ui.spacing().icon_spacing;
    let size = vec2(padding.x * 2.0 + icon_size + gap + galley.size().x, button_height(ui));
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, text));
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        let rect = rect.expand(visuals.expansion);
        ui.painter().rect(rect, visuals.corner_radius, visuals.weak_bg_fill, visuals.bg_stroke, StrokeKind::Inside);
        let icon_center = pos2(rect.left() + padding.x + icon_size / 2.0, rect.center().y);
        paint(ui.painter(), icon, icon_center, icon_size, visuals.text_color());
        let text_pos = pos2(icon_center.x + icon_size / 2.0 + gap, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(text_pos, galley, visuals.text_color());
    }
    response
}

/// A warning in amber, after a warning sign, wrapping as a label does.
pub fn warning(ui: &mut egui::Ui, text: &str, small: bool) {
    let style = if small { egui::TextStyle::Small } else { egui::TextStyle::Body };
    let row = ui.text_style_height(&style);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, _) = ui.allocate_exact_size(vec2(row, row), Sense::hover());
        paint(ui.painter(), Icon::Warning, rect.center(), row * 0.85, theme::warning());
        ui.add(egui::Label::new(egui::RichText::new(text).text_style(style).color(theme::warning())).wrap());
    });
}

/// A one-line text field, as wide as there's room, with a magnifying glass
/// before what's typed.
pub fn search_field(ui: &mut egui::Ui, text: &mut String, hint: &str) -> egui::Response {
    let row = ui.text_style_height(&egui::TextStyle::Body);
    let icon_room = (row + 10.0) as i8;
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .desired_width(f32::INFINITY)
            .margin(egui::Margin { left: icon_room, right: 4, top: 2, bottom: 2 }),
    );
    let center = pos2(response.rect.left() + 4.0 + row / 2.0, response.rect.center().y);
    paint(ui.painter(), Icon::Search, center, row * 0.8, theme::text_muted());
    response
}
