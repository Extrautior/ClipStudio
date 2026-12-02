use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, RichText, Sense, Stroke, Vec2,
};
use noisetoggle_clip_studio::project::{BlurRegion, Segment, TextAlignment};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

mod audio;
mod chrome;
mod crop;
mod dialogs;
mod editor;
mod icons;
mod inspectors;
mod library;
mod pages;
mod projects;
mod recording_picker;
pub(crate) mod theme;
mod timeline;
pub(crate) mod timeline_audio_clips;
mod timeline_toolbar;

use inspectors::*;
use pages::*;
use timeline_toolbar::timeline_actions;

use audio::audio_inspector;
use dialogs::dialogs;
use editor::{EditorTool, select_editor_tool};
use timeline::timeline;

use crate::app::{
    Clip, CustomPreset, DateFilter, GamingExportMode, LibraryLayout, LibraryScope, LibrarySort,
    Studio, Tab, format_bytes, format_duration, preset_label,
};

// Legacy aliases onto the design system tokens (see ui/theme.rs). New code
// uses `theme::*` directly.
const BG: Color32 = theme::BG;
const PANEL: Color32 = theme::PANEL;
#[allow(dead_code)]
const RAISED: Color32 = theme::CONTROL;
#[allow(dead_code)]
const BORDER: Color32 = theme::LINE_STRONG;
const MUTED: Color32 = theme::TEXT_MUTED;
const TEXT: Color32 = theme::TEXT;
const ACCENT: Color32 = theme::ACCENT;
#[allow(dead_code)]
const ACCENT_DARK: Color32 = theme::CONTROL_ACTIVE;
const ERROR: Color32 = theme::DANGER;
#[allow(dead_code)]
const SUCCESS: Color32 = theme::SUCCESS;

const SELECTED_BLUR_ID: &str = "clip-studio-selected-blur";
const FONT_QUERY_ID: &str = "clip-studio-font-query";
const FONT_HIGHLIGHT_ID: &str = "clip-studio-font-highlight";
const FONT_INITIAL_FOCUS_ID: &str = "clip-studio-font-initial-focus";
const FONT_POPUP_RECT_ID: &str = "clip-studio-font-popup-rect";
const FALLBACK_FONT_FAMILY: &str = "Segoe UI";
const MIN_TEXT_FONT_SIZE: u32 = 8;
const MAX_TEXT_FONT_SIZE: u32 = 4_096;

#[derive(Default)]
struct FontInventory {
    families: Option<Arc<Vec<String>>>,
    pending: Option<mpsc::Receiver<Vec<String>>>,
}

static FONT_INVENTORY: OnceLock<Mutex<FontInventory>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum BlurDragMode {
    #[default]
    Move,
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
}

#[derive(Clone, Default)]
struct BlurDragState {
    id: u64,
    mode: BlurDragMode,
    anchor: egui::Pos2,
    original: BlurRegion,
}

pub fn install_style(context: &egui::Context) {
    theme::install(context);
}

/// QA-only: select Settings › About & Updates at startup so a screenshot
/// harness can capture the panel without driving the pointer.
pub(crate) fn open_settings_about(context: &egui::Context) {
    pages::open_settings_about(context);
}

pub fn show(studio: &mut Studio, context: &egui::Context) {
    hide_video_host_for_dialog(studio);
    if studio.preview_fullscreen && studio.tab == Tab::Editor && studio.project.is_some() {
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(Color32::BLACK)
                    .inner_margin(Margin::same(0)),
            )
            .show(context, |ui| preview(studio, ui, ui.available_height()));
        crate::window_chrome::clear_layout();
        egui::Area::new(egui::Id::new("fullscreen-exit"))
            .anchor(Align2::RIGHT_TOP, Vec2::new(-12.0, 12.0))
            .show(context, |ui| {
                if theme::icon_button_sized(
                    ui,
                    icons::CORNERS_IN,
                    "Exit fullscreen (F or Esc)",
                    34.0,
                    true,
                )
                .clicked()
                {
                    studio.preview_fullscreen = false;
                    context.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            });
        dialogs(studio, context);
        return;
    }
    chrome::title_bar(studio, context);
    match studio.tab {
        Tab::Library => library::library(studio, context),
        Tab::Editor => editor::editor(studio, context),
        Tab::Uploads => uploads(studio, context),
        Tab::Settings => settings(studio, context),
    }
    chrome::status_toast(studio, context);
    dialogs(studio, context);
    recording_picker::show(studio, context);
    let should_show_preview = studio.tab == Tab::Editor && studio.project.is_some();
    if !should_show_preview {
        if editor::active_editor_tool_at(context) == Some(EditorTool::Crop) {
            crop::close_session(studio, context);
        }
        studio.set_crop_preview(false);
        if studio.player_active() {
            studio.stop_playback();
        }
        if let Some(host) = &mut studio.preview_host {
            host.hide();
        }
    }
}

