//! Library "Projects" scope: saved edits with real changes.
//!
//! Draft parsing runs on a worker thread; this module keeps one cached
//! snapshot and refreshes it whenever the storage reports a draft write.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use egui::CornerRadius;
use noisetoggle_clip_studio::projects::{self, ProjectSummary};
use noisetoggle_clip_studio::storage::Storage;

use super::*;
use super::{icons, theme};

struct ProjectCache {
    /// Draft generation the cached summaries were built from (in-process).
    revision: Option<u64>,
    requested_revision: Option<u64>,
    summaries: Option<Arc<Vec<ProjectSummary>>>,
    pending: Option<mpsc::Receiver<Result<Vec<ProjectSummary>, String>>>,
    error: Option<String>,
}

static CACHE: Mutex<ProjectCache> = Mutex::new(ProjectCache {
    revision: None,
    requested_revision: None,
    summaries: None,
    pending: None,
    error: None,
});

#[derive(Clone, Debug)]
enum PendingAction {
    StartNewEdit(String),
    RemoveSaved(String),
}

static PENDING: Mutex<Option<PendingAction>> = Mutex::new(None);

fn lock_cache() -> std::sync::MutexGuard<'static, ProjectCache> {
    CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn set_pending(action: PendingAction) {
    *PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(action);
}

fn pending_action() -> Option<PendingAction> {
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn clear_pending() {
    *PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Refreshes the cached summaries when the draft store changed. Work runs off
/// the UI thread; while a load is in flight the previous snapshot is shown and
/// one delayed repaint is requested.
fn refresh(studio: &Studio, context: &egui::Context) {
    let generation = studio.storage.drafts_generation();
    let mut cache = lock_cache();

    if let Some(receiver) = cache.pending.as_ref() {
        match receiver.try_recv() {
            Ok(Ok(summaries)) => {
                cache.pending = None;
                cache.revision = cache.requested_revision;
                cache.summaries = Some(Arc::new(summaries));
                cache.error = None;
            }
            Ok(Err(error)) => {
                cache.pending = None;
                cache.revision = cache.requested_revision;
                cache.error = Some(error);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                cache.pending = None;
                cache.revision = cache.requested_revision;
                cache.error = Some("Reading saved edits failed".to_owned());
            }
            Err(mpsc::TryRecvError::Empty) => {
                context.request_repaint_after(Duration::from_millis(120));
                return;
            }
        }
    }

    if cache.pending.is_none() && cache.revision != Some(generation) {
        let root = studio.storage.data_dir().to_path_buf();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("clip-projects-scan".into())
            .spawn(move || {
                let result = Storage::open(&root)
                    .and_then(|storage| projects::list_summaries(&storage))
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(result);
            });
        if spawned.is_ok() {
            cache.pending = Some(receiver);
            cache.requested_revision = Some(generation);
            context.request_repaint_after(Duration::from_millis(120));
        }
    }
}

/// Latest summary snapshot. Cheap: a lock and an `Arc` clone after the first
/// load, with parsing on the worker thread.
pub(crate) fn summaries(studio: &Studio, context: &egui::Context) -> Arc<Vec<ProjectSummary>> {
    refresh(studio, context);
    lock_cache().summaries.clone().unwrap_or_default()
}

/// Count shown beside the Projects scope in the Library sidebar.
pub(crate) fn project_count(studio: &Studio, context: &egui::Context) -> usize {
    summaries(studio, context).len()
}

/// True when a recording has a saved edit that actually changed something.
pub(crate) fn clip_has_saved_edit(
    studio: &Studio,
    context: &egui::Context,
    recording_id: &str,
) -> bool {
    summaries(studio, context)
        .iter()
        .any(|summary| summary.recording_id == recording_id)
}

// ------------------------------------------------------------------ panel

pub(crate) fn projects_panel(studio: &mut Studio, ui: &mut egui::Ui) {
    let summaries = summaries(studio, ui.ctx());

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Projects")
                .font(theme::semibold(theme::SIZE_TITLE))
                .color(theme::TEXT),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new(format!(
                "{} saved edit{}",
                summaries.len(),
                if summaries.len() == 1 { "" } else { "s" }
            ))
            .font(theme::body())
            .color(theme::TEXT_MUTED),
        );
    });
    ui.add_space(10.0);
    theme::divider(ui);
    ui.add_space(12.0);

    if summaries.is_empty() {
        theme::empty_state(
            ui,
            icons::PENCIL_SIMPLE,
            "No saved edits",
            "Edits you make in the Editor are saved automatically and appear here.",
            None,
        );
        if let Some(error) = lock_cache().error.clone() {
            ui.add_space(theme::S2);
            ui.label(
                RichText::new(error)
                    .font(theme::small())
                    .color(theme::DANGER),
            );
        }
        return;
    }

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for summary in summaries.iter() {
                project_row(studio, ui, summary);
                ui.add_space(8.0);
            }
        });
}

