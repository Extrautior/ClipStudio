use super::*;
use noisetoggle_clip_studio::project::{
    MAX_CLIP_SPEED, MIN_CLIP_SPEED, SPEED_PRESETS, format_speed,
};
use noisetoggle_clip_studio::selection::TimelineItem;

const INSPECTOR_OPEN_ID: &str = "clip-studio-editor-inspector-open";
const INSPECTOR_VIEW_ID: &str = "clip-studio-editor-inspector-view";
const EXPORT_VIEW: u8 = 6;
const TIMELINE_MIN_HEIGHT: f32 = 190.0;
const TIMELINE_MIN_PREVIEW_HEIGHT: f32 = 190.0;
/// Width/height of one tool in the left rail.
const TOOL_BUTTON_W: f32 = 60.0;
const TOOL_BUTTON_H: f32 = 56.0;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(super) enum EditorTool {
    #[default]
    QuickTrim,
    Audio,
    Text,
    Blur,
    Crop,
    Speed,
}

impl EditorTool {
    const ALL: [Self; 6] = [
        Self::QuickTrim,
        Self::Audio,
        Self::Text,
        Self::Blur,
        Self::Crop,
        Self::Speed,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::QuickTrim => "Trim",
            Self::Audio => "Audio",
            Self::Text => "Text",
            Self::Blur => "Blur",
            Self::Crop => "Crop",
            Self::Speed => "Speed",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::QuickTrim => icons::SCISSORS,
            Self::Audio => icons::WAVEFORM,
            Self::Text => icons::TEXT_T,
            Self::Blur => icons::DROP,
            Self::Crop => icons::CROP,
            Self::Speed => icons::GAUGE,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::QuickTrim => "Trim the selected clip and adjust basic listening",
            Self::Audio => "Track mix, pan, fades and master gain",
            Self::Text => "Timed captions and callouts",
            Self::Blur => "Privacy regions",
            Self::Crop => "Frame, color and fades",
            Self::Speed => "Playback speed for the selected clip",
        }
    }

    fn value(self) -> u8 {
        match self {
            Self::QuickTrim => 0,
            Self::Audio => 1,
            Self::Text => 2,
            Self::Blur => 3,
            Self::Crop => 4,
            Self::Speed => 5,
        }
    }

    fn from_value(value: u8) -> Self {
        match value {
            1 => Self::Audio,
            2 => Self::Text,
            3 => Self::Blur,
            4 => Self::Crop,
            5 => Self::Speed,
            _ => Self::QuickTrim,
        }
    }

    fn needs_segment(self) -> bool {
        matches!(
            self,
            Self::QuickTrim | Self::Audio | Self::Crop | Self::Speed
        )
    }
}

#[derive(Clone, Copy)]
enum TrimBoundary {
    Start,
    End,
}

pub(super) fn editor(studio: &mut Studio, context: &egui::Context) {
    if studio.project.is_none() {
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::same(theme::S3 as i8)),
            )
            .show(context, |ui| {
                if theme::empty_state(
                    ui,
                    icons::FILM_STRIP,
                    "No recording open",
                    "Pick a recording in the Library to start editing.",
                    Some("Open Library"),
                ) {
                    studio.tab = Tab::Library;
                }
            });
        return;
    }

    super::crop::sync_tool(studio, context);
    editor_header(studio, context);

    let available = context.available_rect();
    let (timeline_min, timeline_max) = timeline_panel_bounds(available.height());
    let timeline_default = studio.preferences.timeline_panel_height.map_or_else(
        || (available.height() * 0.31).clamp(190.0, 248.0),
        |height| height.clamp(timeline_min, timeline_max),
    );
    let timeline_panel_id = egui::Id::new("editor-timeline");
    let timeline_panel = egui::TopBottomPanel::bottom(timeline_panel_id)
        .resizable(true)
        .min_height(timeline_min)
        .max_height(timeline_max)
        .default_height(timeline_default)
        .frame(
            Frame::new()
                .fill(PANEL)
                .inner_margin(Margin::symmetric(12, 8)),
        )
        .show(context, |ui| {
            timeline_actions(studio, ui);
            ui.add_space(3.0);
            timeline(studio, ui);
        });
    let resize_response = context.read_response(timeline_panel_id.with("__resize"));
    if resize_response.is_some_and(|response| response.drag_stopped()) {
        studio.remember_timeline_height(timeline_panel.response.rect.height());
    }

    if inspector_open(context) {
        let width = context.content_rect().width();
        let inspector_width = if width < 1_020.0 {
            264.0
        } else {
            theme::INSPECTOR_W
        };
        egui::SidePanel::right("editor-inspector")
            .exact_width(inspector_width)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::same(theme::S4 as i8)),
            )
            .show(context, |ui| inspector(studio, ui));
    }

    egui::SidePanel::left("editor-tool-rail")
        .exact_width(theme::TOOL_RAIL_W)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(PANEL)
                .inner_margin(Margin::symmetric(theme::S1 as i8, theme::S2 as i8)),
        )
        .show(context, |ui| {
            ui.spacing_mut().item_spacing.y = theme::S1;
            for tool in EditorTool::ALL {
                tool_rail_button(ui, tool);
            }
        });

    // A timeline scrub can change the playhead after this frame's first sync.
    // Pin crop preview geometry to the selected segment before sizing it.
    super::crop::sync_tool(studio, context);
    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::same(theme::S3 as i8)),
        )
        .show(context, |ui| {
            let preview_height = (ui.available_height() - 46.0).max(120.0);
            preview(studio, ui, preview_height);
            ui.add_space(theme::S1);
            playback_bar(studio, ui);
        });
}

