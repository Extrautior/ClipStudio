//! Clip Studio design system: tokens, fonts, global egui style and the
//! shared component vocabulary. Every screen draws with these helpers so the
//! application keeps one visual language. See DESIGN.md "Clip Studio".
//!
//! Rules of the system (short form):
//! - Matte graphite surfaces; the gameplay footage carries the colour.
//! - Silver (`ACCENT`) marks the single primary action, the playhead, the
//!   active tool/destination and keyboard focus. No blue, no glow, no gradients.
//! - Surfaces are separated by tone, not by borders. Borders are 1 px `LINE`
//!   and only where tone alone cannot separate (menus, dialogs, inputs).
//! - Text never goes below 12 px. Body 13, emphasised labels 13 semibold,
//!   section titles 15 semibold, page titles 20 semibold.
#![allow(dead_code)]

use super::icons;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin,
    Rect, Response, RichText, Sense, Shadow, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, WidgetType,
    pos2, vec2,
};
use std::sync::Arc;

// ---------------------------------------------------------------- colours --

/// Window chrome, workspace background and page background.
pub const BG: Color32 = Color32::from_rgb(0x11, 0x12, 0x14);
/// Panels that sit on the workspace: tool rail, inspector, timeline, sidebars.
pub const PANEL: Color32 = Color32::from_rgb(0x17, 0x18, 0x1B);
/// Floating surfaces: menus, popovers, dialogs, toasts, cards on hover.
pub const RAISED: Color32 = Color32::from_rgb(0x1E, 0x1F, 0x23);
/// Default fill of secondary buttons and segmented tracks.
pub const CONTROL: Color32 = Color32::from_rgb(0x25, 0x26, 0x2A);
pub const CONTROL_HOVER: Color32 = Color32::from_rgb(0x2E, 0x30, 0x34);
/// Pressed controls and the selected item of a group.
pub const CONTROL_ACTIVE: Color32 = Color32::from_rgb(0x38, 0x3A, 0x3F);
/// Inset well for text fields.
pub const FIELD: Color32 = Color32::from_rgb(0x0F, 0x10, 0x12);
/// The video stage behind the preview.
pub const STAGE: Color32 = Color32::from_rgb(0x0A, 0x0A, 0x0B);
/// Hairline separators.
pub const LINE: Color32 = Color32::from_rgb(0x25, 0x26, 0x2B);
/// Input borders and stronger separation.
pub const LINE_STRONG: Color32 = Color32::from_rgb(0x34, 0x36, 0x3B);

pub const TEXT: Color32 = Color32::from_rgb(0xEC, 0xED, 0xEF);
/// Secondary text. ≥ 7:1 on PANEL.
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0xA1, 0xA4, 0xAB);
/// Disabled text, ruler minor ticks, placeholder glyphs. Never for content.
pub const TEXT_FAINT: Color32 = Color32::from_rgb(0x6E, 0x71, 0x78);

/// Silver accent: the one primary action, playhead, active indicator.
pub const ACCENT: Color32 = Color32::from_rgb(0xDA, 0xDD, 0xE2);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0xF2, 0xF3, 0xF5);
/// Text and icons drawn on an `ACCENT` fill.
pub const ON_ACCENT: Color32 = Color32::from_rgb(0x12, 0x13, 0x15);
pub const FOCUS: Color32 = Color32::from_rgb(0xC8, 0xCC, 0xD2);

pub const DANGER: Color32 = Color32::from_rgb(0xE0, 0x79, 0x6F);
pub const DANGER_FILL: Color32 = Color32::from_rgb(0x3A, 0x20, 0x22);
pub const SUCCESS: Color32 = Color32::from_rgb(0x86, 0xB8, 0x94);
pub const WARNING: Color32 = Color32::from_rgb(0xD6, 0xB5, 0x6E);
/// Windows close-button hover. Muted relative to the stock #C42B1C.
pub const CLOSE_HOVER: Color32 = Color32::from_rgb(0xB8, 0x3B, 0x32);

// Timeline and object hues. Desaturated so the interface stays near
// monochrome; use them for block edges, waveform strokes and small marks,
// and at low alpha (`tint`) for block fills.
pub const TRACK_VIDEO: Color32 = Color32::from_rgb(0x8C, 0x96, 0xA3);
pub const TRACK_TEXT: Color32 = Color32::from_rgb(0xB4, 0x9A, 0x6A);
pub const TRACK_BLUR: Color32 = Color32::from_rgb(0x7E, 0x9A, 0xAE);
pub const AUDIO_ALL: Color32 = Color32::from_rgb(0xA7, 0xAC, 0xB4);
pub const AUDIO_GAME: Color32 = Color32::from_rgb(0x7F, 0x9B, 0xB8);
pub const AUDIO_DISCORD: Color32 = Color32::from_rgb(0x9C, 0x93, 0xC4);
pub const AUDIO_MIC: Color32 = Color32::from_rgb(0x8D, 0xB5, 0x96);
pub const AUDIO_OTHER: Color32 = Color32::from_rgb(0xB5, 0xA2, 0x7E);