pub(crate) fn dialog_visible(studio: &Studio) -> bool {
    studio.export_confirmation.is_some()
        || studio.confirm_exit
        || studio.rename_target.is_some()
        || studio.confirm_delete.is_some()
        || studio.confirm_start_new_edit
        || studio.share_confirmation.is_some()
        || studio.picker_open
        || studio.media_consent_open
}

/// Live timeline drawing rect, for mapping Explorer drops onto edit time.
pub(crate) fn timeline_drop_target(context: &egui::Context) -> Option<(egui::Rect, u64)> {
    timeline::drop_target(context).map(|target| (target.rect, target.duration_ms))
}

pub(crate) fn editor_crop_history_shortcut(
    studio: &mut Studio,
    context: &egui::Context,
    redo: bool,
) -> bool {
    !studio.preview_fullscreen && crop::history_shortcut(studio, context, redo)
}

fn clear_effect_selection(studio: &mut Studio, context: &egui::Context) {
    studio.selected_overlay = None;
    context.data_mut(|data| data.remove::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
}

pub(crate) fn delete_editor_selection(studio: &mut Studio, context: &egui::Context) {
    // Text/Blur keep their existing effect-tool behaviour: the active inspector
    // owns what Delete removes there.
    let tool = editor::active_editor_tool_at(context);
    let result = match tool {
        Some(EditorTool::Text) if studio.selected_overlay.is_some() => {
            let Some(id) = studio.selected_overlay.take() else {
                return;
            };
            studio
                .project
                .as_mut()
                .map(|project| project.remove_text_overlay(id).map(|_| ()))
        }
        Some(EditorTool::Blur) => {
            let id =
                context.data_mut(|data| data.remove_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
            id.and_then(|id| {
                studio
                    .project
                    .as_mut()
                    .map(|project| project.remove_blur_region(id).map(|_| ()))
            })
        }
        _ => None,
    };
    match result {
        Some(Ok(())) => studio.save_editor_now(),
        Some(Err(error)) => studio.set_error(error),
        None => {
            // The item selection decides what Delete removes (video, embedded
            // audio, audio clip, text or blur). With no item selection we fall
            // back to the legacy single-segment behaviour.
            if studio.timeline_selection.items.is_empty() {
                studio.delete_selected_segment();
            } else {
                studio.delete_timeline_selection();
            }
        }
    }
}

fn hide_video_host_for_dialog(studio: &mut Studio) {
    if dialog_visible(studio)
        && let Some(host) = &mut studio.preview_host
    {
        host.hide();
    }
}

fn library_filters_active(studio: &Studio) -> bool {
    !studio.search.trim().is_empty()
        || studio.game_filter.is_some()
        || studio.source_filter.is_some()
        || studio.date_filter != DateFilter::Any
        || studio.scope != LibraryScope::All
}

fn clear_library_filters(studio: &mut Studio) {
    studio.search.clear();
    studio.game_filter = None;
    studio.source_filter = None;
    studio.date_filter = DateFilter::Any;
    studio.scope = LibraryScope::All;
    studio.apply_library_filters();
}

fn open_external_link(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    if !url.starts_with("https://") || url.contains('\0') {
        return;
    }
    let url: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[allow(dead_code)]
fn metadata_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        theme::sized_label(
            ui,
            [82.0, 18.0],
            egui::Label::new(RichText::new(label).small().color(MUTED)),
        );
        ui.label(RichText::new(value).small().color(TEXT));
    });
}

#[derive(Clone)]
enum PreviewGesture {
    Text {
        id: u64,
        origin: egui::Pos2,
        x: f64,
        y: f64,
        size: u32,
        resize: bool,
    },
    Blur(BlurDragState),
    Draw {
        origin: egui::Pos2,
        region: BlurRegion,
    },
}

const PREVIEW_GESTURE_ID: &str = "preview-gesture";
const PREVIEW_DRAW_ID: &str = "preview-draw-blur";

fn arm_blur_drawing(ui: &egui::Ui) {
    ui.data_mut(|data| data.insert_temp(egui::Id::new(PREVIEW_DRAW_ID), true));
}

