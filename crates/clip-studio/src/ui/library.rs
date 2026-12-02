use super::*;
use super::{icons, theme};
use chrono::{Datelike, NaiveDateTime, Timelike};
use eframe::egui::{CornerRadius, pos2, vec2};
use std::time::{Duration, Instant};

const GRID_GAP: f32 = 16.0;
const GRID_MIN_CARD: f32 = 208.0;
const GRID_MAX_CARD: f32 = 300.0;
const CARD_TEXT_BLOCK: f32 = 56.0;
const LIST_ROW_HEIGHT: f32 = 74.0;
const LIST_THUMB_HEIGHT: f32 = 54.0;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(220);
const SEARCH_PENDING_ID: &str = "library-search-pending";
/// Phosphor `PENCIL` (not yet declared in `icons.rs`).
const PENCIL: &str = "\u{E3AE}";

pub(super) fn library(studio: &mut Studio, context: &egui::Context) {
    flush_pending_search(studio, context);
    library_sidebar(studio, context);

    if studio.selected_clip().is_some() {
        library_inspector(studio, context);
    }

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(16, 14)),
        )
        .show(context, |ui| {
            if studio.scope == LibraryScope::Projects {
                super::projects::projects_panel(studio, ui);
                return;
            }

            library_toolbar(studio, ui);
            ui.add_space(10.0);
            theme::divider(ui);
            ui.add_space(12.0);

            let clips = studio.clips.clone();
            if clips.is_empty() {
                library_empty(studio, ui);
                return;
            }

            match studio.layout {
                LibraryLayout::Grid => virtual_grid(studio, ui, &clips),
                LibraryLayout::List => virtual_list(studio, ui, &clips),
            }
        });
    super::projects::pending_dialogs(studio, context);
}

// ------------------------------------------------------------------ sidebar

fn library_sidebar(studio: &mut Studio, context: &egui::Context) {
    egui::SidePanel::left("library-scopes")
        .resizable(false)
        .exact_width(200.0)
        .frame(
            Frame::new()
                .fill(theme::PANEL)
                .inner_margin(Margin::symmetric(10, 12)),
        )
        .show(context, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;

            let total = studio.catalog_status.total;
            let favorites = studio.catalog_status.favorites;
            let shared = studio.catalog_status.shared;
            let projects = super::projects::project_count(studio, ui.ctx());
            sidebar_scope_row(
                ui,
                studio,
                LibraryScope::All,
                icons::SQUARES_FOUR,
                "All recordings",
                Some(total),
            );
            sidebar_scope_row(
                ui,
                studio,
                LibraryScope::Favorites,
                icons::STAR,
                "Favorites",
                Some(favorites),
            );
            sidebar_scope_row(
                ui,
                studio,
                LibraryScope::Recent,
                icons::CLOCK,
                "Recent",
                None,
            );
            sidebar_scope_row(
                ui,
                studio,
                LibraryScope::Shared,
                icons::CLOUD_CHECK,
                "Shared",
                Some(shared),
            );
            sidebar_scope_row(
                ui,
                studio,
                LibraryScope::Projects,
                icons::PENCIL_SIMPLE,
                "Projects",
                Some(projects),
            );

            ui.add_space(14.0);
            ui.label(theme::small_text("Folders"));
            ui.add_space(2.0);

            let folders = studio
                .folders
                .iter()
                .map(|folder| {
                    let full = folder.path.display().to_string();
                    let name = folder
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| full.clone());
                    (name, full)
                })
                .collect::<Vec<_>>();
            for (name, full) in folders {
                let row = sidebar_row(ui, icons::FOLDER, &name, None, false, false);
                let _ = row.on_hover_text(full);
            }

            let add = sidebar_row(ui, icons::FOLDER_PLUS, "Add folder", None, false, true);
            if add.clicked() {
                studio.choose_recording_directory();
            }

            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.add_space(2.0);
                ui.label(theme::small_text(scan_summary(studio)));
            });
        });
}

fn sidebar_scope_row(
    ui: &mut egui::Ui,
    studio: &mut Studio,
    scope: LibraryScope,
    glyph: &str,
    label: &str,
    count: Option<usize>,
) {
    let selected = studio.scope == scope;
    let response = sidebar_row(ui, glyph, label, count, selected, true);
    if response.clicked() || response_activated(ui, &response) {
        studio.scope = scope;
        // The Projects scope reads drafts, not the library page.
        if scope != LibraryScope::Projects {
            apply_filters_now(studio, ui.ctx());
        } else {
            studio.selected = None;
        }
    }
}

fn sidebar_row(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    count: Option<usize>,
    selected: bool,
    interactive: bool,
) -> egui::Response {
    let width = ui.available_width();
    let sense = if interactive {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 30.0), sense);
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(theme::R), theme::CONTROL_ACTIVE);
        } else if interactive && response.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(theme::R), theme::CONTROL);
        }

        let color = if selected {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        theme::paint_icon(
            ui.painter(),
            pos2(rect.left() + 17.0, rect.center().y),
            glyph,
            16.0,
            color,
        );
        let right_pad = if count.is_some() { 44.0 } else { 10.0 };
        let text_clip = egui::Rect::from_min_max(
            pos2(rect.left() + 34.0, rect.top()),
            pos2(rect.right() - right_pad, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_clip).text(
            pos2(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::body(),
            color,
        );
        if let Some(count) = count {
            ui.painter().text(
                pos2(rect.right() - 10.0, rect.center().y),
                Align2::RIGHT_CENTER,
                count.to_string(),
                theme::small(),
                theme::TEXT_MUTED,
            );
        }
        if interactive {
            theme::focus_ring(ui, &response);
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, label)
            });
        }
    }
    response
}

// ------------------------------------------------------------------ toolbar

fn library_toolbar(studio: &mut Studio, ui: &mut egui::Ui) {
    let width = ui.available_width();
    let search_width = (width * 0.22).clamp(140.0, 210.0);

    if width >= 1080.0 {
        ui.horizontal(|ui| {
            toolbar_heading(studio, ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                toolbar_controls(studio, ui, search_width);
            });
        });
    } else {
        ui.horizontal(|ui| toolbar_heading(studio, ui));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                toolbar_controls(studio, ui, search_width);
            });
        });
    }
}