/// Colour for an audio source by its display name. Stable across screens.
pub fn audio_hue(name: &str) -> Color32 {
    let lower = name.to_ascii_lowercase();
    if lower.contains("all") || lower.contains("mix") || lower.contains("combined") {
        AUDIO_ALL
    } else if lower.contains("discord") || lower.contains("voice") || lower.contains("chat") {
        AUDIO_DISCORD
    } else if lower.contains("mic") {
        AUDIO_MIC
    } else if lower.contains("game") || lower.contains("desktop") || lower.contains("system") {
        AUDIO_GAME
    } else {
        AUDIO_OTHER
    }
}

/// Icon for an audio source by its display name.
pub fn audio_icon(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("all") || lower.contains("mix") || lower.contains("combined") {
        icons::WAVEFORM
    } else if lower.contains("discord") {
        icons::DISCORD_LOGO
    } else if lower.contains("mic") {
        icons::MICROPHONE
    } else if lower.contains("game") {
        icons::GAME_CONTROLLER
    } else {
        icons::SPEAKER_HIGH
    }
}

/// `color` at `alpha` (0–255), premultiplied for egui.
pub fn tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

// ------------------------------------------------------- spacing & shape --

pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const S5: f32 = 24.0;
pub const S6: f32 = 32.0;

pub const R_SM: u8 = 4;
pub const R: u8 = 6;
pub const R_LG: u8 = 8;

/// Standard control height (buttons, fields, dropdowns).
pub const H: f32 = 30.0;
/// Dense control height (timeline toolbar, track headers, menus).
pub const H_SM: f32 = 26.0;

pub const TITLE_BAR_H: f32 = 44.0;
pub const TOOL_RAIL_W: f32 = 68.0;
pub const INSPECTOR_W: f32 = 300.0;

// ---------------------------------------------------------------- type ----

pub const SIZE_SMALL: f32 = 12.0;
pub const SIZE_BODY: f32 = 13.0;
pub const SIZE_SECTION: f32 = 15.0;
pub const SIZE_TITLE: f32 = 20.0;

const SEMIBOLD: &str = "semibold";
const ICONS: &str = "icons";

pub fn body() -> FontId {
    FontId::proportional(SIZE_BODY)
}
pub fn small() -> FontId {
    FontId::proportional(SIZE_SMALL)
}
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}
pub fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(ICONS.into()))
}
/// Tabular time display. Segoe UI figures are tabular by default.
pub fn timecode(size: f32) -> FontId {
    FontId::proportional(size)
}

/// Section title used in inspectors, settings and dialogs.
pub fn section_text(text: impl Into<String>) -> RichText {
    RichText::new(text).font(semibold(SIZE_SECTION)).color(TEXT)
}
pub fn label_text(text: impl Into<String>) -> RichText {
    RichText::new(text).font(body()).color(TEXT)
}
pub fn muted_text(text: impl Into<String>) -> RichText {
    RichText::new(text).font(body()).color(TEXT_MUTED)
}
pub fn small_text(text: impl Into<String>) -> RichText {
    RichText::new(text).font(small()).color(TEXT_MUTED)
}
pub fn strong_text(text: impl Into<String>) -> RichText {
    RichText::new(text).font(semibold(SIZE_BODY)).color(TEXT)
}
/// An icon glyph as rich text (for menus and labels).
pub fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).font(icon_font(size))
}

// ------------------------------------------------------------ install ----

fn system_font(file: &str) -> Option<Vec<u8>> {
    let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    std::fs::read(std::path::Path::new(&windows).join("Fonts").join(file)).ok()
}

/// Installs fonts and the global egui style. Call once at startup.
pub fn install(context: &egui::Context) {
    install_fonts(context);
    install_style(context);
}