pub(super) fn select_editor_tool(ui: &mut egui::Ui, tool: EditorTool) {
    set_view(ui, tool.value());
    set_inspector_open(ui, true);
}

pub(super) fn select_editor_tool_at(context: &egui::Context, tool: EditorTool) {
    context.data_mut(|data| {
        data.insert_persisted(egui::Id::new(INSPECTOR_VIEW_ID), tool.value());
        data.insert_persisted(egui::Id::new(INSPECTOR_OPEN_ID), true);
    });
}

fn tool_rail_button(ui: &mut egui::Ui, tool: EditorTool) {
    let active = inspector_open(ui.ctx()) && current_view(ui) == tool.value();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(TOOL_BUTTON_W, TOOL_BUTTON_H), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if active {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
        }
        let color = if active {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        theme::paint_icon(
            ui.painter(),
            egui::pos2(rect.center().x, rect.top() + 19.0),
            tool.icon(),
            20.0,
            color,
        );
        ui.painter().text(
            egui::pos2(rect.center().x, rect.bottom() - 14.0),
            Align2::CENTER_CENTER,
            tool.label(),
            theme::small(),
            color,
        );
        theme::focus_ring(ui, &response);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, tool.label())
    });
    let response = response.on_hover_text(tool.description());
    if response.clicked() {
        if active {
            set_inspector_open(ui, false);
        } else {
            select_editor_tool(ui, tool);
            if tool == EditorTool::Audio {
                super::timeline::show_audio_lanes(ui.ctx());
            }
        }
    }
}