fn toolbar_heading(studio: &Studio, ui: &mut egui::Ui) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Library")
                    .font(theme::semibold(theme::SIZE_TITLE))
                    .color(theme::TEXT),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new(library_count_label(studio))
                    .font(theme::body())
                    .color(theme::TEXT_MUTED),
            );
        });
        if search_is_pending(ui.ctx()) || studio.library_page_pending() {
            ui.horizontal(|ui| {
                let _ = theme::spinner(ui, 12.0);
                ui.label(theme::small_text("Updating results"));
            });
        } else if studio.scanning {
            ui.horizontal(|ui| {
                let _ = theme::spinner(ui, 12.0);
                ui.label(theme::small_text("Indexing recordings"));
            });
        }
    });
}

fn library_count_label(studio: &Studio) -> String {
    if library_filters_active(studio) {
        format!("{} matching", studio.clips.len())
    } else if studio.clips.len() == studio.catalog_status.total {
        format!(
            "{} recording{}",
            studio.clips.len(),
            if studio.clips.len() == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "{} of {} loaded",
            studio.clips.len(),
            studio.catalog_status.total
        )
    }
}

fn toolbar_controls(studio: &mut Studio, ui: &mut egui::Ui, search_width: f32) {
    if theme::button_with(
        ui,
        theme::Kind::Secondary,
        Some(icons::DOWNLOAD_SIMPLE),
        "Import",
    )
    .clicked()
    {
        studio.import_files();
    }

    if studio.scanning || studio.library_has_more() {
        let trigger =
            theme::icon_button_sized(ui, icons::DOTS_THREE, "More library actions", 28.0, false);
        egui::Popup::menu(&trigger).width(220.0).show(|ui| {
            ui.set_min_width(220.0);
            let mut acted = false;
            if studio.scanning
                && theme::menu_item(ui, Some(icons::PROHIBIT), "Stop scanning", None).clicked()
            {
                studio.cancel_library_scan();
                acted = true;
            }
            if studio.library_has_more()
                && theme::menu_item(
                    ui,
                    Some(icons::DOWNLOAD_SIMPLE),
                    "Load more recordings",
                    None,
                )
                .clicked()
            {
                studio.load_more_library();
                acted = true;
            }
            if theme::menu_item(
                ui,
                Some(icons::ARROW_CLOCKWISE),
                "Show removed recordings…",
                None,
            )
            .clicked()
            {
                studio.open_removed_recordings();
                acted = true;
            }
            if acted {
                ui.close();
            }
        });
    }

    if theme::icon_button_sized(ui, icons::ARROWS_CLOCKWISE, "Refresh library", 28.0, false)
        .clicked()
    {
        studio.refresh();
    }

    if theme::icon_button_sized(
        ui,
        icons::LIST,
        "List view",
        28.0,
        studio.layout == LibraryLayout::List,
    )
    .clicked()
    {
        set_library_layout(studio, LibraryLayout::List);
    }
    if theme::icon_button_sized(
        ui,
        icons::GRID_FOUR,
        "Grid view",
        28.0,
        studio.layout == LibraryLayout::Grid,
    )
    .clicked()
    {
        set_library_layout(studio, LibraryLayout::Grid);
    }

    egui::ComboBox::from_id_salt("library-sort")
        .selected_text(format!("Sort: {}", sort_label(studio.sort)))
        .width(132.0)
        .show_ui(ui, |ui| {
            let before = studio.sort;
            for (sort, label) in [
                (LibrarySort::Newest, "Newest"),
                (LibrarySort::Oldest, "Oldest"),
                (LibrarySort::Name, "Name"),
                (LibrarySort::Duration, "Duration"),
                (LibrarySort::Size, "Size"),
            ] {
                ui.selectable_value(&mut studio.sort, sort, label);
            }
            if studio.sort != before {
                apply_filters_now(studio, ui.ctx());
                studio.preferences.library_sort = studio.sort;
                let _ = studio.save_preferences();
            }
        });

    filters_menu(studio, ui);

    let search = theme::search_field(ui, &mut studio.search, "Search recordings", search_width);
    if search.changed() {
        schedule_pending_search(ui);
    }
}

fn set_library_layout(studio: &mut Studio, layout: LibraryLayout) {
    if studio.layout != layout {
        studio.layout = layout;
        studio.preferences.library_layout = layout;
        let _ = studio.save_preferences();
    }
}

fn filters_menu(studio: &mut Studio, ui: &mut egui::Ui) {
    let trigger = theme::button_with(ui, theme::Kind::Ghost, Some(icons::FUNNEL), "Filters");
    egui::Popup::menu(&trigger)
        .width(240.0)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(240.0);

            let mut games = studio
                .clips
                .iter()
                .map(|clip| clip.game.trim())
                .filter(|game| !game.is_empty() && !game.eq_ignore_ascii_case("Unsorted"))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            games.sort_by_key(|game| game.to_lowercase());
            games.dedup();

            ui.label(theme::small_text("Game"));
            egui::ComboBox::from_id_salt("library-game-filter")
                .selected_text(studio.game_filter.as_deref().unwrap_or("All games"))
                .width(210.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(studio.game_filter.is_none(), "All games")
                        .clicked()
                    {
                        studio.game_filter = None;
                        apply_filters_now(studio, ui.ctx());
                    }
                    for game in &games {
                        if ui
                            .selectable_label(
                                studio.game_filter.as_deref() == Some(game.as_str()),
                                game,
                            )
                            .clicked()
                        {
                            studio.game_filter = Some(game.clone());
                            apply_filters_now(studio, ui.ctx());
                        }
                    }
                });

            ui.label(theme::small_text("Source"));
            egui::ComboBox::from_id_salt("library-source-filter")
                .selected_text(studio.source_filter.as_deref().unwrap_or("All sources"))
                .width(210.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(studio.source_filter.is_none(), "All sources")
                        .clicked()
                    {
                        studio.source_filter = None;
                        apply_filters_now(studio, ui.ctx());
                    }
                    for source in ["NVIDIA", "AMD", "OBS", "Other"] {
                        if ui
                            .selectable_label(
                                studio.source_filter.as_deref() == Some(source),
                                source,
                            )
                            .clicked()
                        {
                            studio.source_filter = Some(source.to_owned());
                            apply_filters_now(studio, ui.ctx());
                        }
                    }
                });

            ui.label(theme::small_text("Recorded"));
            egui::ComboBox::from_id_salt("library-date-filter")
                .selected_text(date_filter_label(studio.date_filter))
                .width(210.0)
                .show_ui(ui, |ui| {
                    for value in [
                        DateFilter::Any,
                        DateFilter::LastDay,
                        DateFilter::LastWeek,
                        DateFilter::LastMonth,
                    ] {
                        if ui
                            .selectable_value(
                                &mut studio.date_filter,
                                value,
                                date_filter_label(value),
                            )
                            .clicked()
                        {
                            apply_filters_now(studio, ui.ctx());
                        }
                    }
                });

            if library_filters_active(studio) {
                theme::divider(ui);
                if theme::button_sized(ui, theme::Kind::Ghost, None, "Clear filters", 26.0, false)
                    .clicked()
                {
                    clear_library_filters(studio);
                    ui.close();
                }
            }
        });
}