fn preview(studio: &mut Studio, ui: &mut egui::Ui, height: f32) {
    let crop_active =
        !studio.preview_fullscreen && editor::active_editor_tool(ui) == Some(EditorTool::Crop);
    studio.set_crop_preview(crop_active);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height.max(1.0)),
        Sense::click_and_drag(),
    );
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(theme::R_LG), theme::STAGE);
    let (width, height) = studio.preview_dimensions().unwrap_or((16, 9));
    let scale = (rect.width() / width as f32).min(rect.height() / height as f32);
    let image_rect = egui::Rect::from_center_size(
        rect.center(),
        Vec2::new(width as f32, height as f32) * scale,
    );
    let loading = studio.preview_loading();
    let font_popup_clear = ui
        .ctx()
        .data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new(FONT_POPUP_RECT_ID)))
        .is_some_and(|popup| !popup.expand(2.0).intersects(image_rect));
    let obscured = loading
        || dialog_visible(studio)
        || (egui::Popup::is_any_open(ui.ctx())
            && !font_popup_clear
            && !response.context_menu_opened());
    let blur_frozen = studio.blur_preview_frozen();
    if let Some(host) = &mut studio.preview_host {
        if obscured || blur_frozen {
            host.hide();
        } else if let Err(error) = host.place(image_rect, ui.ctx().pixels_per_point()) {
            studio.playback_error = Some(error.to_string());
        }
    }
    if let Some((frame, patch)) = studio.blur_preview_textures() {
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        ui.painter()
            .image(frame.id(), image_rect, uv, Color32::WHITE);
        if let Some((texture, bounds)) = patch {
            let patch_rect = egui::Rect::from_min_size(
                image_rect.min
                    + Vec2::new(
                        image_rect.width() * bounds[0] as f32,
                        image_rect.height() * bounds[1] as f32,
                    ),
                Vec2::new(
                    image_rect.width() * bounds[2] as f32,
                    image_rect.height() * bounds[3] as f32,
                ),
            );
            ui.painter()
                .image(texture.id(), patch_rect, uv, Color32::WHITE);
        }
    }
    if loading {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Opening video…",
            theme::small(),
            theme::TEXT_MUTED,
        );
    }

    if crop_active {
        if !obscured {
            // Handles are centred on the crop edges, so they can sit outside
            // the image (and outside the preview widget when the video fills
            // it). Give the gesture its own interaction rectangle that reaches
            // one handle radius past the image on every side.
            let hit_rect = crop::interaction_rect(image_rect);
            let hit = ui.interact(
                hit_rect,
                ui.id().with("crop-preview-hit"),
                Sense::click_and_drag(),
            );
            crop::preview_interaction(studio, ui, &hit, image_rect);
        }
        return;
    }

    let gesture_id = egui::Id::new(PREVIEW_GESTURE_ID);
    let draw_id = egui::Id::new(PREVIEW_DRAW_ID);
    let blur_id = egui::Id::new(SELECTED_BLUR_ID);
    let draw_armed = ui.data(|data| data.get_temp::<bool>(draw_id).unwrap_or(false));
    if draw_armed && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        ui.data_mut(|data| {
            data.remove::<bool>(draw_id);
            data.remove::<PreviewGesture>(gesture_id);
        });
        if studio.preview_text_position.take().is_some()
            | studio.preview_blur_region.take().is_some()
        {
            studio.cancel_blur_interaction();
            studio.refresh_live_effects();
        }
    }

    if let Some(pointer) = response.interact_pointer_pos()
        && (response.drag_started() || response.clicked())
        && let hit = ui
            .input(|input| input.pointer.press_origin())
            .unwrap_or(pointer)
        && image_rect.contains(hit)
    {
        let mut gesture = None;
        if let Some(project) = studio.project.as_ref() {
            if draw_armed && response.drag_started() {
                let end = project.duration_ms();
                let start = studio.playhead_ms.min(end.saturating_sub(1));
                gesture = Some(PreviewGesture::Draw {
                    origin: hit,
                    region: BlurRegion {
                        id: project
                            .blur_regions
                            .iter()
                            .map(|region| region.id)
                            .max()
                            .unwrap_or(0)
                            .saturating_add(1),
                        start_ms: start,
                        end_ms: end.min(start.saturating_add(3_000)),
                        ..Default::default()
                    },
                });
            } else if !draw_armed {
                let tool = editor::active_editor_tool(ui);
                for region in project.blur_regions.iter().rev().filter(|region| {
                    tool != Some(EditorTool::Text) && region.is_active_at(studio.playhead_ms)
                }) {
                    let area = blur_rect(image_rect, region);
                    if area.expand(8.0).contains(hit) {
                        let mode = [
                            (area.left_top(), BlurDragMode::NorthWest),
                            (area.right_top(), BlurDragMode::NorthEast),
                            (area.left_bottom(), BlurDragMode::SouthWest),
                            (area.right_bottom(), BlurDragMode::SouthEast),
                        ]
                        .into_iter()
                        .find(|(corner, _)| corner.distance(hit) <= 12.0)
                        .map_or(BlurDragMode::Move, |(_, mode)| mode);
                        gesture = Some(PreviewGesture::Blur(BlurDragState {
                            id: region.id,
                            mode,
                            anchor: hit,
                            original: region.clone(),
                        }));
                        ui.data_mut(|data| data.insert_temp(blur_id, region.id));
                        if response.clicked() {
                            select_editor_tool(ui, EditorTool::Blur);
                        }
                        break;
                    }
                }
                if gesture.is_none() && tool != Some(EditorTool::Blur) {
                    for overlay in project
                        .overlays
                        .iter()
                        .rev()
                        .filter(|overlay| overlay.is_active_at(studio.playhead_ms))
                    {
                        let area = text_bounds(ui, image_rect, scale, overlay).expand(4.0);
                        if area.expand(8.0).contains(hit) {
                            let resize = studio.selected_overlay == Some(overlay.id)
                                && area.right_bottom().distance(hit) <= 12.0;
                            studio.selected_overlay = Some(overlay.id);
                            gesture = Some(PreviewGesture::Text {
                                id: overlay.id,
                                origin: hit,
                                x: overlay.x,
                                y: overlay.y,
                                size: overlay.font_size,
                                resize,
                            });
                            if response.clicked() {
                                select_editor_tool(ui, EditorTool::Text);
                            }
                            break;
                        }
                    }
                }
            }
        }
        if let Some(gesture) = gesture {
            if response.drag_started() {
                match &gesture {
                    PreviewGesture::Blur(state) => studio.begin_blur_interaction(Some(state.id)),
                    PreviewGesture::Draw { .. } => studio.begin_blur_interaction(None),
                    PreviewGesture::Text { .. } => {}
                }
                ui.data_mut(|data| data.insert_temp(gesture_id, gesture));
            }
        } else if response.clicked() && !draw_armed {
            studio.toggle_playback();
        }
    }

    let gesture = ui.data(|data| data.get_temp::<PreviewGesture>(gesture_id));
    if let Some(gesture) = gesture.as_ref() {
        if let Some(pointer) = response.interact_pointer_pos() {
            match gesture {
                PreviewGesture::Text {
                    id,
                    origin,
                    x,
                    y,
                    size,
                    resize,
                } => {
                    let delta = pointer - *origin;
                    let candidate = Some(if *resize {
                        (
                            *id,
                            *x,
                            *y,
                            (*size as f32 + (delta.x + delta.y) * 0.20 / scale.max(0.01))
                                .round()
                                .clamp(MIN_TEXT_FONT_SIZE as f32, MAX_TEXT_FONT_SIZE as f32)
                                as u32,
                        )
                    } else {
                        (
                            *id,
                            (x + f64::from(delta.x / image_rect.width().max(1.0))).clamp(0.0, 1.0),
                            (y + f64::from(delta.y / image_rect.height().max(1.0))).clamp(0.0, 1.0),
                            *size,
                        )
                    });
                    if studio.preview_text_position != candidate {
                        studio.preview_text_position = candidate;
                        studio.refresh_live_effects();
                    }
                }
                PreviewGesture::Blur(state) => {
                    let region = dragged_blur_region(state, pointer, image_rect);
                    studio.request_blur_preview(&region);
                    studio.preview_blur_region = Some(region);
                }
                PreviewGesture::Draw { origin, region } => {
                    let a = origin.clamp(image_rect.min, image_rect.max);
                    let b = pointer.clamp(image_rect.min, image_rect.max);
                    let area = egui::Rect::from_two_pos(a, b);
                    let candidate = area.is_positive().then(|| BlurRegion {
                        x: f64::from((area.left() - image_rect.left()) / image_rect.width()),
                        y: f64::from((area.top() - image_rect.top()) / image_rect.height()),
                        width: f64::from(area.width() / image_rect.width()),
                        height: f64::from(area.height() / image_rect.height()),
                        ..region.clone()
                    });
                    if let Some(candidate) = &candidate {
                        studio.request_blur_preview(candidate);
                    }
                    studio.preview_blur_region = candidate;
                }
            }
        }
        if response.drag_stopped() || !ui.input(|input| input.pointer.primary_down()) {
            ui.data_mut(|data| data.remove::<PreviewGesture>(gesture_id));
            let text = studio.preview_text_position.take();
            let blur = studio.preview_blur_region.take();
            if let Some(project) = &mut studio.project {
                let result = match (gesture, text, blur) {
                    (PreviewGesture::Text { .. }, Some((id, x, y, size)), _) => project
                        .edit_text_overlay(id, |overlay| {
                            overlay.x = x;
                            overlay.y = y;
                            overlay.font_size = size;
                            Ok(())
                        }),
                    (PreviewGesture::Blur(state), _, Some(candidate)) => {
                        project.edit_blur_region(state.id, |region| {
                            *region = candidate;
                            Ok(())
                        })
                    }
                    (PreviewGesture::Draw { .. }, _, Some(candidate))
                        if candidate.width >= 0.02 && candidate.height >= 0.02 =>
                    {
                        project.add_blur_region(candidate).map(|id| {
                            ui.data_mut(|data| {
                                data.insert_temp(blur_id, id);
                                data.remove::<bool>(draw_id);
                            });
                        })
                    }
                    _ => Ok(()),
                };
                match result {
                    Ok(()) => studio.save_editor_now(),
                    Err(error) => studio.set_error(error),
                }
            }
            studio.refresh_live_effects();
            studio.finish_blur_interaction();
        }
    }

    let selected_region = studio.preview_blur_region.as_ref().or_else(|| {
        let id = ui.data(|data| data.get_temp::<u64>(blur_id))?;
        studio
            .project
            .as_ref()?
            .blur_regions
            .iter()
            .find(|region| region.id == id && region.is_active_at(studio.playhead_ms))
    });
    let selection = if studio.preview_blur_region.is_some()
        || editor::active_editor_tool(ui) == Some(EditorTool::Blur)
    {
        selected_region.map(|region| blur_rect(image_rect, region))
    } else if studio.preview_text_position.is_some()
        || editor::active_editor_tool(ui) == Some(EditorTool::Text)
    {
        studio.project.as_ref().and_then(|project| {
            let id = studio.selected_overlay?;
            let overlay = project
                .overlays
                .iter()
                .find(|overlay| overlay.id == id && overlay.is_active_at(studio.playhead_ms))?;
            let mut overlay = overlay.clone();
            if let Some((moving, x, y, size)) = studio.preview_text_position
                && moving == id
            {
                overlay.x = x;
                overlay.y = y;
                overlay.font_size = size;
            }
            Some(text_bounds(ui, image_rect, scale, &overlay).expand(4.0))
        })
    } else {
        None
    };
    let bounds = selection.filter(|_| image_rect.is_positive()).map(|area| {
        [
            f64::from((area.left() - image_rect.left()) / image_rect.width()),
            f64::from((area.top() - image_rect.top()) / image_rect.height()),
            f64::from(area.width() / image_rect.width()),
            f64::from(area.height() / image_rect.height()),
        ]
    });
    studio.show_preview_selection(bounds, true);
    if blur_frozen && let Some(area) = selection {
        // The native video surface is hidden while the frozen frame is shown,
        // so the selection chrome moves into egui for the gesture.
        ui.painter().rect_stroke(
            area,
            egui::CornerRadius::same(2),
            Stroke::new(1.5_f32, ACCENT),
            egui::StrokeKind::Outside,
        );
        for corner in [
            area.left_top(),
            area.right_top(),
            area.left_bottom(),
            area.right_bottom(),
        ] {
            ui.painter().rect_filled(
                egui::Rect::from_center_size(corner, Vec2::splat(6.0)),
                1.0,
                ACCENT,
            );
        }
    }

    let menu = response.context_menu(|ui| {
        let (play_glyph, play_label) = if studio.playback_paused() {
            (icons::PLAY, "Play")
        } else {
            (icons::PAUSE, "Pause")
        };
        if theme::menu_item(ui, Some(play_glyph), play_label, None).clicked() {
            studio.toggle_playback();
            ui.close();
        }
        if theme::menu_item(ui, Some(icons::CORNERS_OUT), "Fullscreen", None).clicked() {
            studio.preview_fullscreen = !studio.preview_fullscreen;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(studio.preview_fullscreen));
            ui.close();
        }
        ui.separator();
        if theme::menu_item(ui, Some(icons::TEXT_T), "Add text", None).clicked() {
            select_editor_tool(ui, EditorTool::Text);
            ui.close();
        }
        if theme::menu_item(ui, Some(icons::DROP), "Draw blur region", None).clicked() {
            select_editor_tool(ui, EditorTool::Blur);
            arm_blur_drawing(ui);
            ui.close();
        }
    });
    if let Some(host) = &mut studio.preview_host {
        let cutout = menu.as_ref().map(|menu| menu.response.rect.expand(2.0));
        if (menu.is_none() && egui::Popup::is_any_open(ui.ctx()) && !font_popup_clear)
            || !host.set_menu_cutout(cutout, ui.ctx().pixels_per_point())
        {
            host.hide();
        }
    }
}