fn install_fonts(context: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "phosphor".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../../../assets/fonts/Phosphor.ttf"
        ))),
    );
    let regular = system_font("segoeui.ttf");
    let semibold = system_font("seguisb.ttf");
    let mono = system_font("CascadiaMono.ttf").or_else(|| system_font("consola.ttf"));
    let defaults = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut proportional = Vec::new();
    if let Some(bytes) = regular {
        fonts
            .font_data
            .insert("segoe".into(), Arc::new(FontData::from_owned(bytes)));
        proportional.push("segoe".to_owned());
    }
    proportional.push("phosphor".to_owned());
    proportional.extend(defaults.iter().cloned());
    let mut strong = Vec::new();
    if let Some(bytes) = semibold {
        fonts.font_data.insert(
            "segoe-semibold".into(),
            Arc::new(FontData::from_owned(bytes)),
        );
        strong.push("segoe-semibold".to_owned());
    }
    strong.extend(proportional.iter().cloned());
    fonts
        .families
        .insert(FontFamily::Proportional, proportional);
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD.into()), strong);
    fonts
        .families
        .insert(FontFamily::Name(ICONS.into()), vec!["phosphor".to_owned()]);
    if let Some(bytes) = mono {
        fonts
            .font_data
            .insert("mono".into(), Arc::new(FontData::from_owned(bytes)));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            family.insert(0, "mono".to_owned());
        }
    }
    context.set_fonts(fonts);
}

fn install_style(context: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = RAISED;
    visuals.window_stroke = Stroke::new(1.0_f32, LINE_STRONG);
    visuals.window_corner_radius = CornerRadius::same(R_LG + 2);
    visuals.menu_corner_radius = CornerRadius::same(R_LG);
    visuals.window_shadow = Shadow {
        offset: [0, 12],
        blur: 32,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(90),
    };
    visuals.extreme_bg_color = FIELD;
    visuals.text_edit_bg_color = Some(FIELD);
    visuals.faint_bg_color = PANEL;
    visuals.code_bg_color = CONTROL;
    visuals.override_text_color = None;
    visuals.hyperlink_color = ACCENT;
    visuals.warn_fg_color = WARNING;
    visuals.error_fg_color = DANGER;
    visuals.selection.bg_fill = Color32::from_rgb(0x4A, 0x4D, 0x54);
    visuals.selection.stroke = Stroke::new(1.0_f32, TEXT);
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;
    visuals.striped = false;
    visuals.indent_has_left_vline = false;
    visuals.collapsing_header_frame = false;
    visuals.button_frame = true;
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);

    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = PANEL;
    widgets.noninteractive.weak_bg_fill = PANEL;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MUTED);
    widgets.inactive.bg_fill = CONTROL;
    widgets.inactive.weak_bg_fill = CONTROL;
    // Same tone as CONTROL fills (invisible on buttons) but outlines
    // inset FIELD wells so text inputs read as editable on any surface.
    widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x2A, 0x2B, 0x30));
    widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    widgets.hovered.bg_fill = CONTROL_HOVER;
    widgets.hovered.weak_bg_fill = CONTROL_HOVER;
    widgets.hovered.bg_stroke = Stroke::new(1.0_f32, LINE_STRONG);
    widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT);
    widgets.hovered.expansion = 0.0;
    widgets.active.bg_fill = CONTROL_ACTIVE;
    widgets.active.weak_bg_fill = CONTROL_ACTIVE;
    widgets.active.bg_stroke = Stroke::new(1.0_f32, FOCUS);
    widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT);
    widgets.active.expansion = 0.0;
    widgets.open.bg_fill = CONTROL_ACTIVE;
    widgets.open.weak_bg_fill = CONTROL_ACTIVE;
    widgets.open.bg_stroke = Stroke::new(1.0_f32, LINE_STRONG);
    widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT);
    for widget in [
        &mut widgets.noninteractive,
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        widget.corner_radius = CornerRadius::same(R);
    }
    context.set_visuals(visuals);

    let mut style = (*context.style()).clone();
    style.spacing.item_spacing = vec2(S2, S2);
    style.spacing.button_padding = vec2(12.0, 6.0);
    style.spacing.interact_size = vec2(40.0, H);
    style.spacing.menu_margin = Margin::same(4);
    // A compact, predictable menu column. `Popup` menus still shrink to their
    // content (see `menu_item`); this keeps menu-bar style menus narrow too.
    style.spacing.menu_width = 220.0;
    style.spacing.menu_spacing = 2.0;
    style.spacing.window_margin = Margin::same(20);
    style.spacing.combo_width = 160.0;
    style.spacing.slider_width = 160.0;
    style.spacing.icon_width = 16.0;
    style.spacing.icon_width_inner = 10.0;
    style.spacing.icon_spacing = 8.0;
    style.spacing.scroll = egui::style::ScrollStyle::thin();
    style.spacing.scroll.floating = true;
    style.spacing.scroll.bar_width = 8.0;
    style.interaction.tooltip_delay = 0.35;
    style.text_styles = [
        (egui::TextStyle::Small, small()),
        (egui::TextStyle::Body, body()),
        (egui::TextStyle::Button, body()),
        (egui::TextStyle::Heading, semibold(SIZE_TITLE)),
        (egui::TextStyle::Monospace, FontId::monospace(12.5)),
    ]
    .into();
    context.set_style(style);
}

