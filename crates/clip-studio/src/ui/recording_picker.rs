//! Add clip recording picker.
//!
//! A modal over the editor that lists recordings from the Clip Studio library,
//! filters them, and adds a multi-selection to the current edit. The picker is
//! not a panel: it exists only while `Studio::picker_open` is set.

use super::library::{paint_duration_badge, picker_thumbnail};
use super::theme;
use super::*;
use crate::app::{AppendPlacement, Clip, Studio, format_duration};
use std::collections::HashSet;

const PICKER_STATE_ID: &str = "clip-studio-recording-picker-v1";
const PICKER_WIDTH: f32 = 720.0;
const PICKER_LIST_HEIGHT: f32 = 356.0;
const PICKER_ROW_HEIGHT: f32 = 60.0;
const PICKER_THUMB: Vec2 = Vec2::new(96.0, 54.0);

#[derive(Clone, Default)]
struct PickerState {
    search: String,
    game: Option<String>,
    folder: Option<String>,
    favorites_only: bool,
    selected: HashSet<String>,
}

pub(super) fn show(studio: &mut Studio, context: &egui::Context) {
    if !studio.picker_open {
        return;
    }
    let state_id = egui::Id::new(PICKER_STATE_ID);
    let mut state = context
        .data(|data| data.get_temp::<PickerState>(state_id))
        .unwrap_or_default();
    let mut close = false;
    let mut add = false;
    let mut browse = false;
    let mut add_audio = false;

    let total = studio.clips.len();
    let filtered = filtered_clips(studio, &state);
    let games = unique_games(&studio.clips);
    let folders = unique_folders(&studio.clips);

    let modal = egui::Modal::new(egui::Id::new("clip-studio-recording-picker"))
        .backdrop_color(Color32::from_black_alpha(160))
        .frame(theme::dialog_frame())
        .show(context, |ui| {
            // Keep the footer's button row comfortable even in a small window.
            let width = PICKER_WIDTH.min((context.content_rect().width() - 32.0).max(520.0));
            ui.set_width(width);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

            // Header: title and subtitle on the left, close pinned to the
            // top-right corner of the dialog.
            let close_size = theme::H_SM;
            let header_text_w = (width - close_size - theme::S2).max(160.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(header_text_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(header_text_w);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new("Add clips")
                                .font(theme::semibold(18.0))
                                .color(theme::TEXT),
                        );
                        ui.add_space(2.0);
                        ui.label(theme::muted_text(
                            "Choose recordings from your library, or browse for another video. \
                             Dropping videos from Explorer onto the timeline inserts them there.",
                        ));
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(close_size, close_size),
                    Layout::top_down(Align::Max),
                    |ui| {
                        if theme::icon_button_sized(ui, icons::X, "Close", close_size, false)
                            .clicked()
                        {
                            close = true;
                        }
                    },
                );
            });
            ui.add_space(theme::S2);

            // ------------------------------------------------------ filters
            ui.horizontal(|ui| {
                // Leave room for the two dropdowns and Favorites; otherwise the
                // row overflows the dialog's width and pushes the close button
                // away from the rounded corner.
                let search_width = (ui.available_width() - 392.0).max(120.0);
                // Selection deliberately survives filtering.
                theme::search_field(
                    ui,
                    &mut state.search,
                    "Search title, game or file",
                    search_width,
                );
                egui::ComboBox::from_id_salt("picker-game")
                    .selected_text(state.game.as_deref().unwrap_or("All games"))
                    .width(132.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(state.game.is_none(), "All games")
                            .clicked()
                        {
                            state.game = None;
                        }
                        for game in &games {
                            if ui
                                .selectable_label(
                                    state.game.as_deref() == Some(game.as_str()),
                                    game,
                                )
                                .clicked()
                            {
                                state.game = Some(game.clone());
                            }
                        }
                    });
                egui::ComboBox::from_id_salt("picker-folder")
                    .selected_text(state.folder.as_deref().unwrap_or("All folders"))
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(state.folder.is_none(), "All folders")
                            .clicked()
                        {
                            state.folder = None;
                        }
                        for folder in &folders {
                            if ui
                                .selectable_label(
                                    state.folder.as_deref() == Some(folder.as_str()),
                                    folder,
                                )
                                .clicked()
                            {
                                state.folder = Some(folder.clone());
                            }
                        }
                    });
                if theme::button_sized(
                    ui,
                    theme::Kind::Ghost,
                    Some(icons::STAR),
                    "Favorites",
                    theme::H_SM,
                    state.favorites_only,
                )
                .on_hover_text("Show only favorite recordings")
                .clicked()
                {
                    state.favorites_only = !state.favorites_only;
                }
            });

            ui.add_space(theme::S2);
            ui.horizontal(|ui| {
                ui.label(theme::small_text(format!(
                    "{} of {total} recordings",
                    filtered.len()
                )));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if studio.library_has_more()
                        && theme::button_sized(
                            ui,
                            theme::Kind::Ghost,
                            None,
                            "Load more",
                            theme::H_SM,
                            false,
                        )
                        .on_hover_text("Load more recordings from the library")
                        .clicked()
                    {
                        studio.load_more_library();
                    }
                });
            });

            // -------------------------------------------------------- list
            if filtered.is_empty() {
                ui.allocate_ui(Vec2::new(ui.available_width(), 170.0), |ui| {
                    theme::empty_state(
                        ui,
                        icons::FILE_VIDEO,
                        "No recordings match",
                        "Change the search or filters, or use Browse files below.",
                        None,
                    );
                });
            } else {
                // Grow the list into tall windows but leave the header and
                // footer room in short ones.
                let list_height =
                    (context.content_rect().height() - 330.0).clamp(160.0, PICKER_LIST_HEIGHT);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(list_height)
                    .show_rows(ui, PICKER_ROW_HEIGHT, filtered.len(), |ui, rows| {
                        for row in rows {
                            let Some(clip) = filtered.get(row) else {
                                break;
                            };
                            picker_row(studio, ui, clip, &mut state);
                        }
                    });
            }

            // ------------------------------------------------------ footer
            ui.add_space(theme::S2);
            theme::divider(ui);
            ui.add_space(theme::S2);
            ui.horizontal(|ui| {
                let count = state.selected.len();
                ui.label(theme::small_text(if count == 1 {
                    "1 recording selected".to_owned()
                } else {
                    format!("{count} recordings selected")
                }));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let add_button =
                        ui.add_enabled_ui(count > 0, |ui| theme::primary_button(ui, "Add to edit"));
                    if add_button
                        .inner
                        .on_disabled_hover_text("Select at least one recording")
                        .clicked()
                    {
                        add = true;
                    }
                    if theme::button_sized(
                        ui,
                        theme::Kind::Secondary,
                        Some(icons::FOLDER_OPEN),
                        "Browse files…",
                        theme::H,
                        false,
                    )
                    .on_hover_text("Add another local video that is not in the library")
                    .clicked()
                    {
                        browse = true;
                    }
                    if theme::button_sized(
                        ui,
                        theme::Kind::Secondary,
                        Some(icons::MUSIC_NOTES),
                        "Add audio…",
                        theme::H,
                        false,
                    )
                    .on_hover_text("Add a music, sound-effect or commentary file at the playhead")
                    .clicked()
                    {
                        add_audio = true;
                    }
                    if theme::button_sized(ui, theme::Kind::Ghost, None, "Cancel", theme::H, false)
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });

    if modal.should_close() {
        close = true;
    }

    if add {
        let mut paths = Vec::new();
        for clip in &studio.clips {
            if state.selected.contains(&clip.id) {
                paths.push(clip.path.clone());
            }
        }
        if !paths.is_empty() {
            studio.append_recording_paths(paths, AppendPlacement::Append);
        }
        close = true;
    }
    if browse {
        studio.choose_files_for_edit();
        close = true;
    }
    if add_audio {
        studio.choose_audio_files_for_edit();
        close = true;
    }
    if close {
        studio.close_recording_picker();
        context.data_mut(|data| data.remove::<PickerState>(state_id));
        return;
    }
    context.data_mut(|data| data.insert_temp(state_id, state));
}