fn project_row(studio: &mut Studio, ui: &mut egui::Ui, summary: &ProjectSummary) {
    // Prefer the library's title (including a user rename) when the recording
    // is still on the current page; otherwise fall back to the file stem.
    let title = studio
        .clips
        .iter()
        .find(|clip| clip.id == summary.recording_id)
        .map_or_else(|| summary.title.clone(), |clip| clip.title.clone());
    let mut open = false;
    let response = egui::Frame::new()
        .fill(theme::PANEL)
        .corner_radius(CornerRadius::same(theme::R_LG))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                project_thumbnail(studio, ui, summary, Vec2::new(150.0, 84.0));
                ui.add_space(12.0);
                let button_width = 132.0;
                let text_width = (ui.available_width() - button_width - 8.0).max(120.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(text_width, 84.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(text_width);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(&title)
                                    .font(theme::semibold(theme::SIZE_SECTION))
                                    .color(theme::TEXT),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&title);
                        ui.label(
                            RichText::new(format!(
                                "Edited {} · {}",
                                projects::friendly_edited_at(summary.updated_at),
                                format_duration(summary.timeline_duration_ms)
                            ))
                            .font(theme::small())
                            .color(theme::TEXT_MUTED),
                        );
                        let source = summary
                            .source_paths
                            .first()
                            .map_or_else(String::new, |path| path.display().to_string());
                        if summary.source_available {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&source)
                                        .font(theme::small())
                                        .color(theme::TEXT_FAINT),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&source);
                        } else {
                            let notice = ui.label(
                                RichText::new("Source missing")
                                    .font(theme::small())
                                    .color(theme::WARNING),
                            );
                            if !source.is_empty() {
                                notice.on_hover_text(format!("Last known path: {source}"));
                            }
                        }
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::secondary_button(ui, "Continue editing").clicked() {
                        open = true;
                    }
                });
            });
        })
        .response
        .interact(Sense::click());
    if response.hovered() {
        ui.painter().rect_stroke(
            response.rect,
            CornerRadius::same(theme::R_LG),
            Stroke::new(1.0_f32, theme::LINE_STRONG),
            egui::StrokeKind::Inside,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    theme::focus_ring(ui, &response);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title.clone()));
    if response.clicked() {
        open = true;
    }
    if open && let Err(error) = studio.open_saved_project(&summary.recording_id) {
        studio.set_error(error);
    }
}

fn project_thumbnail(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    summary: &ProjectSummary,
    size: Vec2,
) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) && !summary.thumbnail_path.as_os_str().is_empty() {
        studio.request_thumbnail(&thumbnail_stub(summary));
    }
    ui.painter()
        .rect_filled(rect, CornerRadius::same(theme::R_LG), theme::FIELD);
    if let Some(texture) = studio
        .thumbnails
        .get(&summary.recording_id)
        .and_then(|slot| slot.texture.as_ref())
    {
        egui::Image::from_texture(egui::load::SizedTexture::from_handle(texture))
            .corner_radius(theme::R_LG)
            .paint_at(ui, rect);
        return rect;
    }
    paint_placeholder(ui.painter(), rect, !summary.source_available);
    rect
}

/// Minimal [`Clip`] used only to key the library thumbnail cache; the cache
/// keys by recording id and probes the source path.
fn thumbnail_stub(summary: &ProjectSummary) -> Clip {
    Clip {
        id: summary.recording_id.clone(),
        path: summary.thumbnail_path.clone(),
        title: summary.title.clone(),
        game: String::new(),
        recorded_at: String::new(),
        duration_ms: summary.timeline_duration_ms,
        width: 0,
        height: 0,
        fps: 0.0,
        video_codec: String::new(),
        audio_codecs: Vec::new(),
        audio_tracks: 0,
        initial_audio_tracks: Vec::new(),
        audio_metadata_stale: false,
        size_bytes: 0,
        modified_ns: 0,
        bitrate: 0,
        hdr: false,
        source: String::new(),
        error: None,
        favorite: false,
        upload_status: String::new(),
        share_url: None,
    }
}