fn editor_header(studio: &mut Studio, context: &egui::Context) {
    let (title, original_duration) = studio.editor_clip().map_or_else(
        || ("Untitled edit".to_owned(), 0),
        |clip| (clip.title.clone(), clip.duration_ms),
    );
    let edited_duration = studio
        .project
        .as_ref()
        .map_or(0, |project| project.duration_ms());

    egui::TopBottomPanel::top("editor-toolbar")
        .exact_height(48.0)
        .frame(
            Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(theme::S3 as i8, theme::S1 as i8)),
        )
        .show(context, |ui| {
            ui.spacing_mut().item_spacing.x = theme::S2;
            ui.horizontal_centered(|ui| {
                if theme::button_with(ui, theme::Kind::Ghost, Some(icons::ARROW_LEFT), "Library")
                    .on_hover_text("Return to the recording library")
                    .clicked()
                {
                    studio.tab = Tab::Library;
                }

                let meta = format!(
                    "Edited {} · Original {}",
                    format_duration(edited_duration),
                    format_duration(original_duration)
                );
                let title_width = (ui.available_width() - 400.0).clamp(120.0, 360.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.set_max_width(title_width);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title)
                                .font(theme::semibold(theme::SIZE_BODY))
                                .color(TEXT),
                        )
                        .truncate(),
                    );
                    ui.add(egui::Label::new(theme::small_text(meta)).truncate())
                        .on_hover_text(format!(
                            "The edit runs {}. The original recording is {}.",
                            format_duration(edited_duration),
                            format_duration(original_duration)
                        ));
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = theme::S2;
                    if theme::button_with(
                        ui,
                        theme::Kind::Primary,
                        Some(icons::EXPORT),
                        "Export & Share",
                    )
                    .on_hover_text("Render the current edit and choose where to share it")
                    .clicked()
                    {
                        studio.request_share();
                    }
                    editor_options_menu(studio, ui);
                    if theme::button_with(
                        ui,
                        theme::Kind::Secondary,
                        Some(icons::FLOPPY_DISK),
                        "Save",
                    )
                    .on_hover_text("Save the editing draft")
                    .clicked()
                    {
                        match studio.save_project() {
                            Ok(()) => studio.set_success("Editing draft saved".to_owned()),
                            Err(error) => studio.set_error(error),
                        }
                    }

                    let can_redo = studio
                        .project
                        .as_ref()
                        .is_some_and(|project| project.can_redo());
                    let can_undo = studio
                        .project
                        .as_ref()
                        .is_some_and(|project| project.can_undo());
                    let crop_draft = super::crop::has_draft(ui.ctx());
                    let can_redo = if crop_draft {
                        super::crop::can_redo(ui.ctx())
                    } else {
                        can_redo
                    };
                    let can_undo = if crop_draft {
                        super::crop::can_undo(ui.ctx())
                    } else {
                        can_undo
                    };
                    let redo = ui
                        .add_enabled_ui(can_redo, |ui| {
                            theme::icon_button_sized(
                                ui,
                                icons::ARROW_U_UP_RIGHT,
                                "Redo (Ctrl+Y or Ctrl+Shift+Z)",
                                theme::H,
                                false,
                            )
                        })
                        .inner;
                    if redo.clicked() {
                        if crop_draft {
                            super::crop::change_history(studio, ui, true);
                        } else {
                            studio.change_history(true);
                        }
                    }
                    let undo = ui
                        .add_enabled_ui(can_undo, |ui| {
                            theme::icon_button_sized(
                                ui,
                                icons::ARROW_U_UP_LEFT,
                                "Undo (Ctrl+Z)",
                                theme::H,
                                false,
                            )
                        })
                        .inner;
                    if undo.clicked() {
                        if crop_draft {
                            super::crop::change_history(studio, ui, false);
                        } else {
                            studio.change_history(false);
                        }
                    }
                });
            });
        });
}

fn editor_options_menu(studio: &mut Studio, ui: &mut egui::Ui) {
    let trigger = theme::icon_button(ui, icons::DOTS_THREE, "More actions");
    egui::Popup::menu(&trigger).width(232.0).show(|ui| {
        ui.set_min_width(212.0);
        if theme::menu_item(ui, Some(icons::SLIDERS_HORIZONTAL), "Output settings", None).clicked()
        {
            set_view(ui, EXPORT_VIEW);
            set_inspector_open(ui, true);
        }
        if theme::menu_item(ui, Some(icons::SCISSORS), "Trim", None).clicked() {
            select_editor_tool(ui, EditorTool::QuickTrim);
        }
        if theme::menu_item(ui, Some(icons::PLUS), "Add another recording…", None).clicked() {
            studio.open_recording_picker();
        }
        ui.separator();
        if theme::menu_item(
            ui,
            Some(icons::ARROW_COUNTER_CLOCKWISE),
            "Start new edit",
            None,
        )
        .on_hover_text("Restore the complete original recording and clear this edit")
        .clicked()
        {
            studio.confirm_start_new_edit = true;
        }
        ui.separator();
        if inspector_open(ui.ctx())
            && theme::menu_item(ui, Some(icons::SIDEBAR_SIMPLE), "Close inspector", None).clicked()
        {
            set_inspector_open(ui, false);
        }
    });
}