// --------------------------------------------------------------- grid/list

fn virtual_grid(studio: &mut Studio, ui: &mut egui::Ui, clips: &[Clip]) {
    let width = ui.available_width();
    let content_width = (width - 2.0).max(1.0);
    let columns =
        (((content_width + GRID_GAP) / (GRID_MIN_CARD + GRID_GAP)).floor() as usize).max(1);
    let card_width = ((content_width - GRID_GAP * (columns.saturating_sub(1)) as f32)
        / columns as f32)
        .clamp(160.0, GRID_MAX_CARD);
    let card_height = card_width * 9.0 / 16.0 + CARD_TEXT_BLOCK;
    let row_height = card_height + GRID_GAP;
    let rows = clips.len().div_ceil(columns);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, row_height, rows, |ui, row_range| {
            for row in row_range {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), row_height),
                    Layout::left_to_right(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = GRID_GAP;
                        for column in 0..columns {
                            let index = row * columns + column;
                            let Some(clip) = clips.get(index) else {
                                break;
                            };
                            // Key every card by its recording so an open context
                            // menu stays with that recording when the grid reflows
                            // (for example when the details panel opens).
                            ui.push_id(("clip-card", clip.id.as_str()), |ui| {
                                clip_card(studio, ui, clip, card_width);
                            });
                        }
                    },
                );
            }
        });
}

fn virtual_list(studio: &mut Studio, ui: &mut egui::Ui, clips: &[Clip]) {
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, LIST_ROW_HEIGHT, clips.len(), |ui, row_range| {
            for index in row_range {
                if let Some(clip) = clips.get(index) {
                    ui.push_id(("clip-row", clip.id.as_str()), |ui| {
                        clip_list_row(studio, ui, clip);
                    });
                }
            }
        });
}

fn clip_card(studio: &mut Studio, ui: &mut egui::Ui, clip: &Clip, width: f32) {
    let selected = studio.selected.as_deref() == Some(clip.id.as_str());
    let thumb_height = width * 9.0 / 16.0;
    let card_height = thumb_height + CARD_TEXT_BLOCK;

    let mut favorite_rect = None;
    let mut favorite_clicked = false;
    let mut thumb_rect = egui::Rect::NOTHING;

    let response = ui
        .allocate_ui_with_layout(
            Vec2::new(width, card_height),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(width);
                ui.set_min_height(card_height);
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                let thumb = clip_thumbnail(studio, ui, clip, Vec2::new(width, thumb_height));
                thumb_rect = thumb;
                let hovered = ui.rect_contains_pointer(thumb);
                if hovered {
                    ui.painter().rect_filled(
                        thumb,
                        CornerRadius::same(theme::R_LG),
                        Color32::from_white_alpha(10),
                    );
                }

                paint_duration_badge(ui, thumb, clip.duration_ms);
                if is_uploaded(clip) {
                    paint_upload_badge(ui, thumb);
                }
                if super::projects::clip_has_saved_edit(studio, ui.ctx(), &clip.id) {
                    paint_edited_badge(ui, thumb);
                }
                let favorite = favorite_overlay(ui, clip, thumb, hovered);
                favorite_rect = Some(favorite.rect);
                favorite_clicked = favorite.clicked();

                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&clip.title)
                            .font(theme::semibold(theme::SIZE_BODY))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                )
                .on_hover_text(&clip.title);
                ui.add_space(2.0);
                let meta = format!(
                    "{} · {}",
                    game_label(clip),
                    friendly_date(&clip.recorded_at)
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(meta)
                            .font(theme::small())
                            .color(theme::TEXT_MUTED),
                    )
                    .truncate(),
                );
            },
        )
        .response
        .interact(Sense::click());

    if selected {
        ui.painter().rect_stroke(
            thumb_rect,
            CornerRadius::same(theme::R_LG),
            Stroke::new(2.0_f32, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    } else if response.hovered() {
        ui.painter().rect_stroke(
            thumb_rect,
            CornerRadius::same(theme::R_LG),
            Stroke::new(1.0_f32, theme::LINE_STRONG),
            egui::StrokeKind::Inside,
        );
    }
    theme::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, clip.title.clone())
    });

    let favorite_hit = route_favorite_click(
        response.clicked(),
        favorite_clicked,
        favorite_rect,
        response
            .interact_pointer_pos()
            .or_else(|| ui.input(|input| input.pointer.interact_pos())),
    );
    if favorite_hit {
        studio.toggle_favorite(&clip.id);
    } else if response.clicked() || response_activated(ui, &response) {
        studio.select_clip(&clip.id);
    }
    if response.double_clicked() && !favorite_hit {
        studio.open_editor(&clip.id);
    }
    // Showing the details panel reflows the grid under the open context
    // menu, so a right-click only moves an existing selection; it never
    // opens the panel. Menu actions always name this recording explicitly.
    if response.secondary_clicked() && studio.selected.is_some() {
        studio.select_clip(&clip.id);
    }
    response.context_menu(|ui| clip_context_menu(studio, clip, ui));
}