fn filtered_clips(studio: &Studio, state: &PickerState) -> Vec<Clip> {
    let search = state.search.trim().to_lowercase();
    let mut clips = studio
        .clips
        .iter()
        .filter(|clip| {
            if state.favorites_only && !clip.favorite {
                return false;
            }
            if let Some(game) = &state.game
                && &clip.game != game
            {
                return false;
            }
            if let Some(folder) = &state.folder
                && folder_name(clip) != *folder
            {
                return false;
            }
            if search.is_empty() {
                return true;
            }
            clip.title.to_lowercase().contains(&search)
                || clip.game.to_lowercase().contains(&search)
                || clip
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.to_lowercase().contains(&search))
        })
        .cloned()
        .collect::<Vec<_>>();
    // Most recent first; recorded_at is a sortable "YYYY-MM-DD HH:MM" string.
    clips.sort_by(|left, right| right.recorded_at.cmp(&left.recorded_at));
    clips
}

fn unique_games(clips: &[Clip]) -> Vec<String> {
    let mut games = clips
        .iter()
        .map(|clip| clip.game.clone())
        .filter(|game| !game.trim().is_empty())
        .collect::<Vec<_>>();
    games.sort_by_key(|game| game.to_lowercase());
    games.dedup();
    games
}

fn unique_folders(clips: &[Clip]) -> Vec<String> {
    let mut folders = clips
        .iter()
        .map(folder_name)
        .filter(|folder| !folder.trim().is_empty())
        .collect::<Vec<_>>();
    folders.sort_by_key(|folder| folder.to_lowercase());
    folders.dedup();
    folders
}