fn inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    // An independent audio clip is not a segment, so it gets its own page
    // instead of the effect tools' segment-driven inspectors.
    if let Some(TimelineItem::AudioClip { id }) = studio.timeline_selection.primary() {
        if theme::inspector_header(ui, icons::WAVEFORM, "Audio clip") {
            set_inspector_open(ui, false);
        }
        theme::divider(ui);
        ui.add_space(theme::S2);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                super::timeline_audio_clips::audio_clip_inspector(ui, studio, id);
            });
        return;
    }
    let view = current_view(ui);
    let tool = EditorTool::from_value(view);
    let export = view == EXPORT_VIEW;
    let title = if export {
        "Output settings"
    } else {
        tool.label()
    };
    let glyph = if export {
        icons::SLIDERS_HORIZONTAL
    } else {
        tool.icon()
    };
    let selected = studio.selected_segment;
    let segment_count = studio
        .project
        .as_ref()
        .map_or(0, |project| project.segments.len());

    if theme::inspector_header(ui, glyph, title) {
        set_inspector_open(ui, false);
    }
    if !export
        && let Some(index) = selected
        && index < segment_count
    {
        ui.label(theme::small_text(format!(
            "Clip {} of {}",
            index + 1,
            segment_count
        )));
        ui.add_space(2.0);
    }
    theme::divider(ui);
    ui.add_space(theme::S2);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if !export && tool.needs_segment() && selected.is_none() {
                selection_prompt(studio, ui, tool);
                return;
            }
            match view {
                0 => quick_trim_inspector(studio, ui),
                1 => audio_inspector(studio, ui),
                2 => {
                    if studio.selected_overlay.is_some() {
                        text_inspector(studio, ui);
                        let _ = theme::disclosure(
                            ui,
                            "add-caption",
                            "Add another caption",
                            false,
                            |ui| add_text_controls(studio, ui),
                        );
                    } else {
                        add_text_controls(studio, ui);
                        text_inspector(studio, ui);
                    }
                }
                3 => {
                    add_blur_controls(studio, ui);
                    theme::divider(ui);
                    blur_inspector(studio, ui);
                }
                4 => super::crop::crop_inspector(studio, ui),
                5 => speed_inspector(studio, ui),
                _ => export_inspector(studio, ui),
            }
        });
}

pub(super) fn timeline_panel_bounds(available_height: f32) -> (f32, f32) {
    let maximum = (available_height - TIMELINE_MIN_PREVIEW_HEIGHT).max(TIMELINE_MIN_HEIGHT);
    (TIMELINE_MIN_HEIGHT, maximum)
}

fn selection_prompt(studio: &mut Studio, ui: &mut egui::Ui, tool: EditorTool) {
    theme::section_title(ui, "Choose a clip");
    ui.label(theme::small_text(format!(
        "{} works on the timeline selection.",
        tool.label()
    )))
    .on_hover_text(
        "Pick a clip so its inspector and timeline controls stay together, or click a clip in the timeline.",
    );
    ui.add_space(theme::S3);
    let target = studio
        .project
        .as_ref()
        .and_then(|project| {
            project
                .timeline_position(studio.playhead_ms)
                .map(|position| position.segment_index)
        })
        .or_else(|| {
            studio
                .project
                .as_ref()
                .filter(|project| !project.segments.is_empty())
                .map(|_| 0)
        });
    let label = studio
        .project
        .as_ref()
        .and_then(|project| {
            project
                .timeline_position(studio.playhead_ms)
                .map(|_| "Select clip at playhead")
        })
        .unwrap_or("Select first clip");
    if ui
        .add_enabled_ui(target.is_some(), |ui| theme::secondary_button(ui, label))
        .inner
        .on_hover_text("Keep this inspector open while selection follows the timeline")
        .clicked()
        && let Some(index) = target
    {
        studio.select_timeline_segment(index, false);
    }
}