fn clip_list_row(studio: &mut Studio, ui: &mut egui::Ui, clip: &Clip) {
    let selected = studio.selected.as_deref() == Some(clip.id.as_str());
    let compact = ui.available_width() < 620.0;

    let mut favorite_rect = None;
    let mut favorite_clicked = false;
    let response = Frame::new()
        .fill(if selected {
            theme::CONTROL_ACTIVE
        } else {
            Color32::TRANSPARENT
        })
        .corner_radius(CornerRadius::same(theme::R))
        .inner_margin(Margin::symmetric(8, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                clip_thumbnail(studio, ui, clip, Vec2::new(96.0, LIST_THUMB_HEIGHT));
                ui.add_space(6.0);

                let right_width = if compact { 80.0 } else { 160.0 };
                let text_width = (ui.available_width() - right_width).max(80.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(text_width, LIST_THUMB_HEIGHT),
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
                            "{} · {}",
                            game_label(clip),
                            friendly_date(&clip.recorded_at)
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(meta)
                                    .font(theme::small())
                                    .color(theme::TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    },
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let favorite = favorite_button(ui, clip.favorite);
                    favorite_rect = Some(favorite.rect);
                    favorite_clicked = favorite.clicked();
                    if super::projects::clip_has_saved_edit(studio, ui.ctx(), &clip.id) {
                        theme::badge(ui, "Edited", theme::TEXT_MUTED);
                    }
                    if !compact {
                        ui.label(
                            RichText::new(format_bytes(clip.size_bytes))
                                .font(theme::small())
                                .color(theme::TEXT_MUTED),
                        );
                    }
                    ui.label(
                        RichText::new(format_duration(clip.duration_ms))
                            .font(theme::small())
                            .color(theme::TEXT_MUTED),
                    );
                });
            });
        })
        .response
        .interact(Sense::click());

    if selected {
        ui.painter().rect_stroke(
            response.rect,
            CornerRadius::same(theme::R),
            Stroke::new(2.0_f32, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    } else if response.hovered() {
        ui.painter().rect_stroke(
            response.rect,
            CornerRadius::same(theme::R),
            Stroke::new(1.0_f32, theme::LINE_STRONG),
            egui::StrokeKind::Inside,
        );
    }
    theme::focus_ring(ui, &response);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, clip.title.clone())
    });

    let favorite_hit = route_favorite_click(
        response.clicked(),
        favorite_clicked,
        favorite_rect,
        response
            .interact_pointer_pos()
            .or_else(|| ui.input(|input| input.pointer.interact_pos())),
    );
    if favorite_hit {
        studio.toggle_favorite(&clip.id);
    } else if response.clicked() || response_activated(ui, &response) {
        studio.select_clip(&clip.id);
    }
    if response.double_clicked() && !favorite_hit {
        studio.open_editor(&clip.id);
    }
    // Showing the details panel reflows the grid under the open context
    // menu, so a right-click only moves an existing selection; it never
    // opens the panel. Menu actions always name this recording explicitly.
    if response.secondary_clicked() && studio.selected.is_some() {
        studio.select_clip(&clip.id);
    }
    response.context_menu(|ui| clip_context_menu(studio, clip, ui));
    ui.add_space(4.0);
}

// -------------------------------------------------------------- thumbnails

fn clip_thumbnail(studio: &mut Studio, ui: &mut egui::Ui, clip: &Clip, size: Vec2) -> egui::Rect {
    clip_thumbnail_inner(studio, ui, clip, size, false)
}

/// Thumbnail for the Add clip picker, which may load while the editor owns the
/// preview player.
pub(super) fn picker_thumbnail(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    clip: &Clip,
    size: Vec2,
) -> egui::Rect {
    clip_thumbnail_inner(studio, ui, clip, size, true)
}

fn clip_thumbnail_inner(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    clip: &Clip,
    size: Vec2,
    picker: bool,
) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        if picker {
            studio.request_picker_thumbnail(clip);
        } else {
            studio.request_thumbnail(clip);
        }
    }
    ui.painter()
        .rect_filled(rect, CornerRadius::same(theme::R_LG), theme::FIELD);

    if let Some(texture) = studio
        .thumbnails
        .get(&clip.id)
        .and_then(|slot| slot.texture.as_ref())
    {
        egui::Image::from_texture(egui::load::SizedTexture::from_handle(texture))
            .corner_radius(theme::R_LG)
            .paint_at(ui, rect);
        return rect;
    }

    let has_error = studio
        .thumbnails
        .get(&clip.id)
        .is_some_and(|slot| slot.error.is_some());
    paint_video_placeholder(ui.painter(), rect, has_error);
    if has_error {
        ui.painter().text(
            rect.center_bottom() + Vec2::new(0.0, -8.0),
            Align2::CENTER_BOTTOM,
            "Preview unavailable",
            FontId::proportional(theme::SIZE_SMALL),
            theme::TEXT_MUTED,
        );
    }
    rect
}

fn paint_video_placeholder(painter: &egui::Painter, rect: egui::Rect, has_error: bool) {
    let color = if has_error {
        theme::TEXT_FAINT
    } else {
        theme::TEXT_MUTED
    };
    let center = rect.center();
    let radius = (rect.height() * 0.13).clamp(12.0, 20.0);
    painter.circle_stroke(center, radius, Stroke::new(1.2_f32, color));
    if !has_error {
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

pub(super) fn paint_duration_badge(ui: &egui::Ui, thumb: egui::Rect, duration_ms: u64) {
    let text = format_duration(duration_ms);
    let galley = ui
        .painter()
        .layout_no_wrap(text, theme::small(), theme::TEXT);
    let size = vec2(galley.size().x + 12.0, 20.0);
    let rect = egui::Rect::from_min_size(
        pos2(thumb.right() - 6.0 - size.x, thumb.bottom() - 6.0 - size.y),
        size,
    );
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(theme::R_SM),
        Color32::from_black_alpha(178),
    );
    ui.painter().galley(
        pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0),
        galley,
        theme::TEXT,
    );
}

fn paint_upload_badge(ui: &egui::Ui, thumb: egui::Rect) {
    let center = pos2(thumb.left() + 16.0, thumb.bottom() - 16.0);
    ui.painter()
        .circle_filled(center, 11.0, Color32::from_black_alpha(150));
    theme::paint_icon(
        ui.painter(),
        center,
        icons::CLOUD_CHECK,
        13.0,
        theme::SUCCESS,
    );
}

/// Small "Edited" chip for a recording that has a meaningful saved draft.
fn paint_edited_badge(ui: &egui::Ui, thumb: egui::Rect) {
    let galley = ui
        .painter()
        .layout_no_wrap("Edited".to_owned(), theme::small(), theme::TEXT);
    let size = vec2(galley.size().x + 12.0, 18.0);
    let rect = egui::Rect::from_min_size(pos2(thumb.left() + 6.0, thumb.top() + 6.0), size);
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(theme::R_SM),
        Color32::from_black_alpha(150),
    );
    ui.painter().galley(
        pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0),
        galley,
        theme::TEXT,
    );
}

