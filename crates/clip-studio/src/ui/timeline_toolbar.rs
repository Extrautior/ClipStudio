use super::theme;
use super::*;
use noisetoggle_clip_studio::project::{SPEED_PRESETS, format_speed};

pub(super) fn timeline_actions(studio: &mut Studio, ui: &mut egui::Ui) {
    ui.scope(|ui| {
        let selected = studio.selected_segment;
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
        ui.spacing_mut().interact_size.y = theme::H_SM;
        ui.horizontal(|ui| {
        if theme::button_sized(
            ui,
            theme::Kind::Ghost,
            Some(icons::SCISSORS),
            "Split",
            theme::H_SM,
            false,
        )
        .on_hover_text("Split at playhead (S)")
        .clicked()
        {
            studio.split_at_playhead();
        }

        let can_delete = selected.is_some() || !studio.timeline_selection.items.is_empty();
        let delete = ui
            .add_enabled_ui(can_delete, |ui| {
                theme::button_sized(
                    ui,
                    theme::Kind::Ghost,
                    Some(icons::TRASH),
                    "Delete",
                    theme::H_SM,
                    false,
                )
            })
            .inner;
        if delete
            .on_disabled_hover_text("Select a clip or audio segment to delete (Del)")
            .on_hover_text(
                "Delete the selected item (Del). Video leaves a gap; Shift+Del ripples.",
            )
            .clicked()
        {
            studio.delete_timeline_selection();
        }

        let can_move_left = selected.is_some_and(|index| index > 0);
        let move_left = ui
            .add_enabled_ui(can_move_left, |ui| {
                theme::icon_button_sized(
                    ui,
                    icons::ARROW_LEFT,
                    "Move selected clip earlier",
                    theme::H_SM,
                    false,
                )
            })
            .inner;
        if move_left
            .on_disabled_hover_text("The selected clip is already first")
            .clicked()
            && let Some(index) = selected
            && let Some(project) = &mut studio.project
            && project.reorder(index, index - 1).is_ok()
        {
            studio.select_timeline_segment(index - 1, false);
            studio.save_editor_now();
        }

        let can_move_right = selected.is_some_and(|index| {
            studio
                .project
                .as_ref()
                .is_some_and(|project| index + 1 < project.segments.len())
        });
        let move_right = ui
            .add_enabled_ui(can_move_right, |ui| {
                theme::icon_button_sized(
                    ui,
                    icons::ARROW_RIGHT,
                    "Move selected clip later",
                    theme::H_SM,
                    false,
                )
            })
            .inner;
        if move_right
            .on_disabled_hover_text("The selected clip is already last")
            .clicked()
            && let Some(index) = selected
            && let Some(project) = &mut studio.project
            && project.reorder(index, index + 1).is_ok()
        {
            studio.select_timeline_segment(index + 1, false);
            studio.save_editor_now();
        }

        if theme::button_sized(
            ui,
            theme::Kind::Ghost,
            Some(icons::PLUS),
            "Add clip",
            theme::H_SM,
            false,
        )
        .on_hover_text("Add recordings from the library or another video to this edit")
        .clicked()
        {
            studio.open_recording_picker();
        }

        if let Some(index) = selected
            && let Some(speed) = studio
                .project
                .as_ref()
                .and_then(|project| project.segments.get(index))
                .map(|segment| segment.speed)
        {
            egui::ComboBox::from_id_salt("clip-speed-actions")
                .selected_text(
                    RichText::new(format!("Speed {}", format_speed(speed)))
                        .font(theme::body())
                        .color(theme::TEXT),
                )
                .width(88.0)
                .show_ui(ui, |ui| {
                    for preset in SPEED_PRESETS {
                        let is_current = (speed - preset).abs() < 1e-6;
                        if theme::menu_item(
                            ui,
                            is_current.then_some(icons::CHECK),
                            &format_speed(preset),
                            None,
                        )
                        .clicked()
                            && !is_current
                            && let Err(error) = studio.apply_segment_speed(index, preset)
                        {
                            studio.set_error(error);
                        }
                    }
                })
                .response
                .on_hover_text("Playback speed for the selected clip (not the preview speed)");
        }

        let gap_count = studio.project.as_ref().map_or(0, |project| {
            project
                .segments
                .iter()
                .filter(|segment| segment.gap_before_ms > 0)
                .count()
        });
        if gap_count > 0 {
            ui.label(theme::small_text(if gap_count == 1 {
                "1 gap".to_owned()
            } else {
                format!("{gap_count} gaps")
            }));
            if theme::button_sized(
                ui,
                theme::Kind::Ghost,
                Some(icons::BROOM),
                "Remove gaps",
                theme::H_SM,
                false,
            )
            .on_hover_text(
                "Close every empty interval and pull the clips together (one undo step). Trimming with Alt held ripples instead.",
            )
            .clicked()
            {
                if let Some(project) = studio.project.as_mut() {
                    project.remove_gaps();
                }
                studio.save_editor_now();
                studio.set_playhead(studio.playhead_ms);
            }
        }

        let snap = theme::button_sized(
            ui,
            theme::Kind::Ghost,
            Some(icons::MAGNET),
            "Snap",
            theme::H_SM,
            studio.timeline_snap,
        )
        .on_hover_text("Snap the playhead and trims to section boundaries (Shift bypasses)");
        if snap.clicked() {
            studio.timeline_snap = !studio.timeline_snap;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let options = ui
                .scope(|ui| {
                    ui.spacing_mut().button_padding = Vec2::new(6.0, 4.0);
                    let widgets = &mut ui.style_mut().visuals.widgets;
                    widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
                    widgets.hovered.weak_bg_fill = theme::CONTROL_HOVER;
                    widgets.active.weak_bg_fill = theme::CONTROL_ACTIVE;
                    ui.menu_button(theme::icon(icons::DOTS_THREE, 16.0), |ui| {
                        let compact = super::timeline::timeline_compact_tracks(ui.ctx());
                        if theme::menu_item(
                            ui,
                            Some(if compact { icons::CHECK } else { icons::GRID_FOUR }),
                            "Compact track heights",
                            None,
                        )
                        .on_hover_text("Shrink the effect and audio lanes to fit more tracks")
                        .clicked()
                        {
                            super::timeline::set_timeline_compact_tracks(ui.ctx(), !compact);
                            ui.close();
                        }
                        ui.separator();
                        if theme::menu_item(
                            ui,
                            Some(icons::ARROW_COUNTER_CLOCKWISE),
                            "Reset track heights",
                            None,
                        )
                        .on_hover_text("Return every resized track to its default height")
                        .clicked()
                        {
                            super::timeline::reset_track_heights(studio, ui.ctx());
                            ui.close();
                        }
                    })
                })
                .inner;
            options.response.on_hover_text("Timeline options");

            if theme::button_sized(ui, theme::Kind::Ghost, None, "Fit", theme::H_SM, false)
                .on_hover_text("Show the entire edit in the timeline")
                .clicked()
            {
                super::timeline::fit_timeline_view(studio, ui);
            }

            let min = super::timeline::TIMELINE_MIN_ZOOM;
            let max = super::timeline::TIMELINE_MAX_ZOOM;
            if theme::icon_button_sized(
                ui,
                icons::MAGNIFYING_GLASS_PLUS,
                "Zoom in",
                theme::H_SM,
                false,
            )
            .clicked()
            {
                studio.timeline_zoom = (studio.timeline_zoom * 1.4).clamp(min, max);
            }

            let mut zoom_log = studio.timeline_zoom.clamp(min, max).ln();
            if theme::slider(ui, &mut zoom_log, min.ln()..=max.ln(), 110.0)
                .on_hover_text("Zoom around the playhead (Ctrl+wheel zooms around the pointer)")
                .changed()
            {
                studio.timeline_zoom = zoom_log.exp().clamp(min, max);
            }

            if theme::icon_button_sized(
                ui,
                icons::MAGNIFYING_GLASS_MINUS,
                "Zoom out",
                theme::H_SM,
                false,
            )
            .clicked()
            {
                studio.timeline_zoom = (studio.timeline_zoom / 1.4).clamp(min, max);
            }
        });
        });
    });
}