// --------------------------------------------------------------- frames ---

/// Panel frame (tool rail, inspector, timeline region).
pub fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(PANEL)
        .inner_margin(Margin::same(S3 as i8))
}
/// Floating surface (menus, toasts, popovers).
pub fn raised_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0_f32, LINE_STRONG))
        .corner_radius(CornerRadius::same(R_LG))
        .inner_margin(Margin::same(S3 as i8))
}
/// Modal dialog frame.
pub fn dialog_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0_f32, LINE_STRONG))
        .corner_radius(CornerRadius::same(R_LG + 2))
        .shadow(Shadow {
            offset: [0, 16],
            blur: 40,
            spread: 0,
            color: Color32::from_black_alpha(130),
        })
        .inner_margin(Margin::same(S5 as i8))
}

/// True inside a menu popup (egui's menu style zeroes the vertical button
/// padding; our panels use 6 px). Lets shared components adapt to menus
/// without knowing which menu they are in.
fn in_menu(ui: &Ui) -> bool {
    ui.spacing().button_padding.y <= 0.5
}

/// Full-width 1 px hairline. Inside menus it keeps a little breathing room
/// above and below and never widens the popup during its sizing pass.
pub fn divider(ui: &mut Ui) {
    let menu = in_menu(ui);
    if menu {
        ui.add_space(3.0);
    }
    // On the popup's first (sizing) frame `available_width` is still the whole
    // screen; allocating that would stretch every menu to full width.
    let width = if ui.is_sizing_pass() {
        0.0
    } else {
        ui.available_width()
    };
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    if width > 0.0 {
        ui.painter().rect_filled(rect, 0.0, LINE);
    }
    if menu {
        ui.add_space(3.0);
    }
}

// ------------------------------------------------------------- painting ---

/// Paints an icon glyph centred on `center`.
pub fn paint_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    glyph: &str,
    size: f32,
    color: Color32,
) {
    painter.text(center, Align2::CENTER_CENTER, glyph, icon_font(size), color);
}

/// Visible keyboard focus ring around a control.
pub fn focus_ring(ui: &Ui, response: &Response) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            CornerRadius::same(R + 2),
            Stroke::new(1.5_f32, FOCUS),
            StrokeKind::Outside,
        );
    }
}

// -------------------------------------------------------------- buttons ---

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// The single most important action on a surface (silver fill).
    Primary,
    /// Default button (graphite fill).
    Secondary,
    /// Transparent until hovered; toolbars and inline actions.
    Ghost,
    /// Destructive confirmation.
    Danger,
}

fn button_colors(
    kind: Kind,
    response: &Response,
    enabled: bool,
    selected: bool,
) -> (Color32, Color32) {
    let pressed = response.is_pointer_button_down_on();
    let hovered = response.hovered();
    if !enabled {
        let fill = match kind {
            Kind::Ghost => Color32::TRANSPARENT,
            _ => CONTROL,
        };
        return (fill, TEXT_FAINT);
    }
    match kind {
        Kind::Primary => (
            if pressed {
                TEXT_MUTED
            } else if hovered {
                ACCENT_HOVER
            } else {
                ACCENT
            },
            ON_ACCENT,
        ),
        Kind::Secondary => (
            if pressed || selected {
                CONTROL_ACTIVE
            } else if hovered {
                CONTROL_HOVER
            } else {
                CONTROL
            },
            TEXT,
        ),
        Kind::Ghost => (
            if pressed || selected {
                CONTROL_ACTIVE
            } else if hovered {
                CONTROL_HOVER
            } else {
                Color32::TRANSPARENT
            },
            if hovered || selected {
                TEXT
            } else {
                TEXT_MUTED
            },
        ),
        Kind::Danger => (
            if pressed {
                Color32::from_rgb(0x52, 0x2A, 0x2C)
            } else if hovered {
                Color32::from_rgb(0x46, 0x25, 0x27)
            } else {
                DANGER_FILL
            },
            Color32::from_rgb(0xF2, 0xA8, 0xA0),
        ),
    }
}

/// General button with optional leading icon. Height `H` unless `height` is
/// given via [`button_sized`].
pub fn button_with(ui: &mut Ui, kind: Kind, glyph: Option<&str>, label: &str) -> Response {
    button_sized(ui, kind, glyph, label, H, false)
}