fn quick_trim_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(index) = studio.selected_segment else {
        return;
    };
    let Some((segment, span, same_source_sections)) = studio.project.as_ref().and_then(|project| {
        let segment = project.segments.get(index)?.clone();
        let map = project.timeline_map();
        let span = map
            .spans
            .into_iter()
            .find(|span| span.segment_index == index)?;
        let same_source_sections = project
            .segments
            .iter()
            .filter(|section| same_source_path(&section.path, &segment.path))
            .count();
        Some((segment, span, same_source_sections))
    }) else {
        return;
    };
    let playhead = studio.playhead_ms;
    let in_clip = (span.timeline_start_ms..=span.timeline_end_ms).contains(&playhead);
    let source_at_playhead = in_clip.then(|| span.timeline_to_source(playhead));
    let can_trim_in = source_at_playhead.is_some_and(|source| source > segment.start_ms);
    let can_trim_out = source_at_playhead.is_some_and(|source| source < segment.end_ms);

    theme::section_title(ui, "Clip");

    let maximum = segment.source_duration_ms.max(segment.end_ms).max(1);
    let mut start = segment.start_ms;
    let mut end = segment.end_ms;
    let changed = timecode_range_editor(ui, &mut start, &mut end, maximum, "clip-range");
    if changed && let Some(project) = studio.project.as_mut() {
        let result = project.edit_segment(index, |segment| {
            segment.start_ms = start;
            segment.end_ms = end;
            Ok(())
        });
        match result {
            Ok(()) => studio.save_editor_now(),
            Err(error) => studio.set_error(error),
        }
    }

    ui.add_space(theme::S2);
    ui.horizontal(|ui| {
        let trim_in = ui
            .add_enabled_ui(can_trim_in, |ui| {
                theme::button_with(ui, theme::Kind::Secondary, None, "Trim in here")
            })
            .inner
            .on_hover_text("Move this clip's start to the edited playhead");
        if trim_in.clicked() {
            trim_at_playhead(studio, TrimBoundary::Start);
        }
        let trim_out = ui
            .add_enabled_ui(can_trim_out, |ui| {
                theme::button_with(ui, theme::Kind::Secondary, None, "Trim out here")
            })
            .inner
            .on_hover_text("Move this clip's end to the edited playhead");
        if trim_out.clicked() {
            trim_at_playhead(studio, TrimBoundary::End);
        }
    });
    ui.label(theme::small_text(if in_clip {
        "Move the playhead, then trim an edge."
    } else {
        "Move the playhead inside this clip to trim an edge."
    }));

    ui.add_space(theme::S3);
    if segment.audio_tracks.is_empty() {
        ui.label(theme::small_text("This source has no audio tracks."));
    } else {
        let mut clip_muted = segment.audio_tracks.iter().all(|track| track.muted);
        let switch = theme::switch_row(ui, "Mute clip audio", None, &mut clip_muted);
        if switch.changed() {
            set_clip_audio_muted(studio, index, clip_muted);
        }
    }

    ui.add_space(theme::S2);
    let can_reset =
        segment.source_duration_ms > 0 && (start != 0 || end != segment.source_duration_ms);
    if same_source_sections == 1 {
        let reset = ui
            .add_enabled_ui(can_reset, |ui| {
                theme::button_with(
                    ui,
                    theme::Kind::Ghost,
                    Some(icons::ARROW_COUNTER_CLOCKWISE),
                    "Reset trim",
                )
            })
            .inner
            .on_hover_text("Restore the full source range for this unsplit clip");
        if reset.clicked() {
            reset_selected_trim(studio);
        }
    } else if can_reset {
        ui.label(theme::small_text(
            "Reset is unavailable while this recording has multiple timeline sections.",
        ));
    }

    ui.add_space(theme::S2);
    let _ = theme::disclosure(ui, "trim-advanced", "Advanced timecode", false, |ui| {
        trim_inspector(studio, ui)
    });
}

fn speed_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(index) = studio.selected_segment else {
        return;
    };
    let Some(speed) = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .map(|segment| segment.speed)
    else {
        return;
    };
    theme::section_title(ui, "Clip speed");
    ui.label(theme::small_text(
        "Changes the clip's length. Preview speed only affects playback.",
    ))
    .on_hover_text("Captions and blur follow the clip content, not the wall clock.");
    ui.add_space(theme::S2);
    clip_speed_controls(studio, ui, index, speed);
}

fn clip_speed_controls(studio: &mut Studio, ui: &mut egui::Ui, index: usize, speed: f64) {
    let mut requested = None;
    ui.horizontal_wrapped(|ui| {
        for preset in SPEED_PRESETS {
            let selected = (speed - preset).abs() < 1e-6;
            let label = format_speed(preset);
            let response = theme::button_sized(
                ui,
                theme::Kind::Secondary,
                None,
                &label,
                theme::H_SM,
                selected,
            );
            let response = if selected {
                response.on_hover_text("Current clip speed")
            } else {
                response.on_hover_text(format!("Play this clip at {label}"))
            };
            if response.clicked() && !selected {
                requested = Some(preset);
            }
        }
    });
    ui.add_space(theme::S2);
    ui.horizontal(|ui| {
        ui.label(theme::small_text("Custom"));
        let mut custom = speed as f32;
        let width = (ui.available_width() - 52.0).max(80.0);
        let response = theme::slider(
            ui,
            &mut custom,
            MIN_CLIP_SPEED as f32..=MAX_CLIP_SPEED as f32,
            width,
        );
        ui.label(theme::small_text(format_speed(custom as f64)));
        // Presets cover the common cases; this slider only commits on release
        // so a drag does not remap text/blur through dozens of intermediate
        // speeds. Keyboard changes (not dragged) apply immediately.
        if response.drag_stopped() || (response.changed() && !response.dragged()) {
            requested = Some(custom as f64);
        }
    });
    if let Some(speed) = requested
        && let Err(error) = studio.apply_segment_speed(index, speed)
    {
        studio.set_error(error);
    }
}

