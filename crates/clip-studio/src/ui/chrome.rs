//! Application chrome: the integrated title bar (brand, destinations,
//! window buttons) and the transient status toast that replaces the old
//! permanent status bar.

use super::icons;
use super::theme::*;
use crate::app::{StatusKind, Studio, Tab};
use crate::window_chrome;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, Frame, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use std::time::{Duration, Instant};

const WINDOW_BUTTON_W: f32 = 46.0;
const TOAST_ID: &str = "clip-studio-status-toast";
const TOAST_SECONDS: f32 = 4.0;

pub(super) fn title_bar(studio: &mut Studio, context: &egui::Context) {
    egui::TopBottomPanel::top("title-bar")
        .exact_height(TITLE_BAR_H)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG))
        .show(context, |ui| {
            let bar = ui.max_rect();
            let mut holes = Vec::new();
            let mut maximize_rect = None;

            // Brand.
            let mut x = bar.left() + 14.0;
            let icon_rect =
                Rect::from_center_size(pos2(x + 10.0, bar.center().y), vec2(20.0, 20.0));
            if let Some(texture) = app_icon(ui.ctx()) {
                ui.painter().image(
                    texture.id(),
                    icon_rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            x += 30.0;
            let brand = ui.painter().text(
                pos2(x, bar.center().y),
                Align2::LEFT_CENTER,
                "NoiseToggle",
                semibold(14.0),
                TEXT,
            );
            ui.painter().text(
                pos2(brand.right() + 5.0, bar.center().y),
                Align2::LEFT_CENTER,
                "Clip Studio",
                egui::FontId::proportional(14.0),
                TEXT_MUTED,
            );
            x = brand.right() + 5.0 + 92.0;

            // Destinations.
            for (tab, glyph, label) in [
                (Tab::Library, icons::SQUARES_FOUR, "Library"),
                (Tab::Editor, icons::FILM_STRIP, "Editor"),
                (Tab::Uploads, icons::CLOUD_ARROW_UP, "Uploads"),
                (Tab::Settings, icons::GEAR_SIX, "Settings"),
            ] {
                let rect = nav_button(ui, studio, x, bar, tab, glyph, label);
                holes.push(rect);
                x = rect.right() + 2.0;
            }

            // Window buttons.
            if window_chrome::installed() {
                let mut right = bar.right();
                let close = Rect::from_min_max(
                    pos2(right - WINDOW_BUTTON_W, bar.top()),
                    pos2(right, bar.bottom()),
                );
                right -= WINDOW_BUTTON_W;
                let maximize = Rect::from_min_max(
                    pos2(right - WINDOW_BUTTON_W, bar.top()),
                    pos2(right, bar.bottom()),
                );
                right -= WINDOW_BUTTON_W;
                let minimize = Rect::from_min_max(
                    pos2(right - WINDOW_BUTTON_W, bar.top()),
                    pos2(right, bar.bottom()),
                );

                let response =
                    window_button(ui, minimize, "Minimize", WindowGlyph::Minimize, false);
                if response.clicked() {
                    context.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                let maximized = window_chrome::is_maximized();
                let response = window_button(
                    ui,
                    maximize,
                    if maximized { "Restore" } else { "Maximize" },
                    if maximized {
                        WindowGlyph::Restore
                    } else {
                        WindowGlyph::Maximize
                    },
                    false,
                );
                if response.clicked() {
                    window_chrome::toggle_maximize();
                }
                let response = window_button(ui, close, "Close", WindowGlyph::Close, true);
                if response.clicked() {
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                holes.push(minimize);
                holes.push(close);
                maximize_rect = Some(maximize);
            }
            window_chrome::set_layout(bar, &holes, maximize_rect, context.pixels_per_point());
            // Hairline under the chrome.
            ui.painter().line_segment(
                [
                    pos2(bar.left(), bar.bottom() - 0.5),
                    pos2(bar.right(), bar.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, LINE),
            );
        });
}

fn nav_button(
    ui: &mut Ui,
    studio: &mut Studio,
    x: f32,
    bar: Rect,
    tab: Tab,
    glyph: &str,
    label: &str,
) -> Rect {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), body(), TEXT);
    let width = 14.0 + 16.0 + 8.0 + galley.size().x + 14.0;
    let rect = Rect::from_min_size(pos2(x, bar.top() + 6.0), vec2(width, bar.height() - 12.0));
    let response = ui.interact(rect, ui.id().with(("nav", label)), Sense::click());
    let active = studio.tab == tab;
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, label));
    if response.hovered() && !active {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R), CONTROL);
    }
    let color = if active || response.hovered() {
        TEXT
    } else {
        TEXT_MUTED
    };
    paint_icon(
        ui.painter(),
        pos2(rect.left() + 14.0 + 8.0, rect.center().y),
        glyph,
        16.0,
        color,
    );
    ui.painter().galley(
        pos2(
            rect.left() + 14.0 + 16.0 + 8.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    if active {
        let indicator = Rect::from_min_max(
            pos2(rect.left() + 12.0, bar.bottom() - 2.0),
            pos2(rect.right() - 12.0, bar.bottom()),
        );
        ui.painter()
            .rect_filled(indicator, CornerRadius::same(1), ACCENT);
    }
    focus_ring(ui, &response);
    if response.clicked() {
        studio.tab = tab;
    }
    rect
}

#[derive(Clone, Copy)]
enum WindowGlyph {
    Minimize,
    Maximize,
    Restore,
    Close,
}

fn window_button(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    glyph: WindowGlyph,
    close: bool,
) -> egui::Response {
    let response = ui.interact(rect, ui.id().with(("window", label)), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    // The maximize button receives non-client input; read its state from
    // the window subclass.
    let (hovered, pressed) = if matches!(glyph, WindowGlyph::Maximize | WindowGlyph::Restore) {
        (
            response.hovered() || window_chrome::maximize_hovered(),
            response.is_pointer_button_down_on() || window_chrome::maximize_pressed(),
        )
    } else {
        (response.hovered(), response.is_pointer_button_down_on())
    };
    let fill = match (close, hovered, pressed) {
        (true, true, true) => Color32::from_rgb(0x9C, 0x32, 0x2B),
        (true, true, false) => CLOSE_HOVER,
        (false, true, true) => CONTROL_ACTIVE,
        (false, true, false) => CONTROL,
        _ => Color32::TRANSPARENT,
    };
    ui.painter().rect_filled(rect, 0.0, fill);
    let color = if hovered { TEXT } else { TEXT_MUTED };
    let stroke = Stroke::new(1.0_f32, color);
    let c = pos2(rect.center().x.round() + 0.5, rect.center().y.round() + 0.5);
    let painter = ui.painter();
    match glyph {
        WindowGlyph::Minimize => {
            painter.line_segment([pos2(c.x - 5.0, c.y), pos2(c.x + 5.0, c.y)], stroke);
        }
        WindowGlyph::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(c, vec2(10.0, 10.0)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Middle,
            );
        }
        WindowGlyph::Restore => {
            let front = Rect::from_center_size(c + vec2(-1.0, 1.0), vec2(8.0, 8.0));
            painter.rect_stroke(front, CornerRadius::same(1), stroke, StrokeKind::Middle);
            painter.line_segment(
                [
                    pos2(front.left() + 2.0, front.top() - 2.0),
                    pos2(front.right() + 2.0, front.top() - 2.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(front.right() + 2.0, front.top() - 2.0),
                    pos2(front.right() + 2.0, front.bottom() - 2.0),
                ],
                stroke,
            );
        }
        WindowGlyph::Close => {
            painter.line_segment([c + vec2(-5.0, -5.0), c + vec2(5.0, 5.0)], stroke);
            painter.line_segment([c + vec2(5.0, -5.0), c + vec2(-5.0, 5.0)], stroke);
        }
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect.shrink(2.0),
            CornerRadius::same(R_SM),
            Stroke::new(1.5_f32, FOCUS),
            StrokeKind::Inside,
        );
    }
    response.on_hover_text(label)
}

fn app_icon(context: &egui::Context) -> Option<egui::TextureHandle> {
    let id = egui::Id::new("clip-studio-app-icon");
    if let Some(texture) = context.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return Some(texture);
    }
    let image = image::load_from_memory(include_bytes!("../../../../assets/noisetoggle-icon.png"))
        .ok()?
        .resize(64, 64, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    let texture = context.load_texture("clip-studio-app-icon", color, egui::TextureOptions::LINEAR);
    context.data_mut(|data| data.insert_temp(id, texture.clone()));
    Some(texture)
}

#[derive(Clone)]
struct ToastState {
    text: String,
    since: Instant,
    dismissed: bool,
}

/// Transient status message. Errors stay until dismissed; other messages
/// fade after a few seconds. A scan in progress keeps a spinner visible.
pub(super) fn status_toast(studio: &mut Studio, context: &egui::Context) {
    let id = egui::Id::new(TOAST_ID);
    let text = studio.status.clone();
    let mut state = context
        .data(|data| data.get_temp::<ToastState>(id))
        .unwrap_or(ToastState {
            text: text.clone(),
            since: Instant::now() - Duration::from_secs(60),
            dismissed: true,
        });
    if state.text != text {
        state = ToastState {
            text: text.clone(),
            since: Instant::now(),
            dismissed: text.trim().is_empty(),
        };
    }
    let kind = studio.status_kind;
    let is_error = kind == StatusKind::Error;
    let is_success = kind == StatusKind::Success;
    let age = state.since.elapsed().as_secs_f32();
    let visible = !state.dismissed && (is_error || age < TOAST_SECONDS || studio.scanning);
    if visible {
        if !is_error && !studio.scanning {
            context.request_repaint_after(Duration::from_millis(250));
        }
        let opacity = if is_error || studio.scanning {
            1.0
        } else {
            ((TOAST_SECONDS - age) / 0.4).clamp(0.0, 1.0)
        };
        egui::Area::new(id.with("area"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -20.0))
            .interactable(true)
            .show(context, |ui| {
                ui.set_opacity(opacity);
                Frame::new()
                    .fill(RAISED)
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_error {
                            tint(DANGER, 120)
                        } else if is_success {
                            tint(SUCCESS, 120)
                        } else {
                            LINE_STRONG
                        },
                    ))
                    .corner_radius(CornerRadius::same(R_LG))
                    .shadow(egui::Shadow {
                        offset: [0, 6],
                        blur: 18,
                        spread: 0,
                        color: Color32::from_black_alpha(90),
                    })
                    .inner_margin(egui::Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.horizontal(|ui| {
                            if studio.scanning {
                                spinner(ui, 14.0);
                            } else if is_error {
                                ui.label(icon(icons::WARNING_CIRCLE, 16.0).color(DANGER));
                            } else if is_success {
                                ui.label(icon(icons::CHECK_CIRCLE, 16.0).color(SUCCESS));
                            }
                            ui.add(
                                egui::Label::new(label_text(&state.text).color(if is_error {
                                    DANGER
                                } else if is_success {
                                    SUCCESS
                                } else {
                                    TEXT
                                }))
                                .wrap(),
                            );
                            if is_error
                                && icon_button_sized(ui, icons::X, "Dismiss", 24.0, false).clicked()
                            {
                                state.dismissed = true;
                                studio.error = None;
                            }
                        });
                    });
            });
    }
    context.data_mut(|data| data.insert_temp(id, state));
}