pub fn button_sized(
    ui: &mut Ui,
    kind: Kind,
    glyph: Option<&str>,
    label: &str,
    height: f32,
    selected: bool,
) -> Response {
    let font = if kind == Kind::Primary {
        semibold(SIZE_BODY)
    } else {
        body()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let icon_size = 16.0;
    let pad = if label.is_empty() { 0.0 } else { 12.0 };
    let icon_w = if glyph.is_some() { icon_size } else { 0.0 };
    let gap = if glyph.is_some() && !label.is_empty() {
        7.0
    } else {
        0.0
    };
    let width = if label.is_empty() {
        height
    } else {
        pad * 2.0 + icon_w + gap + galley.size().x
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(height), height), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::selected(WidgetType::Button, enabled, selected, label));
    if ui.is_rect_visible(rect) {
        let (fill, fg) = button_colors(kind, &response, enabled, selected);
        ui.painter().rect_filled(rect, CornerRadius::same(R), fill);
        let content_w = icon_w + gap + galley.size().x;
        let mut x = rect.center().x - content_w / 2.0;
        if let Some(glyph) = glyph {
            paint_icon(
                ui.painter(),
                pos2(x + icon_size / 2.0, rect.center().y),
                glyph,
                icon_size,
                fg,
            );
            x += icon_size + gap;
        }
        if !label.is_empty() {
            let pos = pos2(x, rect.center().y - galley.size().y / 2.0);
            ui.painter().galley(pos, galley, fg);
        }
        focus_ring(ui, &response);
    }
    if response.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

pub fn primary_button(ui: &mut Ui, label: &str) -> Response {
    button_with(ui, Kind::Primary, None, label)
}
pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    button_with(ui, Kind::Secondary, None, label)
}
pub fn ghost_button(ui: &mut Ui, label: &str) -> Response {
    button_with(ui, Kind::Ghost, None, label)
}
pub fn danger_button(ui: &mut Ui, label: &str) -> Response {
    button_with(ui, Kind::Danger, None, label)
}

/// Square, transparent icon button with a tooltip (which is also its
/// accessible name).
pub fn icon_button(ui: &mut Ui, glyph: &str, tooltip: &str) -> Response {
    icon_button_sized(ui, glyph, tooltip, H, false)
}

pub fn icon_button_sized(
    ui: &mut Ui,
    glyph: &str,
    tooltip: &str,
    size: f32,
    selected: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::selected(WidgetType::Button, enabled, selected, tooltip));
    if ui.is_rect_visible(rect) {
        let (fill, fg) = button_colors(Kind::Ghost, &response, enabled, selected);
        ui.painter().rect_filled(rect, CornerRadius::same(R), fill);
        paint_icon(
            ui.painter(),
            rect.center(),
            glyph,
            (size * 0.56).round(),
            fg,
        );
        focus_ring(ui, &response);
    }
    response.on_hover_text(tooltip)
}

// --------------------------------------------------------------- inputs ---

/// Pill switch. Returns a response that is `changed()` when toggled.
pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let size = vec2(34.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, enabled, *on, ""));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_with_time(response.id, *on, 0.15);
        let track = if !enabled {
            CONTROL
        } else if *on {
            ACCENT
        } else if response.hovered() {
            CONTROL_ACTIVE
        } else {
            LINE_STRONG
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(10), track);
        let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), t);
        let knob = if *on { ON_ACCENT } else { TEXT_MUTED };
        ui.painter().circle_filled(
            pos2(x, rect.center().y),
            7.0,
            if enabled { knob } else { TEXT_FAINT },
        );
        focus_ring(ui, &response);
    }
    response
}