fn trim_at_playhead(studio: &mut Studio, boundary: TrimBoundary) {
    let Some(index) = studio.selected_segment else {
        return;
    };
    let Some((span, segment)) = studio.project.as_ref().and_then(|project| {
        let map = project.timeline_map();
        let span = map
            .spans
            .into_iter()
            .find(|span| span.segment_index == index)?;
        let segment = project.segments.get(index)?.clone();
        Some((span, segment))
    }) else {
        return;
    };
    if !(span.timeline_start_ms..=span.timeline_end_ms).contains(&studio.playhead_ms) {
        studio.set_status("Move the playhead inside the selected clip first.".to_owned());
        return;
    }
    let source_ms = span.timeline_to_source(studio.playhead_ms);
    let (start_ms, end_ms, status) = match boundary {
        TrimBoundary::Start if source_ms > segment.start_ms => (
            source_ms,
            segment.end_ms,
            format!(
                "Trimmed clip start to edited {}",
                preview_time(span.timeline_start_ms)
            ),
        ),
        TrimBoundary::End if source_ms < segment.end_ms => (
            segment.start_ms,
            source_ms,
            format!(
                "Trimmed clip end to edited {}",
                preview_time(span.source_to_timeline(source_ms))
            ),
        ),
        _ => {
            studio.set_status("The playhead already matches that trim edge.".to_owned());
            return;
        }
    };
    // Ordinary trimming keeps neighbouring clips in place and leaves a gap.
    let result = studio
        .project
        .as_mut()
        .map(|project| project.trim_segment(index, start_ms, end_ms, false));
    match result {
        Some(Ok(())) => {
            let playhead = studio
                .project
                .as_ref()
                .and_then(|project| {
                    project
                        .timeline_map()
                        .spans
                        .into_iter()
                        .find(|span| span.segment_index == index)
                })
                .map(|span| match boundary {
                    TrimBoundary::Start => span.timeline_start_ms,
                    TrimBoundary::End => span.timeline_end_ms.saturating_sub(1),
                });
            if let Some(playhead) = playhead {
                studio.set_playhead(playhead);
            }
            studio.save_editor_now();
            studio.set_status(status);
        }
        Some(Err(error)) => studio.set_error(error),
        None => {}
    }
}

fn reset_selected_trim(studio: &mut Studio) {
    let Some(index) = studio.selected_segment else {
        return;
    };
    let same_source_sections = studio
        .project
        .as_ref()
        .and_then(|project| {
            let segment = project.segments.get(index)?;
            Some(
                project
                    .segments
                    .iter()
                    .filter(|section| same_source_path(&section.path, &segment.path))
                    .count(),
            )
        })
        .unwrap_or_default();
    if same_source_sections > 1 {
        studio.status =
            "Reset trim is unavailable while this recording has multiple timeline sections."
                .to_owned();
        return;
    }
    let source_end = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .map(|segment| segment.source_duration_ms)
        .filter(|duration| *duration > 0);
    let Some(source_end) = source_end else {
        studio.set_error("The full source range is unavailable for this clip.");
        return;
    };
    let result = studio
        .project
        .as_mut()
        .map(|project| project.trim_segment(index, 0, source_end, false));
    match result {
        Some(Ok(())) => {
            let playhead = studio
                .project
                .as_ref()
                .and_then(|project| {
                    project
                        .timeline_map()
                        .spans
                        .into_iter()
                        .find(|span| span.segment_index == index)
                })
                .map(|span| span.timeline_start_ms);
            if let Some(playhead) = playhead {
                studio.set_playhead(playhead);
            }
            studio.save_editor_now();
            studio.set_success("Restored the clip's full source range".to_owned());
        }
        Some(Err(error)) => studio.set_error(error),
        None => {}
    }
}