fn text_bounds(
    ui: &egui::Ui,
    image_rect: egui::Rect,
    scale: f32,
    overlay: &noisetoggle_clip_studio::project::TextOverlay,
) -> egui::Rect {
    let anchor = image_rect.min
        + Vec2::new(
            image_rect.width() * overlay.x as f32,
            image_rect.height() * overlay.y as f32,
        );
    let font = FontId::proportional((overlay.font_size as f32 * scale).max(7.0));
    let size = ui
        .painter()
        .layout_no_wrap(overlay.text.clone(), font, TEXT)
        .size();
    let align = match overlay.alignment {
        TextAlignment::Left => Align2::LEFT_CENTER,
        TextAlignment::Center => Align2::CENTER_CENTER,
        TextAlignment::Right => Align2::RIGHT_CENTER,
    };
    align.anchor_size(anchor, size)
}

fn blur_rect(image_rect: egui::Rect, region: &BlurRegion) -> egui::Rect {
    egui::Rect::from_min_size(
        image_rect.min
            + Vec2::new(
                image_rect.width() * region.x as f32,
                image_rect.height() * region.y as f32,
            ),
        Vec2::new(
            image_rect.width() * region.width as f32,
            image_rect.height() * region.height as f32,
        ),
    )
}

fn dragged_blur_region(
    state: &BlurDragState,
    pointer: egui::Pos2,
    image_rect: egui::Rect,
) -> BlurRegion {
    let dx = (pointer.x - state.anchor.x) / image_rect.width().max(1.0);
    let dy = (pointer.y - state.anchor.y) / image_rect.height().max(1.0);
    let mut candidate = state.original.clone();
    let minimum_width = 0.02_f64.min(state.original.width);
    let minimum_height = 0.02_f64.min(state.original.height);
    match state.mode {
        BlurDragMode::Move => {
            candidate.x = (state.original.x + dx as f64).clamp(0.0, 1.0 - candidate.width);
            candidate.y = (state.original.y + dy as f64).clamp(0.0, 1.0 - candidate.height);
        }
        BlurDragMode::NorthWest => {
            let right = state.original.x + state.original.width;
            let bottom = state.original.y + state.original.height;
            candidate.x = (state.original.x + dx as f64).clamp(0.0, right - minimum_width);
            candidate.y = (state.original.y + dy as f64).clamp(0.0, bottom - minimum_height);
            candidate.width = right - candidate.x;
            candidate.height = bottom - candidate.y;
        }
        BlurDragMode::NorthEast => {
            let bottom = state.original.y + state.original.height;
            candidate.width =
                (state.original.width + dx as f64).clamp(minimum_width, 1.0 - state.original.x);
            candidate.y = (state.original.y + dy as f64).clamp(0.0, bottom - minimum_height);
            candidate.height = bottom - candidate.y;
        }
        BlurDragMode::SouthWest => {
            let right = state.original.x + state.original.width;
            candidate.x = (state.original.x + dx as f64).clamp(0.0, right - minimum_width);
            candidate.width = right - candidate.x;
            candidate.height =
                (state.original.height + dy as f64).clamp(minimum_height, 1.0 - state.original.y);
        }
        BlurDragMode::SouthEast => {
            candidate.width =
                (state.original.width + dx as f64).clamp(minimum_width, 1.0 - state.original.x);
            candidate.height =
                (state.original.height + dy as f64).clamp(minimum_height, 1.0 - state.original.y);
        }
    }
    candidate
}