/// Labelled switch row: label (and optional description) left, switch right.
pub fn switch_row(ui: &mut Ui, label: &str, description: Option<&str>, on: &mut bool) -> Response {
    let mut out = None;
    ui.horizontal(|ui| {
        // Reserve room for the switch so long descriptions wrap before it.
        let text_width = (ui.available_width() - 64.0).max(120.0);
        ui.vertical(|ui| {
            ui.set_max_width(text_width);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(label_text(label));
            if let Some(text) = description {
                ui.label(small_text(text));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            out = Some(switch(ui, on));
        });
    });
    out.expect("switch rendered")
}

/// Thin slider with round thumb. Arrow keys step by 1 % of the range
/// (Shift: 10 %). Returns `changed()` while the value moves.
pub fn slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, 20.0), Sense::click_and_drag());
    let (min, max) = (*range.start(), *range.end());
    let span = (max - min).max(f32::EPSILON);
    let inset = 7.0;
    let usable = (rect.width() - inset * 2.0).max(1.0);
    if let Some(pointer) = response.interact_pointer_pos()
        && (response.dragged() || response.clicked() || response.drag_started())
    {
        let t = ((pointer.x - rect.left() - inset) / usable).clamp(0.0, 1.0);
        let next = min + t * span;
        if (next - *value).abs() > f32::EPSILON {
            *value = next;
            response.mark_changed();
        }
    }
    if response.has_focus() {
        let (left, right, shift) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::ArrowLeft) || input.key_pressed(egui::Key::ArrowDown),
                input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp),
                input.modifiers.shift,
            )
        });
        let step = span * if shift { 0.1 } else { 0.01 };
        if left || right {
            let next = (*value + if right { step } else { -step }).clamp(min, max);
            if (next - *value).abs() > f32::EPSILON {
                *value = next;
                response.mark_changed();
            }
        }
    }
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::slider(enabled, f64::from(*value), ""));
    if ui.is_rect_visible(rect) {
        let t = ((*value - min) / span).clamp(0.0, 1.0);
        let y = rect.center().y;
        let track = Rect::from_min_max(
            pos2(rect.left() + inset, y - 2.0),
            pos2(rect.right() - inset, y + 2.0),
        );
        ui.painter()
            .rect_filled(track, CornerRadius::same(2), LINE_STRONG);
        let x = track.left() + t * track.width();
        let fill = Rect::from_min_max(track.min, pos2(x, track.max.y));
        ui.painter().rect_filled(
            fill,
            CornerRadius::same(2),
            if enabled { TEXT_MUTED } else { TEXT_FAINT },
        );
        let active = response.hovered() || response.dragged() || response.has_focus();
        let radius = if active { 7.0 } else { 6.0 };
        ui.painter()
            .circle_filled(pos2(x, y), radius, if enabled { TEXT } else { TEXT_FAINT });
        if response.has_focus() {
            ui.painter()
                .circle_stroke(pos2(x, y), radius + 3.0, Stroke::new(1.5_f32, FOCUS));
        }
    }
    response
}

/// Segmented control. Returns true when the selection changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) -> bool {
    segmented_sized(ui, value, options, H)
}

pub fn segmented_sized<T: PartialEq + Copy>(
    ui: &mut Ui,
    value: &mut T,
    options: &[(T, &str)],
    height: f32,
) -> bool {
    let mut changed = false;
    let font = body();
    let widths: Vec<f32> = options
        .iter()
        .map(|(_, label)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), TEXT)
                .size()
                .x
                + 20.0
        })
        .collect();
    let total: f32 = widths.iter().sum::<f32>() + 4.0;
    let (outer, _) = ui.allocate_exact_size(vec2(total, height), Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(R), CONTROL);
    let mut x = outer.left() + 2.0;
    for ((option, label), width) in options.iter().zip(widths) {
        let rect = Rect::from_min_size(pos2(x, outer.top() + 2.0), vec2(width, height - 4.0));
        x += width;
        let response = ui.interact(rect, ui.id().with(("segmented", label)), Sense::click());
        let selected = *value == *option;
        response.widget_info(|| {
            WidgetInfo::selected(WidgetType::RadioButton, ui.is_enabled(), selected, *label)
        });
        if response.clicked() && !selected {
            *value = *option;
            changed = true;
        }
        let fill = if selected {
            CONTROL_ACTIVE
        } else if response.hovered() {
            CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_SM), fill);
        let color = if !ui.is_enabled() {
            TEXT_FAINT
        } else if selected {
            TEXT
        } else {
            TEXT_MUTED
        };
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            *label,
            font.clone(),
            color,
        );
        focus_ring(ui, &response);
    }
    changed
}

/// Search field with a leading magnifier and clear button.
pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str, width: f32) -> Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, H), Sense::hover());
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    let painter = child.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(R), FIELD);
    paint_icon(
        &painter,
        pos2(rect.left() + 16.0, rect.center().y),
        icons::MAGNIFYING_GLASS,
        15.0,
        TEXT_MUTED,
    );
    let edit_rect = Rect::from_min_max(
        pos2(rect.left() + 30.0, rect.top()),
        pos2(rect.right() - 28.0, rect.bottom()),
    );
    let response = child.put(
        edit_rect,
        egui::TextEdit::singleline(text)
            .hint_text(RichText::new(hint).color(TEXT_FAINT))
            .frame(false)
            .vertical_align(egui::Align::Center)
            .margin(Margin::symmetric(0, 6)),
    );
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(R),
            Stroke::new(1.0_f32, FOCUS),
            StrokeKind::Inside,
        );
    } else if response.hovered() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(R),
            Stroke::new(1.0_f32, LINE_STRONG),
            StrokeKind::Inside,
        );
    }
    if !text.is_empty() {
        let clear = Rect::from_center_size(
            pos2(rect.right() - 15.0, rect.center().y),
            Vec2::splat(22.0),
        );
        let clear_response = child.interact(clear, child.id().with("clear"), Sense::click());
        paint_icon(
            &painter,
            clear.center(),
            icons::X,
            13.0,
            if clear_response.hovered() {
                TEXT
            } else {
                TEXT_MUTED
            },
        );
        if clear_response.on_hover_text("Clear search").clicked() {
            text.clear();
            let mut cleared = response.clone();
            cleared.mark_changed();
            return cleared;
        }
    }
    response
}