fn favorite_overlay(
    ui: &mut egui::Ui,
    clip: &Clip,
    thumb: egui::Rect,
    hovered: bool,
) -> egui::Response {
    let center = pos2(thumb.right() - 20.0, thumb.top() + 20.0);
    let hit = egui::Rect::from_center_size(center, Vec2::splat(28.0));
    let response = ui
        .interact(
            hit,
            ui.id().with(("library-favorite", clip.id.as_str())),
            Sense::click(),
        )
        .on_hover_text(if clip.favorite {
            "Remove from favorites"
        } else {
            "Add to favorites"
        });
    if clip.favorite || hovered || response.hovered() {
        ui.painter()
            .circle_filled(center, 13.0, Color32::from_black_alpha(150));
        paint_star(
            ui.painter(),
            center,
            7.5,
            clip.favorite,
            if clip.favorite {
                theme::ACCENT
            } else {
                theme::TEXT
            },
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            if clip.favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            },
        )
    });
    response
}

fn favorite_button(ui: &mut egui::Ui, favorite: bool) -> egui::Response {
    let response = ui
        .add(
            egui::Button::new("")
                .frame(false)
                .min_size(Vec2::new(24.0, 22.0)),
        )
        .on_hover_text(if favorite {
            "Remove from favorites"
        } else {
            "Add to favorites"
        });
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            if favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            },
        )
    });
    paint_star(
        ui.painter(),
        response.rect.center(),
        7.0,
        favorite,
        if favorite {
            theme::ACCENT
        } else if response.hovered() {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
    response
}

fn paint_star(
    painter: &egui::Painter,
    center: egui::Pos2,
    outer_radius: f32,
    filled: bool,
    color: Color32,
) {
    let points = (0..10)
        .map(|index| {
            let angle = -std::f32::consts::FRAC_PI_2 + index as f32 * std::f32::consts::PI / 5.0;
            let radius = if index % 2 == 0 {
                outer_radius
            } else {
                outer_radius * 0.44
            };
            center + Vec2::angled(angle) * radius
        })
        .collect::<Vec<_>>();

    if filled {
        for index in (0..10).step_by(2) {
            let previous = points[(index + 9) % 10];
            let tip = points[index];
            let next = points[(index + 1) % 10];
            painter.add(egui::Shape::convex_polygon(
                vec![center, previous, tip],
                color,
                Stroke::NONE,
            ));
            painter.add(egui::Shape::convex_polygon(
                vec![center, tip, next],
                color,
                Stroke::NONE,
            ));
        }
    } else {
        painter.add(egui::Shape::closed_line(
            points,
            Stroke::new(1.2_f32, color),
        ));
    }
}

// ---------------------------------------------------------------- inspector

fn library_inspector(studio: &mut Studio, context: &egui::Context) {
    egui::SidePanel::right("clip-details")
        .resizable(true)
        .default_width(300.0)
        .width_range(276.0..=360.0)
        .frame(
            Frame::new()
                .fill(theme::PANEL)
                .inner_margin(Margin::symmetric(14, 14)),
        )
        .show(context, |ui| {
            let Some(clip) = studio.selected_clip().cloned() else {
                return;
            };
            let mut hide = false;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Details")
                                .font(theme::semibold(theme::SIZE_SECTION))
                                .color(theme::TEXT),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            hide = theme::icon_button_sized(
                                ui,
                                icons::SIDEBAR_SIMPLE,
                                "Hide details",
                                26.0,
                                false,
                            )
                            .clicked();
                        });
                    });
                    ui.add_space(8.0);

                    let width = ui.available_width();
                    clip_thumbnail(studio, ui, &clip, Vec2::new(width, width * 9.0 / 16.0));
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&clip.title)
                                .font(theme::semibold(theme::SIZE_SECTION))
                                .color(theme::TEXT),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&clip.title);
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        if theme::button_with(
                            ui,
                            theme::Kind::Primary,
                            Some(icons::PENCIL_SIMPLE),
                            "Edit",
                        )
                        .clicked()
                        {
                            studio.open_editor(&clip.id);
                        }
                        if theme::button_with(
                            ui,
                            theme::Kind::Secondary,
                            Some(icons::SCISSORS),
                            "Quick Trim",
                        )
                        .clicked()
                        {
                            open_quick_trim(studio, &clip, ui);
                        }
                    });

                    ui.add_space(8.0);
                    theme::divider(ui);
                    ui.add_space(8.0);

                    inspector_details(ui, &clip);
                    ui.add_space(8.0);
                    inspector_edit_controls(ui, studio, &clip);

                    if let Some(url) = clip.share_url.as_deref() {
                        ui.add_space(8.0);
                        theme::divider(ui);
                        ui.add_space(8.0);
                        inspector_share(ui, &clip, url);
                    }

                    ui.add_space(8.0);
                    theme::divider(ui);
                    ui.add_space(8.0);
                    inspector_actions_menu(ui, studio, &clip);
                });
            if hide {
                studio.selected = None;
            }
        });
}

fn inspector_details(ui: &mut egui::Ui, clip: &Clip) {
    theme::detail_row(ui, "Game", game_label(clip));
    theme::detail_row(ui, "Resolution", &resolution_label(clip));
    theme::detail_row(ui, "Frame rate", &fps_label(clip));
    theme::detail_row(ui, "Duration", &format_duration(clip.duration_ms));
    theme::detail_row(ui, "Size", &format_bytes(clip.size_bytes));
    theme::detail_row(ui, "Recorded", &clip.recorded_at);
    path_detail_row(ui, &clip.path.display().to_string());

    let _ = theme::disclosure(ui, "library-more-details", "More details", false, |ui| {
        theme::detail_row(
            ui,
            "Video",
            if clip.video_codec.is_empty() {
                "Unknown"
            } else {
                &clip.video_codec
            },
        );
        let audio = if clip.audio_tracks == 0 {
            "None".to_owned()
        } else {
            format!(
                "{} track{} · {}",
                clip.audio_tracks,
                if clip.audio_tracks == 1 { "" } else { "s" },
                if clip.audio_codecs.is_empty() {
                    "Unknown codec".to_owned()
                } else {
                    clip.audio_codecs.join(", ")
                }
            )
        };
        theme::detail_row(ui, "Audio", &audio);
        theme::detail_row(
            ui,
            "Bitrate",
            &if clip.bitrate > 0 {
                format!("{} kb/s", clip.bitrate / 1000)
            } else {
                "Unknown".to_owned()
            },
        );
        theme::detail_row(ui, "Range", if clip.hdr { "HDR" } else { "SDR" });
        theme::detail_row(ui, "Source", &clip.source);
        theme::detail_row(ui, "Upload", upload_status_label(&clip.upload_status));
        if let Some(error) = &clip.error {
            ui.add_space(4.0);
            ui.label(
                RichText::new(error)
                    .font(theme::small())
                    .color(theme::DANGER),
            );
        }
    });
}