fn paint_placeholder(painter: &egui::Painter, rect: egui::Rect, missing: bool) {
    let color = if missing {
        theme::TEXT_FAINT
    } else {
        theme::TEXT_MUTED
    };
    let center = rect.center();
    let radius = (rect.height() * 0.16).clamp(10.0, 18.0);
    painter.circle_stroke(center, radius, Stroke::new(1.2_f32, color));
    if !missing {
        let play = vec![
            center + Vec2::new(radius * 0.18, 0.0),
            center + Vec2::new(-radius * 0.42, -radius * 0.42),
            center + Vec2::new(-radius * 0.42, radius * 0.42),
        ];
        painter.add(egui::Shape::convex_polygon(
            play,
            color,
            Stroke::new(0.0_f32, Color32::TRANSPARENT),
        ));
    }
}

// ------------------------------------------------------------ context menu

/// Adds the saved-edit actions to a recording's context menu. Called from
/// `ui::library`; a recording without a draft shows no extra items.
pub(crate) fn project_menu_items(studio: &mut Studio, clip: &Clip, ui: &mut egui::Ui) {
    if !studio.storage.has_draft(&clip.id).unwrap_or(false) {
        return;
    }
    theme::divider(ui);
    if theme::menu_item(ui, Some(icons::PENCIL_SIMPLE), "Continue editing", None).clicked() {
        ui.close();
        if let Err(error) = studio.open_saved_project(&clip.id) {
            studio.set_error(error);
        }
    }
    if theme::menu_item(
        ui,
        Some(icons::ARROW_COUNTER_CLOCKWISE),
        "Start new edit",
        None,
    )
    .clicked()
    {
        ui.close();
        set_pending(PendingAction::StartNewEdit(clip.id.clone()));
    }
    if theme::menu_item_danger(ui, Some(icons::TRASH), "Remove saved edit").clicked() {
        ui.close();
        set_pending(PendingAction::RemoveSaved(clip.id.clone()));
    }
}

/// Draws the confirmation for a pending saved-edit action, if any. Called once
/// per Library frame after the page content.
pub(crate) fn pending_dialogs(studio: &mut Studio, context: &egui::Context) {
    let Some(action) = pending_action() else {
        return;
    };
    let mut confirm = false;
    let mut cancel = false;

    let response = egui::Modal::new(egui::Id::new("clip-studio-project-confirm"))
        .backdrop_color(Color32::from_black_alpha(160))
        .frame(theme::dialog_frame())
        .show(context, |ui| {
            ui.set_width(420.0);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let (title, body, confirm_label) = match &action {
                PendingAction::StartNewEdit(_) => (
                    "Start a new edit?",
                    "The saved edit is discarded and the complete original recording is restored. Recording files and exported videos are never changed.",
                    "Discard saved edit",
                ),
                PendingAction::RemoveSaved(_) => (
                    "Remove saved edit?",
                    "Only the saved edit is deleted. The recording, other saved edits and any exported videos stay untouched.",
                    "Remove saved edit",
                ),
            };
            ui.label(
                RichText::new(title)
                    .font(theme::semibold(18.0))
                    .color(theme::TEXT),
            );
            ui.add_space(2.0);
            ui.label(theme::muted_text(body));
            ui.add_space(theme::S4);
            ui.horizontal(|ui| {
                if theme::danger_button(ui, confirm_label).clicked() {
                    confirm = true;
                }
                let keep = match &action {
                    PendingAction::StartNewEdit(_) => "Keep saved edit and cancel",
                    PendingAction::RemoveSaved(_) => "Keep saved edit",
                };
                if theme::secondary_button(ui, keep).clicked() {
                    cancel = true;
                }
            });
        });

    if response.should_close() {
        cancel = true;
    }
    if confirm {
        let result = match &action {
            PendingAction::StartNewEdit(id) => studio.discard_saved_edit_and_open_new(id),
            PendingAction::RemoveSaved(id) => studio.remove_saved_edit(id),
        };
        if let Err(error) = result {
            studio.set_error(error);
        }
        clear_pending();
    } else if cancel {
        clear_pending();
    }
}