// -------------------------------------------------------------- layout ----

/// Section title with a 16 px rhythm above it and 8 px below.
pub fn section_title(ui: &mut Ui, title: &str) {
    ui.add_space(S2);
    ui.label(section_text(title));
    ui.add_space(2.0);
}

/// A label on the left and a control on the right, in one 30 px row.
pub fn field_row(ui: &mut Ui, label: &str, add_control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(H);
        ui.label(muted_text(label));
        ui.with_layout(
            egui::Layout::right_to_left(egui::Align::Center),
            add_control,
        );
    });
}

/// Read-only label/value row for details panels.
pub fn detail_row(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.set_min_height(22.0);
        ui.label(muted_text(label));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(label_text(value)).truncate());
        });
    });
}

/// Collapsible "Advanced"-style disclosure. State persists per `id_salt`.
pub fn disclosure<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    label: &str,
    default_open: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    let id = ui.make_persistent_id(id_salt);
    let mut open = ui.data_mut(|data| *data.get_persisted_mut_or(id, default_open));
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, H_SM), Sense::click());
    response.widget_info(|| {
        WidgetInfo::selected(WidgetType::CollapsingHeader, ui.is_enabled(), open, label)
    });
    if response.clicked() {
        open = !open;
        ui.data_mut(|data| data.insert_persisted(id, open));
    }
    let color = if response.hovered() { TEXT } else { TEXT_MUTED };
    paint_icon(
        ui.painter(),
        pos2(rect.left() + 7.0, rect.center().y),
        if open {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        },
        13.0,
        color,
    );
    ui.painter().text(
        pos2(rect.left() + 20.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        semibold(SIZE_BODY),
        color,
    );
    focus_ring(ui, &response);
    open.then(|| add_contents(ui))
}

/// Inspector header: icon, title, and a collapse button on the right.
/// Returns true when the collapse button was clicked.
pub fn inspector_header(ui: &mut Ui, glyph: &str, title: &str) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.set_min_height(H);
        ui.label(icon(glyph, 18.0).color(TEXT));
        ui.label(
            RichText::new(title)
                .font(semibold(SIZE_SECTION + 1.0))
                .color(TEXT),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            close =
                icon_button_sized(ui, icons::SIDEBAR_SIMPLE, "Hide panel", 26.0, false).clicked();
        });
    });
    ui.add_space(S1);
    close
}

/// Small neutral badge (e.g. "Combined", "2×", "Uploaded").
pub fn badge(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), small(), color);
    let size = vec2(galley.size().x + 12.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(R_SM), CONTROL);
    ui.painter().galley(
        pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response
}

/// Menu row with optional leading icon and trailing shortcut hint.
pub fn menu_item(
    ui: &mut Ui,
    glyph: Option<&str>,
    label: &str,
    shortcut: Option<&str>,
) -> Response {
    menu_item_tone(ui, glyph, label, shortcut, TEXT)
}

pub fn menu_item_danger(ui: &mut Ui, glyph: Option<&str>, label: &str) -> Response {
    menu_item_tone(ui, glyph, label, None, DANGER)
}

// Menu geometry: one dense row rhythm shared by every menu so they stay
// compact and aligned to the same icon/text columns.
const MENU_ROW_H: f32 = H_SM;
const MENU_MIN_W: f32 = 196.0;
const MENU_PAD_X: f32 = 10.0;
/// Narrow leading column, always reserved so labels line up whether or not a
/// row has an icon.
const MENU_ICON_SLOT: f32 = 22.0;
const MENU_SHORTCUT_GAP: f32 = 18.0;