fn path_detail_row(ui: &mut egui::Ui, path: &str) {
    ui.horizontal(|ui| {
        ui.set_min_height(22.0);
        ui.label(theme::muted_text("Path"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(path)
                        .monospace()
                        .size(theme::SIZE_SMALL)
                        .color(theme::TEXT_MUTED),
                )
                .truncate(),
            )
            .on_hover_text(path);
        });
    });
}

fn inspector_edit_controls(ui: &mut egui::Ui, studio: &mut Studio, clip: &Clip) {
    let page_pending = studio.library_page_pending();
    sync_edit_buffer(
        &mut studio.game_edit_id,
        &mut studio.game_edit_text,
        &clip.id,
        &clip.game,
        page_pending,
    );
    sync_edit_buffer(
        &mut studio.date_edit_id,
        &mut studio.date_edit_text,
        &clip.id,
        &clip.recorded_at,
        page_pending,
    );

    let _ = theme::disclosure(ui, "library-edit-details", "Edit details", false, |ui| {
        ui.label(theme::small_text("Game"));
        ui.add(
            egui::TextEdit::singleline(&mut studio.game_edit_text)
                .hint_text("Game name")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            if theme::button_sized(ui, theme::Kind::Ghost, None, "Apply", 24.0, false).clicked() {
                studio.set_game_correction(&clip.id, Some(studio.game_edit_text.clone()));
            }
            if theme::button_sized(ui, theme::Kind::Ghost, None, "Reset", 24.0, false).clicked() {
                studio.set_game_correction(&clip.id, None);
                studio.game_edit_id = Some(edit_pending_key(&clip.id));
            }
        });

        ui.add_space(6.0);
        ui.label(theme::small_text("Recorded"));
        ui.add(
            egui::TextEdit::singleline(&mut studio.date_edit_text)
                .hint_text("YYYY-MM-DD HH:MM")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            if theme::button_sized(ui, theme::Kind::Ghost, None, "Apply", 24.0, false).clicked() {
                studio.set_date_correction(&clip.id, &studio.date_edit_text.clone());
            }
            if theme::button_sized(ui, theme::Kind::Ghost, None, "Reset", 24.0, false).clicked() {
                studio.set_date_correction(&clip.id, "");
                studio.date_edit_id = Some(edit_pending_key(&clip.id));
            }
        });
    });
}

fn inspector_share(ui: &mut egui::Ui, clip: &Clip, url: &str) {
    ui.label(theme::small_text("Share link"));
    ui.add(
        egui::Label::new(RichText::new(url).font(theme::small()).color(theme::ACCENT)).truncate(),
    )
    .on_hover_text(url);
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if theme::button_sized(ui, theme::Kind::Ghost, None, "Copy link", 26.0, false).clicked() {
            ui.ctx().copy_text(url.to_owned());
        }
        if theme::button_sized(ui, theme::Kind::Ghost, None, "Open", 26.0, false).clicked() {
            open_external_link(url);
        }
        if theme::button_sized(ui, theme::Kind::Ghost, None, "Copy title", 26.0, false).clicked() {
            ui.ctx().copy_text(clip.title.clone());
        }
        if theme::button_sized(ui, theme::Kind::Ghost, None, "Copy details", 26.0, false).clicked()
        {
            ui.ctx().copy_text(share_details(clip, url));
        }
    });
}

fn inspector_actions_menu(ui: &mut egui::Ui, studio: &mut Studio, clip: &Clip) {
    let trigger = theme::button_with(
        ui,
        theme::Kind::Ghost,
        Some(icons::DOTS_THREE),
        "More actions",
    );
    egui::Popup::menu(&trigger).width(220.0).show(|ui| {
        ui.set_min_width(220.0);
        let mut acted = false;
        if theme::menu_item(ui, Some(icons::FOLDER_OPEN), "Reveal in Explorer", None).clicked() {
            reveal_in_explorer(studio, clip);
            acted = true;
        }
        if theme::menu_item(ui, Some(PENCIL), "Rename…", None).clicked() {
            studio.begin_rename(&clip.id);
            acted = true;
        }
        if theme::menu_item(ui, Some(icons::CLOUD_ARROW_UP), "Upload original", None).clicked() {
            studio.start_original_upload_id(&clip.id);
            acted = true;
        }
        theme::divider(ui);
        if theme::menu_item_danger(ui, Some(icons::TRASH), "Remove or delete…").clicked() {
            studio.begin_delete(&clip.id);
            acted = true;
        }
        if acted {
            ui.close();
        }
    });
}

fn open_quick_trim(studio: &mut Studio, clip: &Clip, ui: &mut egui::Ui) {
    studio.open_editor(&clip.id);
    if studio.tab == Tab::Editor {
        select_editor_tool(ui, EditorTool::QuickTrim);
    }
}

// ------------------------------------------------------------- empty states