fn transport_play_button(ui: &mut egui::Ui, paused: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let fill = if response.is_pointer_button_down_on() {
        theme::CONTROL_ACTIVE
    } else if response.hovered() {
        theme::CONTROL_HOVER
    } else {
        theme::CONTROL
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
    theme::paint_icon(
        ui.painter(),
        rect.center(),
        if paused { icons::PLAY } else { icons::PAUSE },
        16.0,
        theme::TEXT,
    );
    theme::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            if paused {
                "Play preview"
            } else {
                "Pause preview"
            },
        )
    });
    response.on_hover_text(if paused {
        "Play preview (Space)"
    } else {
        "Pause preview (Space)"
    })
}

fn scrub_bar(studio: &mut Studio, ui: &mut egui::Ui, duration: u64) {
    let width = ui.available_width().max(40.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::click_and_drag());
    let inset = 6.0;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left() + inset, rect.center().y - 1.5),
        egui::pos2(rect.right() - inset, rect.center().y + 1.5),
    );
    let mut fraction = if duration == 0 {
        0.0
    } else {
        (studio.playhead_ms as f32 / duration as f32).clamp(0.0, 1.0)
    };
    if let Some(pointer) = response.interact_pointer_pos()
        && (response.dragged() || response.clicked() || response.drag_started())
    {
        let t = ((pointer.x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0);
        let target = (f64::from(t) * duration as f64).round() as u64;
        studio.set_playhead(target);
        fraction = t;
    }
    ui.painter()
        .rect_filled(track, egui::CornerRadius::same(2), theme::LINE_STRONG);
    let filled = egui::Rect::from_min_max(
        track.min,
        egui::pos2(track.left() + track.width() * fraction, track.max.y),
    );
    ui.painter()
        .rect_filled(filled, egui::CornerRadius::same(2), theme::ACCENT);
    let x = track.left() + track.width() * fraction;
    let radius = if response.hovered() || response.dragged() {
        5.0
    } else {
        4.0
    };
    ui.painter()
        .circle_filled(egui::pos2(x, rect.center().y), radius, theme::TEXT);
    response
        .widget_info(|| egui::WidgetInfo::slider(true, f64::from(fraction), "Preview position"));
    response.on_hover_text("Scrub the preview");
}