fn menu_item_tone(
    ui: &mut Ui,
    glyph: Option<&str>,
    label: &str,
    shortcut: Option<&str>,
    tone: Color32,
) -> Response {
    // Menus inherit the roomy panel spacing; tighten it when this row is the
    // direct child of the popup so the list reads as one block.
    let menu = in_menu(ui);
    if menu && ui.spacing().item_spacing.y > 3.0 {
        let x = ui.spacing().item_spacing.x;
        ui.spacing_mut().item_spacing = vec2(x, 2.0);
    }

    // Measure the row so the menu can size itself to its content instead of
    // the popup's initial (full-screen) available width.
    let label_galley = ui.painter().layout_no_wrap(label.to_owned(), body(), TEXT);
    let shortcut_galley = shortcut.map(|text| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), small(), TEXT_FAINT)
    });
    let content_width = MENU_PAD_X
        + MENU_ICON_SLOT
        + label_galley.size().x
        + shortcut_galley
            .as_ref()
            .map_or(0.0, |g| MENU_SHORTCUT_GAP + g.size().x)
        + MENU_PAD_X;
    let width = if ui.is_sizing_pass() {
        content_width.max(MENU_MIN_W)
    } else {
        ui.available_width().max(content_width)
    };

    let (rect, response) = ui.allocate_exact_size(vec2(width, MENU_ROW_H), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        // Draw the hover fill a little taller than the row so adjacent rows
        // touch, keeping the dense list visually continuous.
        let grow = (ui.spacing().item_spacing.y * 0.5 - 0.5).clamp(0.0, 3.0);
        let fill_rect = rect.expand2(vec2(0.0, grow));
        if response.hovered() && enabled {
            ui.painter()
                .rect_filled(fill_rect, CornerRadius::same(R_SM), CONTROL_HOVER);
        }
        let color = if enabled { tone } else { TEXT_FAINT };
        if let Some(glyph) = glyph {
            paint_icon(
                ui.painter(),
                pos2(
                    rect.left() + MENU_PAD_X + MENU_ICON_SLOT * 0.5,
                    rect.center().y,
                ),
                glyph,
                16.0,
                if enabled && tone == TEXT {
                    TEXT_MUTED
                } else {
                    color
                },
            );
        }
        ui.painter().text(
            pos2(rect.left() + MENU_PAD_X + MENU_ICON_SLOT, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            body(),
            color,
        );
        if let Some(shortcut) = shortcut {
            ui.painter().text(
                pos2(rect.right() - MENU_PAD_X, rect.center().y),
                Align2::RIGHT_CENTER,
                shortcut,
                small(),
                TEXT_FAINT,
            );
        }
        focus_ring(ui, &response);
    }
    response
}

/// Centered empty state: icon, title, one sentence and up to one action.
/// Returns true when the action was clicked.
pub fn empty_state(
    ui: &mut Ui,
    glyph: &str,
    title: &str,
    body_text: &str,
    action: Option<&str>,
) -> bool {
    let mut clicked = false;
    ui.vertical_centered(|ui| {
        let top = ((ui.available_height() - 180.0) / 2.0).max(S5);
        ui.add_space(top);
        ui.label(icon(glyph, 34.0).color(TEXT_FAINT));
        ui.add_space(S2);
        ui.label(
            RichText::new(title)
                .font(semibold(SIZE_SECTION + 1.0))
                .color(TEXT),
        );
        ui.add_space(2.0);
        ui.label(muted_text(body_text));
        if let Some(action) = action {
            ui.add_space(S3);
            clicked = primary_button(ui, action).clicked();
        }
    });
    clicked
}

/// Indeterminate spinner in the house style.
pub fn spinner(ui: &mut Ui, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.ctx().request_repaint();
        let time = ui.input(|input| input.time);
        let start = (time * 4.5) as f32;
        let radius = size / 2.0 - 1.5;
        let points: Vec<egui::Pos2> = (0..=24)
            .map(|i| {
                let a = start + i as f32 / 24.0 * std::f32::consts::TAU * 0.7;
                rect.center() + vec2(a.cos(), a.sin()) * radius
            })
            .collect();
        ui.painter()
            .circle_stroke(rect.center(), radius, Stroke::new(2.0_f32, LINE_STRONG));
        ui.painter()
            .add(egui::Shape::line(points, Stroke::new(2.0_f32, ACCENT)));
    }
    response
}

/// Thin progress bar (0.0–1.0).
pub fn progress_bar(ui: &mut Ui, fraction: f32, width: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 4.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), LINE_STRONG);
    let filled = Rect::from_min_size(
        rect.min,
        vec2(rect.width() * fraction.clamp(0.0, 1.0), rect.height()),
    );
    ui.painter()
        .rect_filled(filled, CornerRadius::same(2), ACCENT);
    response
}

/// A label in a fixed-size slot, left-aligned and vertically centred
/// (`ui.add_sized` would centre it horizontally).
pub fn sized_label(ui: &mut Ui, size: [f32; 2], label: egui::Label) -> Response {
    let size = Vec2::from(size);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(size);
            ui.add(label)
        },
    )
    .inner
}