fn set_clip_audio_muted(studio: &mut Studio, index: usize, muted: bool) {
    let result = studio.project.as_mut().map(|project| {
        project.edit_segment(index, |segment| {
            for track in &mut segment.audio_tracks {
                track.muted = muted;
            }
            Ok(())
        })
    });
    match result {
        Some(Ok(())) => {
            studio.save_editor_now();
            studio.refresh_live_audio();
            studio.set_status(if muted {
                "Clip audio muted".to_owned()
            } else {
                "Clip audio restored to the mix".to_owned()
            });
        }
        Some(Err(error)) => studio.set_error(error),
        None => {}
    }
}

fn same_source_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    left.to_string_lossy()
        .replace('/', "\\")
        .eq_ignore_ascii_case(&right.to_string_lossy().replace('/', "\\"))
}

fn add_text_controls(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Add text");
    ui.add(
        egui::TextEdit::singleline(&mut studio.new_overlay_text)
            .hint_text("Caption or callout")
            .desired_width(ui.available_width()),
    );
    let can_add_text = !studio.new_overlay_text.trim().is_empty();
    if ui
        .add_enabled_ui(can_add_text, |ui| {
            theme::button_with(
                ui,
                theme::Kind::Secondary,
                Some(icons::PLUS),
                "Add text overlay",
            )
        })
        .inner
        .clicked()
    {
        studio.add_text_overlay();
    }
}

fn add_blur_controls(_studio: &mut Studio, ui: &mut egui::Ui) {
    if theme::button_with(
        ui,
        theme::Kind::Secondary,
        Some(icons::PENCIL_SIMPLE),
        "Draw on video",
    )
    .on_hover_text("Drag over the preview to create a privacy region")
    .clicked()
    {
        arm_blur_drawing(ui);
    }
    if ui.data(|data| {
        data.get_temp::<bool>(egui::Id::new(PREVIEW_DRAW_ID))
            .unwrap_or(false)
    }) {
        ui.label(theme::small_text(
            "Drag over the area to blur. Esc cancels.",
        ));
    }
}

fn current_view(ui: &egui::Ui) -> u8 {
    ui.ctx()
        .data_mut(|data| data.get_persisted::<u8>(egui::Id::new(INSPECTOR_VIEW_ID)))
        .unwrap_or_else(|| EditorTool::QuickTrim.value())
}

pub(super) fn active_editor_tool(ui: &egui::Ui) -> Option<EditorTool> {
    active_editor_tool_at(ui.ctx())
}

pub(super) fn active_editor_tool_at(context: &egui::Context) -> Option<EditorTool> {
    let view = context
        .data_mut(|data| data.get_persisted::<u8>(egui::Id::new(INSPECTOR_VIEW_ID)))
        .unwrap_or_else(|| EditorTool::QuickTrim.value());
    (inspector_open(context) && view != EXPORT_VIEW).then(|| EditorTool::from_value(view))
}

fn set_view(ui: &egui::Ui, view: u8) {
    ui.ctx().data_mut(|data| {
        data.insert_persisted(egui::Id::new(INSPECTOR_VIEW_ID), view);
    });
}

pub(super) fn inspector_open(context: &egui::Context) -> bool {
    context
        .data_mut(|data| data.get_persisted::<bool>(egui::Id::new(INSPECTOR_OPEN_ID)))
        .unwrap_or(true)
}

pub(super) fn set_inspector_open_at(context: &egui::Context, open: bool) {
    context.data_mut(|data| {
        data.insert_persisted(egui::Id::new(INSPECTOR_OPEN_ID), open);
    });
}

fn set_inspector_open(ui: &egui::Ui, open: bool) {
    set_inspector_open_at(ui.ctx(), open);
}

#[cfg(test)]
mod tests {
    use super::timeline_panel_bounds;

    #[test]
    fn timeline_panel_height_is_bounded_and_keeps_preview_room() {
        assert_eq!(timeline_panel_bounds(300.0), (190.0, 190.0));
        assert_eq!(timeline_panel_bounds(900.0), (190.0, 710.0));
    }
}