fn library_empty(studio: &mut Studio, ui: &mut egui::Ui) {
    if studio.scanning {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(40.0));
            let _ = theme::spinner(ui, 28.0);
            ui.add_space(theme::S2);
            ui.label(
                RichText::new("Indexing recordings")
                    .font(theme::semibold(theme::SIZE_SECTION + 1.0))
                    .color(theme::TEXT),
            );
            ui.add_space(2.0);
            ui.label(theme::muted_text(
                "Clips appear here as their metadata becomes ready.",
            ));
            ui.add_space(theme::S3);
            if theme::button_with(
                ui,
                theme::Kind::Primary,
                Some(icons::FOLDER_PLUS),
                "Add another folder",
            )
            .clicked()
            {
                studio.choose_recording_directory();
            }
        });
        return;
    }

    let filtered = library_filters_active(studio);
    let (glyph, title, body, action) = if studio.folders.is_empty() {
        (
            icons::FOLDER_PLUS,
            "Add a recording folder",
            "Point Clip Studio at your recordings to build a searchable library.",
            "Add folder",
        )
    } else if filtered {
        (
            icons::FUNNEL,
            "No recordings match",
            "Clear the active filters to see the rest of your library.",
            "Clear filters",
        )
    } else {
        (
            icons::FILM_STRIP,
            "No recordings yet",
            "New recordings in your folders appear here automatically.",
            "Refresh",
        )
    };

    if theme::empty_state(ui, glyph, title, body, Some(action)) {
        if studio.folders.is_empty() {
            studio.choose_recording_directory();
        } else if filtered {
            cancel_pending_search(ui.ctx());
            clear_library_filters(studio);
        } else {
            studio.refresh();
        }
    }
}

// ------------------------------------------------------------ context menu

fn clip_context_menu(studio: &mut Studio, clip: &Clip, ui: &mut egui::Ui) {
    ui.set_min_width(200.0);
    if menu_action(ui, Some(icons::PENCIL_SIMPLE), "Edit") {
        studio.open_editor(&clip.id);
    }
    if menu_action(ui, Some(icons::INFO), "Open details") {
        studio.open_details(&clip.id);
    }
    if menu_action(ui, Some(icons::SCISSORS), "Quick Trim") {
        open_quick_trim(studio, clip, ui);
    }
    if menu_action(
        ui,
        Some(icons::STAR),
        if clip.favorite {
            "Remove from favorites"
        } else {
            "Add to favorites"
        },
    ) {
        studio.toggle_favorite(&clip.id);
    }
    theme::divider(ui);
    if menu_action(ui, Some(icons::FOLDER_OPEN), "Reveal in Explorer") {
        reveal_in_explorer(studio, clip);
    }
    if menu_action(ui, Some(PENCIL), "Rename…") {
        studio.begin_rename(&clip.id);
    }
    if menu_action(ui, Some(icons::CLOUD_ARROW_UP), "Upload original") {
        studio.start_original_upload_id(&clip.id);
    }
    if let Some(url) = clip.share_url.as_deref() {
        theme::divider(ui);
        if menu_action(ui, Some(icons::LINK), "Copy link") {
            ui.ctx().copy_text(url.to_owned());
        }
        if menu_action(ui, Some(icons::COPY), "Copy title") {
            ui.ctx().copy_text(clip.title.clone());
        }
        if menu_action(ui, Some(icons::COPY), "Copy details") {
            ui.ctx().copy_text(share_details(clip, url));
        }
        if menu_action(ui, Some(icons::ARROW_SQUARE_OUT), "Open link") {
            open_external_link(url);
        }
    }
    super::projects::project_menu_items(studio, clip, ui);
    theme::divider(ui);
    if theme::menu_item_danger(ui, Some(icons::TRASH), "Remove or delete…").clicked() {
        studio.begin_delete(&clip.id);
        ui.close();
    }
}

fn menu_action(ui: &mut egui::Ui, glyph: Option<&str>, label: &str) -> bool {
    let clicked = theme::menu_item(ui, glyph, label, None).clicked();
    if clicked {
        ui.close();
    }
    clicked
}

fn response_activated(ui: &egui::Ui, response: &egui::Response) -> bool {
    response.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        })
}

fn route_favorite_click(
    parent_clicked: bool,
    child_clicked: bool,
    favorite_rect: Option<egui::Rect>,
    pointer: Option<egui::Pos2>,
) -> bool {
    child_clicked
        || (parent_clicked
            && favorite_rect
                .zip(pointer)
                .is_some_and(|(rect, position)| rect.expand(2.0).contains(position)))
}

/// Reveals the recording in Explorer with the file selected. The catalog
/// resolver re-checks the disk first, so a stale stored status cannot make this
/// fall back to the folder while the file is present.
pub(crate) fn reveal_in_explorer(studio: &Studio, clip: &Clip) {
    let resolved = studio
        .catalog
        .resolve_source(&clip.id)
        .ok()
        .filter(|source| source.exists)
        .map(|source| source.path);
    let target = resolved.or_else(|| clip.path.is_file().then(|| clip.path.clone()));
    let Some(target) = target else {
        if let Some(parent) = clip.path.parent() {
            spawn_explorer(parent);
        }
        return;
    };
    #[cfg(windows)]
    {
        let plain = plain_explorer_path(&target);
        // The Shell API selects the item reliably (including in an Explorer
        // window that is already open). COM work runs off the UI thread.
        std::thread::spawn(move || {
            if !shell_select_item(&plain) {
                use std::os::windows::process::CommandExt;
                // Explorer expects the selection switch and path as one raw argument.
                let _ = std::process::Command::new("explorer.exe")
                    .raw_arg(format!("/select,\"{}\"", plain.to_string_lossy()))
                    .spawn();
            }
        });
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = target.parent() {
            spawn_explorer(parent);
        }
    }
}

fn spawn_explorer(path: &std::path::Path) {
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

/// Explorer cannot select a path written with the `\\?\` extended prefix.
/// Opens the containing folder in Explorer with `path` selected. Returns
/// `false` when the Shell could not resolve or show the item.
#[cfg(windows)]
fn shell_select_item(path: &std::path::Path) -> bool {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
    use windows::core::HSTRING;

    // SAFETY: COM is initialized for this dedicated thread and balanced below;
    // the item ID list is created and freed here and never escapes.
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let item = ILCreateFromPathW(&HSTRING::from(path.as_os_str()));
        let shown = !item.is_null() && SHOpenFolderAndSelectItems(item, None, 0).is_ok();
        if !item.is_null() {
            ILFree(Some(item));
        }
        if initialized {
            CoUninitialize();
        }
        shown
    }
}

fn plain_explorer_path(path: &std::path::Path) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        return std::path::PathBuf::from(format!("\\\\{unc}"));
    }
    if let Some(plain) = text.strip_prefix("\\\\?\\") {
        return std::path::PathBuf::from(plain);
    }
    path.to_path_buf()
}

fn share_details(clip: &Clip, url: &str) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        clip.title,
        clip.game,
        clip.subtitle(),
        url
    )
}