fn playback_bar(studio: &mut Studio, ui: &mut egui::Ui) {
    let duration = studio
        .project
        .as_ref()
        .map_or(0, |project| project.duration_ms());
    let compact = ui.available_width() < 660.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let paused = studio.playback_paused();
        if transport_play_button(ui, paused).clicked() {
            studio.toggle_playback();
        }
        if theme::icon_button_sized(ui, icons::SKIP_BACK, "Previous frame (,)", 28.0, false)
            .clicked()
        {
            studio.step_frame(-1);
        }
        if theme::icon_button_sized(ui, icons::SKIP_FORWARD, "Next frame (.)", 28.0, false)
            .clicked()
        {
            studio.step_frame(1);
        }
        let diagnostics = studio.playback_diagnostics();
        let time_font = theme::timecode(theme::SIZE_SMALL + 0.5);
        ui.label(
            RichText::new(preview_time(studio.playhead_ms))
                .font(time_font.clone())
                .color(TEXT),
        )
        .on_hover_text(format!(
            "Decoder: {}\nRenderer: {}",
            diagnostics.decoder_label(),
            diagnostics.renderer_label()
        ));
        ui.label(
            RichText::new("/")
                .font(time_font.clone())
                .color(theme::TEXT_FAINT),
        );
        ui.label(
            RichText::new(preview_time(duration))
                .font(time_font)
                .color(theme::TEXT_MUTED),
        );

        let fullscreen = studio.preview_fullscreen;
        let muted = studio.playback_muted();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if !editor::inspector_open(ui.ctx())
                && theme::icon_button_sized(
                    ui,
                    icons::SIDEBAR_SIMPLE,
                    "Show panel",
                    theme::H,
                    false,
                )
                .clicked()
            {
                editor::set_inspector_open_at(ui.ctx(), true);
            }
            if theme::icon_button_sized(
                ui,
                if fullscreen {
                    icons::CORNERS_IN
                } else {
                    icons::CORNERS_OUT
                },
                if fullscreen {
                    "Exit fullscreen (F or Esc)"
                } else {
                    "Fullscreen preview (F)"
                },
                theme::H,
                fullscreen,
            )
            .clicked()
            {
                studio.preview_fullscreen = !fullscreen;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
            }
            if compact {
                playback_options_menu(studio, ui);
            } else {
                playback_volume_control(studio, ui, 92.0);
                if theme::icon_button_sized(
                    ui,
                    if muted {
                        icons::SPEAKER_X
                    } else {
                        icons::SPEAKER_HIGH
                    },
                    if muted {
                        "Unmute preview (M)"
                    } else {
                        "Mute preview (M)"
                    },
                    theme::H,
                    muted,
                )
                .clicked()
                {
                    studio.toggle_listening_mute();
                }
                playback_speed_picker(studio, ui, "playback-speed", 108.0);
            }
            let remaining = ui.available_width();
            if remaining > 60.0 {
                ui.allocate_ui_with_layout(
                    Vec2::new(remaining, 24.0),
                    Layout::left_to_right(Align::Center),
                    |ui| scrub_bar(studio, ui, duration),
                );
            }
        });
    });
    if let Some(error) = &studio.playback_error {
        ui.label(RichText::new(error).small().color(ERROR));
    }
}