fn folder_name(clip: &Clip) -> String {
    clip.path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned()
}

fn picker_row(studio: &mut Studio, ui: &mut egui::Ui, clip: &Clip, state: &mut PickerState) {
    let selected = state.selected.contains(&clip.id);
    let (rect, hover_response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), PICKER_ROW_HEIGHT - 6.0),
        Sense::hover(),
    );
    let fill = if selected {
        theme::CONTROL_ACTIVE
    } else if hover_response.hovered() {
        theme::CONTROL_HOVER
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);

    let content = rect.shrink2(Vec2::new(8.0, 3.0));
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(content)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            // Selector square.
            let (mark_rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
            let mark_color = if selected {
                theme::ACCENT
            } else {
                theme::LINE_STRONG
            };
            ui.painter().rect_filled(
                mark_rect,
                egui::CornerRadius::same(theme::R_SM),
                if selected {
                    theme::CONTROL_ACTIVE
                } else {
                    Color32::TRANSPARENT
                },
            );
            ui.painter().rect_stroke(
                mark_rect,
                egui::CornerRadius::same(theme::R_SM),
                Stroke::new(1.0_f32, mark_color),
                egui::StrokeKind::Inside,
            );
            if selected {
                theme::paint_icon(
                    ui.painter(),
                    mark_rect.center(),
                    icons::CHECK,
                    13.0,
                    theme::ACCENT,
                );
            }

            let thumb = picker_thumbnail(studio, ui, clip, PICKER_THUMB);
            paint_duration_badge(ui, thumb, clip.duration_ms);

            let text_width = (ui.available_width() - 8.0).max(120.0);
            ui.allocate_ui_with_layout(
                Vec2::new(text_width, PICKER_THUMB.y),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(text_width);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(
                        egui::Label::new(
                            RichText::new(&clip.title)
                                .font(theme::semibold(theme::SIZE_BODY))
                                .color(theme::TEXT),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&clip.title);
                    let meta = format!(
                        "{} · {} · {}",
                        clip.game,
                        folder_name(clip),
                        clip.subtitle()
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(meta)
                                .font(theme::small())
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                    let details = format!(
                        "{} · {}",
                        format_duration(clip.duration_ms),
                        clip.recorded_at
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(details)
                                .font(theme::small())
                                .color(theme::TEXT_FAINT),
                        )
                        .truncate(),
                    );
                },
            );
        },
    );

    // Registered after the row content so a click anywhere in the row wins
    // over the hover-only labels and thumbnail.
    let response = ui.interact(
        rect,
        ui.id().with(("picker-row", clip.id.as_str())),
        Sense::click(),
    );
    theme::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            true,
            selected,
            clip.title.clone(),
        )
    });
    if response.clicked() && !state.selected.insert(clip.id.clone()) {
        state.selected.remove(&clip.id);
    }
}