// ----------------------------------------------------------------- helpers

fn friendly_date(raw: &str) -> String {
    let raw = raw.trim();
    if let Ok(datetime) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M") {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let month = MONTHS[(datetime.month0() as usize).min(11)];
        return format!(
            "{} {}, {:02}:{:02}",
            datetime.day(),
            month,
            datetime.hour(),
            datetime.minute()
        );
    }
    raw.to_owned()
}

fn is_uploaded(clip: &Clip) -> bool {
    clip.share_url.is_some() || clip.upload_status.eq_ignore_ascii_case("Completed")
}

fn date_filter_label(filter: DateFilter) -> &'static str {
    match filter {
        DateFilter::Any => "Any date",
        DateFilter::LastDay => "Last 24 hours",
        DateFilter::LastWeek => "Last 7 days",
        DateFilter::LastMonth => "Last 30 days",
    }
}

fn sort_label(sort: LibrarySort) -> &'static str {
    match sort {
        LibrarySort::Newest => "Newest",
        LibrarySort::Oldest => "Oldest",
        LibrarySort::Name => "Name",
        LibrarySort::Duration => "Duration",
        LibrarySort::Size => "Size",
    }
}

fn game_label(clip: &Clip) -> &str {
    let game = clip.game.trim();
    if game.is_empty() || game.eq_ignore_ascii_case("Unsorted") {
        "No game assigned"
    } else {
        game
    }
}

fn resolution_label(clip: &Clip) -> String {
    if clip.width > 0 && clip.height > 0 {
        format!("{}×{}", clip.width, clip.height)
    } else {
        "Resolution unavailable".to_owned()
    }
}

fn fps_label(clip: &Clip) -> String {
    if clip.fps > 0.0 {
        format!("{:.2} fps", clip.fps)
    } else {
        "Frame rate unavailable".to_owned()
    }
}

fn upload_status_label(status: &str) -> &str {
    match status {
        "NotUploaded" => "Not uploaded",
        "Pending" => "Pending",
        "Uploading" => "Uploading",
        "Processing" => "Processing",
        "Completed" => "Completed",
        "Failed" => "Failed",
        "Paused" => "Paused",
        "Canceled" => "Canceled",
        other => other,
    }
}

fn scan_summary(studio: &Studio) -> String {
    if studio.scanning {
        format!("Indexing · {} ready", studio.catalog_status.indexed)
    } else if studio.folders.is_empty() {
        "No recording folders".to_owned()
    } else {
        format!(
            "{} indexed · {} folder{}",
            studio.catalog_status.indexed,
            studio.folders.len(),
            if studio.folders.len() == 1 { "" } else { "s" }
        )
    }
}

// ------------------------------------------------------------ search sync

fn schedule_pending_search(ui: &egui::Ui) {
    ui.data_mut(|data| {
        data.insert_temp(egui::Id::new(SEARCH_PENDING_ID), Instant::now());
    });
    ui.ctx().request_repaint_after(SEARCH_DEBOUNCE);
}

fn pending_search_started(context: &egui::Context) -> Option<Instant> {
    context.data(|data| data.get_temp::<Instant>(egui::Id::new(SEARCH_PENDING_ID)))
}

fn search_is_pending(context: &egui::Context) -> bool {
    pending_search_started(context).is_some()
}

fn flush_pending_search(studio: &mut Studio, context: &egui::Context) {
    let Some(started) = pending_search_started(context) else {
        return;
    };
    let remaining = SEARCH_DEBOUNCE.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        cancel_pending_search(context);
        studio.apply_library_filters();
    } else {
        context.request_repaint_after(remaining);
    }
}

fn cancel_pending_search(context: &egui::Context) {
    context.data_mut(|data| {
        data.remove::<Instant>(egui::Id::new(SEARCH_PENDING_ID));
    });
}

fn apply_filters_now(studio: &mut Studio, context: &egui::Context) {
    cancel_pending_search(context);
    studio.apply_library_filters();
}

fn edit_buffer_key(clip_id: &str, value: &str) -> String {
    format!("{clip_id}\0{value}")
}

fn edit_pending_key(clip_id: &str) -> String {
    format!("{clip_id}\0pending")
}

fn should_sync_edit_buffer(
    stored_key: Option<&str>,
    current_key: &str,
    pending_key: &str,
    page_pending: bool,
) -> bool {
    !(stored_key == Some(pending_key) && page_pending) && stored_key != Some(current_key)
}

fn sync_edit_buffer(
    stored_key: &mut Option<String>,
    text: &mut String,
    clip_id: &str,
    current_value: &str,
    page_pending: bool,
) {
    let current_key = edit_buffer_key(clip_id, current_value);
    let pending_key = edit_pending_key(clip_id);
    if should_sync_edit_buffer(
        stored_key.as_deref(),
        &current_key,
        &pending_key,
        page_pending,
    ) {
        *stored_key = Some(current_key);
        *text = current_value.to_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorite_click_wins_when_the_card_captures_the_pointer() {
        let favorite = egui::Rect::from_min_size(egui::pos2(100.0, 20.0), Vec2::splat(24.0));
        assert!(route_favorite_click(
            true,
            false,
            Some(favorite),
            Some(favorite.center())
        ));
        assert!(!route_favorite_click(
            true,
            false,
            Some(favorite),
            Some(egui::pos2(40.0, 40.0))
        ));
        assert!(route_favorite_click(
            false,
            true,
            Some(favorite),
            Some(favorite.center())
        ));
    }

    #[test]
    fn edit_buffers_track_same_id_resets_and_preserve_user_drafts() {
        let mut stored = Some(edit_buffer_key("clip-1", "Valorant"));
        let mut text = "My draft".to_owned();
        sync_edit_buffer(&mut stored, &mut text, "clip-1", "Valorant", false);
        assert_eq!(text, "My draft");

        sync_edit_buffer(&mut stored, &mut text, "clip-1", "Deadlock", false);
        assert_eq!(text, "Deadlock");

        stored = Some(edit_pending_key("clip-1"));
        text = "Old override".to_owned();
        sync_edit_buffer(&mut stored, &mut text, "clip-1", "Detected game", true);
        assert_eq!(text, "Old override");
        sync_edit_buffer(&mut stored, &mut text, "clip-1", "Detected game", false);
        assert_eq!(text, "Detected game");
    }
}