fn playback_speed_picker(studio: &mut Studio, ui: &mut egui::Ui, id_salt: &str, width: f32) {
    let speed = studio.playback_speed();
    let speed_picker = egui::ComboBox::from_id_salt(id_salt)
        .selected_text(format!("Preview {speed}×"))
        .width(width)
        .show_ui(ui, |ui| {
            for option in [0.25, 0.5, 1.0, 1.5, 2.0] {
                if ui
                    .selectable_label(speed == option, format!("{option}×"))
                    .clicked()
                {
                    studio.set_playback_speed(option);
                }
            }
        });
    speed_picker.response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::ComboBox,
            true,
            format!("Preview speed {speed}×"),
        )
    });
    speed_picker
        .response
        .on_hover_text("Preview playback speed — does not change the clip");
}

fn playback_volume_control(studio: &mut Studio, ui: &mut egui::Ui, width: f32) {
    let mut volume = studio.playback_volume() as f32;
    let response = theme::slider(ui, &mut volume, 0.0..=1.0, width);
    let percent = (volume * 100.0).round();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Slider,
            true,
            format!("Preview volume, {percent:.0} percent"),
        )
    });
    let response = response.on_hover_text(format!("Preview volume {percent:.0}%"));
    if response.changed() {
        studio.set_playback_volume(f64::from(volume.clamp(0.0, 1.0)));
    }
}

fn playback_options_menu(studio: &mut Studio, ui: &mut egui::Ui) {
    let trigger =
        theme::icon_button_sized(ui, icons::DOTS_THREE, "Playback options", theme::H, false);
    egui::Popup::menu(&trigger)
        .width(220.0)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(200.0);
            ui.label(theme::small_text("Preview speed"));
            playback_speed_picker(studio, ui, "playback-speed-menu", 108.0);
            ui.add_space(theme::S2);
            ui.label(theme::small_text("Volume"));
            playback_volume_control(studio, ui, 160.0);
        });
}

fn preview_time(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let fraction = milliseconds % 1000;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}.{:03}",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60,
            fraction
        )
    } else {
        format!("{}:{:02}.{:03}", seconds / 60, seconds % 60, fraction)
    }
}

fn parse_timecode_milliseconds(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let parts = value.split(':').collect::<Vec<_>>();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let seconds = parts.last()?.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds < 0.0 || (parts.len() > 1 && seconds >= 60.0) {
        return None;
    }
    let mut total_seconds = seconds;
    let mut multiplier = 60.0_f64;
    for (index, part) in parts[..parts.len() - 1].iter().rev().enumerate() {
        let whole = part.parse::<u64>().ok()?;
        if parts.len() == 3 && index == 0 && whole >= 60 {
            return None;
        }
        total_seconds += whole as f64 * multiplier;
        multiplier *= 60.0;
    }
    let milliseconds = total_seconds * 1_000.0;
    milliseconds.is_finite().then_some(milliseconds.round())
}

