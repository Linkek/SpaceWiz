//! Shared visual defaults and form controls for the Wiz desktop apps.

use egui::{Color32, CornerRadius, FontId, Stroke, vec2};

pub const BG: Color32 = Color32::from_rgb(17, 21, 28);
pub const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
pub const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
pub const LINE: Color32 = Color32::from_rgb(45, 54, 67);
pub const TEXT: Color32 = Color32::from_rgb(235, 239, 244);
pub const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
pub const ACCENT: Color32 = Color32::from_rgb(111, 226, 189);

pub const CONTROL_HEIGHT: f32 = 32.0;

pub fn text_edit<'a>(ui: &egui::Ui, text: &'a mut String) -> egui::TextEdit<'a> {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
    // TextEdit sizes its frame from the font and margins.
    let vertical_margin = (CONTROL_HEIGHT - row_height).round().max(0.0) as i8;
    egui::TextEdit::singleline(text)
        .font(font)
        .margin(egui::Margin {
            left: 10,
            right: 10,
            top: vertical_margin / 2,
            bottom: vertical_margin - vertical_margin / 2,
        })
        .vertical_align(egui::Align::Center)
}

pub fn configure(context: &egui::Context) {
    let style = egui::Style {
        visuals: egui::Visuals::dark(),
        ..Default::default()
    };
    let mut style = style;
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = PANEL;
    style.visuals.extreme_bg_color = BG;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.25);
    style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    for (state, fill) in [
        (&mut style.visuals.widgets.inactive, SURFACE),
        (
            &mut style.visuals.widgets.hovered,
            Color32::from_rgb(43, 55, 66),
        ),
        (
            &mut style.visuals.widgets.active,
            Color32::from_rgb(49, 72, 72),
        ),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0_f32, LINE);
        state.corner_radius = CornerRadius::same(7);
    }
    style.spacing.item_spacing = vec2(9.0, 9.0);
    style.spacing.button_padding = vec2(12.0, 7.0);
    style.spacing.interact_size.y = CONTROL_HEIGHT;
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(12.0));
    context.set_global_style(style);
}

/// Activity track for a filesystem walk whose final entry count is still unknown.
pub fn activity_bar(ui: &mut egui::Ui) {
    let (track, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 4.0), egui::Sense::hover());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::ProgressIndicator, true, "Scanning files")
    });
    if ui.is_rect_visible(track) {
        let phase = ui.input(|input| input.time).rem_euclid(2.4) / 2.4;
        let width = track.width() * 0.22;
        let offset = (1.0 - (phase * std::f64::consts::TAU).cos()) as f32 * 0.5;
        let left = track.left() + offset * (track.width() - width);
        let marker =
            egui::Rect::from_min_size(egui::pos2(left, track.top()), vec2(width, track.height()));
        ui.painter().rect_filled(track, 2, LINE);
        ui.painter().rect_filled(marker, 2, ACCENT);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(66));
    }
}