fn timecode_field(
    ui: &mut egui::Ui,
    id: egui::Id,
    value: &mut u64,
    minimum: u64,
    maximum: u64,
    accessible_label: &str,
) -> bool {
    *value = (*value).clamp(minimum, maximum);
    let response = ui
        .push_id(id, |ui| {
            ui.spacing_mut().interact_size.x = 76.0;
            ui.add(
                egui::DragValue::new(value)
                    .range(minimum..=maximum)
                    .speed(10.0)
                    .update_while_editing(false)
                    .custom_formatter(|value, _| preview_time(value.max(0.0).round() as u64))
                    .custom_parser(parse_timecode_milliseconds),
            )
        })
        .inner;
    theme::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::DragValue,
            true,
            format!("{accessible_label}, {}", preview_time(*value)),
        )
    });
    response
        .on_hover_text("Type a timecode as m:ss.mmm or h:mm:ss.mmm. A bare number is seconds.")
        .changed()
}

fn timecode_range_editor(
    ui: &mut egui::Ui,
    start_ms: &mut u64,
    end_ms: &mut u64,
    maximum_ms: u64,
    id_salt: &'static str,
) -> bool {
    let maximum_ms = maximum_ms.max(1);
    *start_ms = (*start_ms).min(maximum_ms.saturating_sub(1));
    *end_ms = (*end_ms).clamp(start_ms.saturating_add(1), maximum_ms);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(theme::small_text("In"));
        changed |= timecode_field(
            ui,
            egui::Id::new((id_salt, "in")),
            start_ms,
            0,
            end_ms.saturating_sub(1),
            "Start time",
        );
        ui.add_space(theme::S1);
        ui.label(theme::small_text("Out"));
        changed |= timecode_field(
            ui,
            egui::Id::new((id_salt, "out")),
            end_ms,
            start_ms.saturating_add(1),
            maximum_ms,
            "End time",
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(theme::small_text("Duration"));
        ui.label(
            RichText::new(preview_time(end_ms.saturating_sub(*start_ms)))
                .font(theme::timecode(theme::SIZE_SMALL + 0.5))
                .color(TEXT),
        );
    })
    .response
    .on_hover_text("Time between In and Out");
    changed
}

#[cfg(test)]
mod font_catalog_ui_tests {
    use super::*;

    #[test]
    fn installed_font_names_keep_normal_punctuation() {
        let families = normalize_font_families(vec![
            "Rockwell Extra Bold & Co".to_owned(),
            "Noto Sans (Latin)".to_owned(),
            FALLBACK_FONT_FAMILY.to_owned(),
        ]);

        assert!(
            families
                .iter()
                .any(|family| family == "Rockwell Extra Bold & Co")
        );
        assert!(families.iter().any(|family| family == "Noto Sans (Latin)"));
    }

    #[test]
    fn installed_font_names_drop_only_ass_delimiters_and_controls() {
        let families = normalize_font_families(vec![
            "Unsafe, Family".to_owned(),
            "Unsafe\nFamily".to_owned(),
            "Safe Family".to_owned(),
            FALLBACK_FONT_FAMILY.to_owned(),
        ]);

        assert_eq!(families, vec!["Safe Family", FALLBACK_FONT_FAMILY]);
    }
}

#[cfg(test)]
mod timecode_ui_tests {
    use super::parse_timecode_milliseconds;

    #[test]
    fn timecode_accepts_preview_and_compact_human_forms() {
        assert_eq!(parse_timecode_milliseconds("0:02.250"), Some(2_250.0));
        assert_eq!(parse_timecode_milliseconds("1:02.25"), Some(62_250.0));
        assert_eq!(parse_timecode_milliseconds("1:02:03.5"), Some(3_723_500.0));
        assert_eq!(parse_timecode_milliseconds("30"), Some(30_000.0));
    }

    #[test]
    fn timecode_rejects_invalid_clock_parts() {
        assert_eq!(parse_timecode_milliseconds(""), None);
        assert_eq!(parse_timecode_milliseconds("1:60.000"), None);
        assert_eq!(parse_timecode_milliseconds("1:60:00"), None);
        assert_eq!(parse_timecode_milliseconds("1:02:60"), None);
        assert_eq!(parse_timecode_milliseconds("1:02:03:04"), None);
        assert_eq!(parse_timecode_milliseconds("-1"), None);
    }
}

/// QA-only: open the Audio inspector and expand the audio lanes so a
/// screenshot harness can capture them without driving the pointer.
pub(crate) fn qa_show_audio(context: &egui::Context) {
    editor::select_editor_tool_at(context, EditorTool::Audio);
    timeline::show_audio_lanes(context);
}

/// QA-only: run the library "Reveal in Explorer" action for one clip.
pub(crate) fn qa_reveal(studio: &Studio, clip_id: &str) {
    if let Some(clip) = studio.clips.iter().find(|clip| clip.id == clip_id) {
        library::reveal_in_explorer(studio, clip);
    }
}
