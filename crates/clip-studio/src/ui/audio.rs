use super::icons;
use super::theme;
use super::*;
use noisetoggle_clip_studio::project::{
    AudioMode, AudioRemovalScope, AudioTrackSettings, combined_audio_track_id, resolve_audio_mode,
    switch_to_individual_for_stem_control,
};
use noisetoggle_clip_studio::selection::TimelineItem;

/// Contextual audio inspector for the selected timeline segment.
///
/// Source names remain metadata-driven. The panel edits the existing project
/// mix and uses the existing transient preview-solo state for audition.
pub(super) fn audio_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    // The inspector follows the actual timeline selection: an embedded-audio
    // primary both picks its clip and focuses that stem's row.
    let primary_embedded = match studio.timeline_selection.primary() {
        Some(TimelineItem::EmbeddedAudio { segment, track_id }) => Some((segment, track_id)),
        _ => None,
    };
    let Some(index) = primary_embedded
        .map(|(segment, _)| segment)
        .or(studio.selected_segment)
    else {
        return;
    };
    let focused_track = primary_embedded
        .filter(|(segment, _)| *segment == index)
        .map(|(_, track_id)| track_id);
    let Some((
        mut tracks,
        source_fade_in,
        source_fade_out,
        timeline_duration,
        clip_label,
        audio_mode_field,
        segment_path,
    )) = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .map(|segment| {
            let clip_label = segment
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map_or_else(|| format!("Clip {}", index + 1), str::to_owned);
            (
                segment.audio_tracks.clone(),
                segment.audio_fade_in_ms,
                segment.audio_fade_out_ms,
                segment.timeline_duration_ms(),
                clip_label,
                segment.audio_mode,
                segment.path.clone(),
            )
        })
    else {
        return;
    };
    if studio
        .preview_solo
        .is_some_and(|solo| !preview_solo_matches(solo, index, &tracks))
    {
        studio.audition_audio_track(None);
    }
    let (mut master_gain, mut master_muted) = studio
        .project
        .as_ref()
        .map(|project| (project.master_gain, project.master_muted))
        .unwrap_or((1.0, false));

    let mut mix_changed = false;
    let mut mode_changed = false;
    // Which component track the user just touched, and whether that stem should
    // be included. Recorded per control so the clip can switch to Individual.
    let mut stem_control: Option<(u32, bool)> = None;
    // Model operations run after the ordinary mix write-back, so a save can
    // never put a stale `removed` flag back over a restore.
    let mut pending_action: Option<AudioInspectorAction> = None;
    // True = associate/replace the microphone file, false = remove it.
    let mut companion_action: Option<bool> = None;
    // Unlinked clips stay relinkable while exactly aligned with this segment.
    let relinkable_clips: Vec<(u64, String)> = studio
        .project
        .as_ref()
        .map(|project| {
            project
                .audio_clips
                .iter()
                .filter(|clip| {
                    clip.origin
                        .as_ref()
                        .is_some_and(|origin| origin.segment_path == segment_path)
                        && project.can_relink_audio(clip.id)
                })
                .map(|clip| {
                    let name = if clip.name.trim().is_empty() {
                        format!("Audio clip {}", clip.id)
                    } else {
                        clip.name.clone()
                    };
                    (clip.id, name)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut next_preview_solo = studio.preview_solo;
    let combined = combined_audio_track_id(&tracks);
    let mut audio_mode = resolve_audio_mode(audio_mode_field, combined);
    // Persisted explicit choice; stays `None` (import default) until the user
    // or an auto-switch chooses a mode.
    let mut saved_mode = audio_mode_field;
    let all_muted = !tracks.is_empty() && tracks.iter().all(|track| track.muted);

    ui.add_space(theme::S2);
    audio_mode_toggle(
        ui,
        &mut audio_mode,
        combined,
        &mut saved_mode,
        &mut mode_changed,
        &mut tracks,
        &mut mix_changed,
    );

    ui.add_space(theme::S1);
    ui.horizontal(|ui| {
        let playing = playing_line(audio_mode, combined, &tracks);
        let label_width = (ui.available_width() - 88.0).max(80.0);
        let hover = format!(
            "{}\n{}\nPreview solo is monitoring only. Gain, In mix and Mute are saved edits.",
            audio_mode_summary(audio_mode, combined, &tracks),
            audio_mode_hint(audio_mode, combined),
        );
        theme::sized_label(
            ui,
            [label_width, 18.0],
            egui::Label::new(
                RichText::new(playing)
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            )
            .truncate(),
        )
        .on_hover_text(hover);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_enabled_ui(!tracks.is_empty(), |ui| {
                let label = if all_muted { "Unmute all" } else { "Mute all" };
                if theme::ghost_button(ui, label)
                    .on_hover_text(if tracks.is_empty() {
                        "This clip has no embedded audio sources."
                    } else {
                        "Mute every linked source on the selected clip"
                    })
                    .clicked()
                {
                    let muted = !all_muted;
                    for track in &mut tracks {
                        if track.muted != muted {
                            track.muted = muted;
                            mix_changed = true;
                        }
                    }
                }
            });
        });
    });

    // Which clip these edits belong to, condensed to a single line.
    ui.horizontal(|ui| {
        let width = ui.available_width();
        theme::sized_label(
            ui,
            [width, 18.0],
            egui::Label::new(
                RichText::new(clip_label.clone())
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            )
            .truncate(),
        )
        .on_hover_text(
            "Linked to video: moves and trims with the clip.\nAudio edits apply to the clip selected in the timeline.",
        );
    });

    if let Some(active_preview) = next_preview_solo
        .filter(|(segment, _)| *segment == index)
        .and_then(|(_, track_id)| tracks.iter().find(|track| track.track_id == track_id))
    {
        preview_notice(ui, active_preview, &mut next_preview_solo);
    }

    if tracks.is_empty() {
        ui.add_space(theme::S2);
        ui.label(
            theme::muted_text("This clip has no separate audio sources.").font(theme::small()),
        )
        .on_hover_text(
            "Project output and clip fades still apply. This clip only carries the combined mix.",
        );
    } else {
        theme::section_title(ui, "Sources");
        let mut shown = 0_usize;
        for track in tracks.iter_mut().filter(|track| !track.removed) {
            if shown > 0 {
                ui.add_space(theme::S2);
            }
            shown += 1;
            let focused = focused_track == Some(track.track_id);
            if focused {
                egui::Frame::new()
                    .fill(theme::tint(theme::ACCENT, 14))
                    .corner_radius(egui::CornerRadius::same(theme::R_SM))
                    .inner_margin(egui::Margin::symmetric(4, 3))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        audio_source_controls(
                            ui,
                            index,
                            track,
                            audio_mode,
                            combined,
                            &mut next_preview_solo,
                            &mut mix_changed,
                            &mut stem_control,
                            true,
                        );
                    });
            } else {
                audio_source_controls(
                    ui,
                    index,
                    track,
                    audio_mode,
                    combined,
                    &mut next_preview_solo,
                    &mut mix_changed,
                    &mut stem_control,
                    false,
                );
            }
        }
        if shown == 0 {
            ui.label(
                theme::muted_text("Every source of this clip is removed.").font(theme::small()),
            )
            .on_hover_text(
                "Removed sources are silent in preview and export. Restore one below to hear it again.",
            );
        }
    }

    let removed = removed_sources(&tracks);
    if !removed.is_empty() {
        ui.add_space(theme::S2);
        theme::section_title(ui, "Removed sources");
        ui.label(
            theme::muted_text("Silent in preview and export. Restore to bring a source back.")
                .font(theme::small()),
        );
        for (track_id, name) in &removed {
            ui.add_space(theme::S1);
            let focused = focused_track == Some(*track_id);
            let row = ui.horizontal(|ui| {
                let width = (ui.available_width() - 78.0).max(60.0);
                theme::sized_label(
                    ui,
                    [width, 20.0],
                    egui::Label::new(RichText::new(name.clone()).font(theme::body()).color(
                        if focused {
                            theme::ACCENT
                        } else {
                            theme::TEXT_MUTED
                        },
                    ))
                    .truncate(),
                )
                .on_hover_text(if focused {
                    "Selected in the timeline and removed from this clip"
                } else {
                    "Removed from this clip"
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::ghost_button(ui, "Restore")
                        .on_hover_text("Bring this source back and re-enable it in the mix")
                        .clicked()
                    {
                        pending_action = Some(AudioInspectorAction::RestoreSource(*track_id));
                    }
                    if focused {
                        ui.label(
                            RichText::new("Selected")
                                .font(theme::small())
                                .color(theme::ACCENT),
                        );
                    }
                });
            });
            if focused {
                row.response.scroll_to_me(Some(Align::Center));
            }
        }
        if removed.len() > 1 {
            ui.add_space(theme::S1);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::ghost_button(ui, "Restore all")
                    .on_hover_text("Restore every removed source on this clip")
                    .clicked()
                {
                    pending_action = Some(AudioInspectorAction::RestoreAll);
                }
            });
        }
    }

    companion_file_section(ui, &tracks, &mut companion_action);

    if !relinkable_clips.is_empty() {
        ui.add_space(theme::S2);
        theme::section_title(ui, "Unlinked audio");
        ui.label(
            theme::muted_text(
                "Independent audio clip: it no longer moves or trims with the video.",
            )
            .font(theme::small()),
        );
        for (clip_id, name) in &relinkable_clips {
            ui.add_space(theme::S1);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 78.0).max(60.0);
                theme::sized_label(
                    ui,
                    [width, 20.0],
                    egui::Label::new(
                        RichText::new(name.clone())
                            .font(theme::body())
                            .color(theme::TEXT),
                    )
                    .truncate(),
                )
                .on_hover_text(name.clone());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::ghost_button(ui, "Relink")
                        .on_hover_text(
                            "Linked to video again: the clip goes back inside the video clip and moves and trims with it",
                        )
                        .clicked()
                    {
                        pending_action = Some(AudioInspectorAction::Relink(*clip_id));
                    }
                });
            });
        }
    }

    let mut fade_in = source_fade_in;
    let mut fade_out = source_fade_out;
    let _ = theme::disclosure(ui, "clip-studio-audio-advanced", "Advanced", false, |ui| {
        if !tracks.is_empty() {
            ui.label(theme::small_text("Source details"));
            for track in &mut tracks {
                let label = track_label(track);
                let inactive_combined =
                    audio_mode == AudioMode::Individual && combined == Some(track.track_id);
                ui.add_space(theme::S1);
                ui.label(
                    RichText::new(label.clone())
                        .font(theme::body())
                        .color(theme::TEXT),
                );
                ui.add_enabled_ui(!inactive_combined, |ui| {
                        let response =
                            theme::switch_row(ui, "In mix", None, &mut track.enabled)
                                .on_hover_text(if inactive_combined {
                                    "The combined stream is bypassed in Individual mode"
                                } else {
                                    "Include this source. Touching a stem in Combined mode switches to independent control."
                                });
                        if response.changed() {
                            mix_changed = true;
                            mark_stem_control(
                                &mut stem_control,
                                combined,
                                track.track_id,
                                track.enabled,
                            );
                        }
                    });
                let rename_hint = label.clone();
                theme::field_row(ui, "Name", |ui| {
                    let response = ui.add_sized(
                        [150.0, 24.0],
                        egui::TextEdit::singleline(&mut track.name).hint_text(rename_hint),
                    );
                    mix_changed |= response.changed();
                });
                let mut pan = track.pan as f32;
                ui.horizontal(|ui| {
                    theme::sized_label(
                        ui,
                        [46.0, 20.0],
                        egui::Label::new(theme::small_text("Pan")),
                    );
                    let width = (ui.available_width() - 62.0).max(60.0);
                    let response = ui
                        .add_enabled_ui(!inactive_combined, |ui| {
                            theme::slider(ui, &mut pan, -1.0..=1.0, width)
                        })
                        .inner
                        .on_hover_text(if inactive_combined {
                            "The combined stream is bypassed in Individual mode"
                        } else {
                            "Saved stereo position for this source"
                        });
                    if response.changed() {
                        track.pan = f64::from(pan);
                        mix_changed = true;
                        mark_stem_control(&mut stem_control, combined, track.track_id, true);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(pan_label(f64::from(pan)))
                                .font(theme::small())
                                .color(theme::TEXT_MUTED),
                        );
                    });
                });
            }
            ui.add_space(theme::S2);
        }

        ui.label(theme::small_text("Clip fades"));
        ui.horizontal(|ui| {
            theme::sized_label(
                ui,
                [64.0, 20.0],
                egui::Label::new(theme::small_text("Fade in")),
            );
            mix_changed |= timecode_field(
                ui,
                egui::Id::new("audio-advanced-fade-in"),
                &mut fade_in,
                0,
                timeline_duration.saturating_sub(fade_out),
                "Fade in duration",
            );
        });
        ui.horizontal(|ui| {
            theme::sized_label(
                ui,
                [64.0, 20.0],
                egui::Label::new(theme::small_text("Fade out")),
            );
            mix_changed |= timecode_field(
                ui,
                egui::Id::new("audio-advanced-fade-out"),
                &mut fade_out,
                0,
                timeline_duration.saturating_sub(fade_in),
                "Fade out duration",
            );
        });
        ui.label(theme::small_text(
            "Timed on the edited clip and adjusted with playback speed.",
        ));

        ui.add_space(theme::S2);
        ui.label(theme::small_text("Project output"));
        let mut level_percent = gain_percent(master_gain);
        ui.horizontal(|ui| {
            theme::sized_label(
                ui,
                [46.0, 20.0],
                egui::Label::new(theme::small_text("Level")),
            );
            let width = (ui.available_width() - 46.0).max(60.0);
            let response = ui
                .add_enabled_ui(!master_muted, |ui| {
                    theme::slider(ui, &mut level_percent, 0.0..=200.0, width)
                })
                .inner
                .on_hover_text("Project-wide level for preview and export. 100% is unity.");
            if response.changed() {
                master_gain = gain_from_percent(level_percent);
            }
            ui.label(
                RichText::new(format!("{:.0}%", level_percent))
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            );
        });
        let _ = theme::switch_row(ui, "Mute output", None, &mut master_muted)
            .on_hover_text("Mute the complete project in preview and export");
        ui.label(theme::small_text(
            "Saved with the project and applied before the export limiter.",
        ));
    });

    // Any stem edit while Combined is playing switches to Individual so the
    // control the user just touched is actually heard. An "In mix" removal is
    // honoured by not re-including that stem.
    if let Some((track_id, include_touched)) = stem_control {
        let changed = switch_to_individual_for_stem_control(
            &mut saved_mode,
            &mut tracks,
            track_id,
            include_touched,
        );
        if changed {
            mix_changed = true;
        }
    }
    mode_changed |= saved_mode != audio_mode_field;

    if next_preview_solo != studio.preview_solo {
        studio.audition_audio_track(next_preview_solo);
    }

    // The association changes every segment of this source, so it is applied
    // immediately and the stale mix snapshot above is never written back.
    if let Some(associate) = companion_action {
        if associate {
            studio.choose_companion_for_segment(index);
        } else {
            studio.clear_companion_for_segment(index);
        }
        return;
    }

    let master_changed = master_gain
        != studio
            .project
            .as_ref()
            .map_or(1.0, |project| project.master_gain)
        || master_muted
            != studio
                .project
                .as_ref()
                .is_some_and(|project| project.master_muted);
    if !mix_changed && !master_changed && !mode_changed {
        return;
    }

    let mut draft_changed = false;
    let mut failure = None;
    if let Some(project) = &mut studio.project {
        if mix_changed || mode_changed {
            let saved_tracks = tracks.clone();
            match project.edit_segment(index, |segment| {
                segment.audio_tracks = saved_tracks;
                segment.audio_mode = saved_mode;
                segment.audio_fade_in_ms = fade_in;
                segment.audio_fade_out_ms = fade_out;
                Ok(())
            }) {
                Ok(()) => draft_changed = true,
                Err(error) => failure = Some(error.to_string()),
            }
        }
        if master_changed {
            let previous_gain = project.master_gain;
            match project.set_master_gain(master_gain) {
                Ok(()) => draft_changed |= project.master_gain != previous_gain,
                Err(error) => failure = Some(error.to_string()),
            }
            let previous_muted = project.master_muted;
            project.set_master_muted(master_muted);
            draft_changed |= previous_muted != project.master_muted;
        }
    }
    if draft_changed {
        studio.save_editor_now();
    }
    if let Some(action) = pending_action {
        let result = match studio.project.as_mut() {
            Some(project) => apply_inspector_action(project, index, action),
            None => Ok(false),
        };
        match result {
            Ok(true) => {
                studio.refresh_live_audio();
                studio.save_editor_now();
            }
            Ok(false) => {}
            Err(error) => studio.set_error(error),
        }
    }
    if let Some(error) = failure {
        studio.set_error(error);
    }
}

/// One-off model operation queued by the inspector and applied after its
/// ordinary mix write-back.
#[derive(Clone, Copy)]
enum AudioInspectorAction {
    RestoreSource(u32),
    RestoreAll,
    Relink(u64),
}

fn apply_inspector_action(
    project: &mut noisetoggle_clip_studio::project::Project,
    segment: usize,
    action: AudioInspectorAction,
) -> anyhow::Result<bool> {
    match action {
        AudioInspectorAction::RestoreSource(track_id) => {
            project.restore_audio_source(segment, track_id, AudioRemovalScope::ThisClip)?;
        }
        AudioInspectorAction::RestoreAll => project.restore_all_audio_sources(segment)?,
        AudioInspectorAction::Relink(clip_id) => project.relink_audio_clip(clip_id)?,
    }
    Ok(true)
}

/// Removed sources of a clip, in track order, with their display names.
fn removed_sources(tracks: &[AudioTrackSettings]) -> Vec<(u32, String)> {
    tracks
        .iter()
        .filter(|track| track.removed)
        .map(|track| (track.track_id, track_label(track)))
        .collect()
}

/// Manual microphone-file association for the selected clip.
///
/// Automatic detection never guesses when several candidates exist, so this is
/// the escape hatch: associate, replace, or remove the companion file for every
/// segment of the same recording.
fn companion_file_section(
    ui: &mut egui::Ui,
    tracks: &[AudioTrackSettings],
    action: &mut Option<bool>,
) {
    ui.add_space(theme::S2);
    theme::section_title(ui, "Microphone file");
    let companion = tracks.iter().find(|track| track.is_companion());
    match companion.and_then(|track| track.companion.as_ref()) {
        Some(audio) => {
            let name = audio
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .map_or_else(|| audio.path.display().to_string(), str::to_owned);
            let missing = companion.is_some_and(|track| track.companion_unavailable);
            let text = if missing {
                format!("{name} (missing)")
            } else {
                name.clone()
            };
            ui.label(
                RichText::new(text)
                    .font(theme::small())
                    .color(if missing {
                        theme::TEXT_FAINT
                    } else {
                        theme::TEXT_MUTED
                    }),
            )
            .on_hover_text(if missing {
                "The file is not on disk. The association and its mix are kept; restore the file to hear it."
            } else {
                "Separate recording-owned audio, mixed beside the embedded streams in both modes."
            });
            ui.add_space(theme::S1);
            ui.horizontal(|ui| {
                if theme::ghost_button(ui, "Replace…")
                    .on_hover_text("Choose a different microphone file for this recording")
                    .clicked()
                {
                    *action = Some(true);
                }
                if theme::ghost_button(ui, "Remove")
                    .on_hover_text("Unlink the microphone file from every clip of this recording")
                    .clicked()
                {
                    *action = Some(false);
                }
            });
        }
        None => {
            ui.label(
                theme::muted_text("No separate microphone file is associated with this recording.")
                    .font(theme::small()),
            );
            ui.add_space(theme::S1);
            if theme::ghost_button(ui, "Associate microphone file…")
                .on_hover_text("Pick the recorder's separate microphone file for this recording")
                .clicked()
            {
                *action = Some(true);
            }
        }
    }
}

/// Context menu for one segment's linked audio source.
///
/// Kept compact: removal and restore live in submenus, and the inspector is one
/// row away. Every action is a single project history step.
#[derive(Clone, Copy)]
enum EmbeddedAudioAction {
    Remove(AudioRemovalScope),
    Restore(u32),
    RestoreAll,
    ToggleMute,
    ToggleSolo,
    Unlink,
}

pub fn embedded_audio_menu(ui: &mut egui::Ui, studio: &mut Studio, segment: usize, track_id: u32) {
    let Some(snapshot) = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(segment))
        .cloned()
    else {
        return;
    };
    let Some(track) = snapshot
        .audio_tracks
        .iter()
        .find(|track| track.track_id == track_id)
    else {
        return;
    };
    let track_name = track_label(track);
    let muted = track.muted;
    let removed = track.removed;
    let removed_count = snapshot
        .audio_tracks
        .iter()
        .filter(|track| track.removed)
        .count();
    let same_path_count = studio.project.as_ref().map_or(1, |project| {
        project
            .segments
            .iter()
            .filter(|other| other.path == snapshot.path)
            .count()
    });
    let solo = studio.preview_solo == Some((segment, track_id));
    let mut action: Option<EmbeddedAudioAction> = None;

    ui.menu_button("Remove audio", |ui| {
        let this_clip = ui
            .add_enabled_ui(!removed, |ui| {
                theme::menu_item(ui, Some(icons::SPEAKER_SLASH), "This clip", None)
            })
            .inner;
        let this_clip = if removed {
            this_clip.on_disabled_hover_text("This source is already removed. Restore it first.")
        } else {
            this_clip.on_hover_text(
                "Silence this source on the selected clip only. A Combined clip switches to Individual.",
            )
        };
        if this_clip.clicked() {
            action = Some(EmbeddedAudioAction::Remove(AudioRemovalScope::ThisClip));
            ui.close();
        }
        let whole_project = ui
            .add_enabled_ui(!removed && same_path_count > 1, |ui| {
                theme::menu_item(ui, Some(icons::SPEAKER_SLASH), "Whole project", None)
            })
            .inner;
        let whole_project = if removed {
            whole_project.on_disabled_hover_text("This source is already removed. Restore it first.")
        } else if same_path_count <= 1 {
            whole_project
                .on_disabled_hover_text("This recording is used only once on the timeline.")
        } else {
            whole_project.on_hover_text(format!(
                "Silence this source on all {same_path_count} clips that use this recording"
            ))
        };
        if whole_project.clicked() {
            action = Some(EmbeddedAudioAction::Remove(AudioRemovalScope::WholeProject));
            ui.close();
        }
    });

    let mute_label = if muted { "Unmute" } else { "Mute" };
    let mute = ui
        .add_enabled_ui(!removed, |ui| {
            theme::menu_item(
                ui,
                Some(if muted {
                    icons::SPEAKER_HIGH
                } else {
                    icons::SPEAKER_SLASH
                }),
                mute_label,
                None,
            )
        })
        .inner;
    let mute = if removed {
        mute.on_disabled_hover_text("Restore the source before changing its mix")
    } else {
        mute.on_hover_text(format!("Mute or unmute {track_name} in the saved mix"))
    };
    if mute.clicked() {
        action = Some(EmbeddedAudioAction::ToggleMute);
        ui.close();
    }

    let solo = ui
        .add_enabled_ui(!removed, |ui| {
            theme::menu_item(
                ui,
                Some(icons::HEADPHONES),
                if solo { "Clear solo" } else { "Solo" },
                None,
            )
        })
        .inner;
    let solo = if removed {
        solo.on_disabled_hover_text("Restore the source before auditioning it")
    } else {
        solo.on_hover_text(format!(
            "Hear {track_name} alone while previewing. The saved mix is unchanged."
        ))
    };
    if solo.clicked() {
        action = Some(EmbeddedAudioAction::ToggleSolo);
        ui.close();
    }

    if removed_count > 0 {
        ui.menu_button(format!("Restore removed sources ({removed_count})"), |ui| {
            for track in snapshot.audio_tracks.iter().filter(|track| track.removed) {
                if theme::menu_item(
                    ui,
                    Some(icons::ARROW_COUNTER_CLOCKWISE),
                    &format!("Restore {}", track_label(track)),
                    None,
                )
                .clicked()
                {
                    action = Some(EmbeddedAudioAction::Restore(track.track_id));
                    ui.close();
                }
            }
            if removed_count > 1 {
                theme::divider(ui);
                if theme::menu_item(
                    ui,
                    Some(icons::ARROWS_CLOCKWISE),
                    "Restore all on this clip",
                    None,
                )
                .clicked()
                {
                    action = Some(EmbeddedAudioAction::RestoreAll);
                    ui.close();
                }
            }
        });
    }

    theme::divider(ui);
    let unlink = ui
        .add_enabled_ui(!removed, |ui| {
            theme::menu_item(ui, Some(icons::LINK_SIMPLE), "Unlink audio", None)
        })
        .inner;
    let unlink = if removed {
        unlink.on_disabled_hover_text("Restore the source before unlinking it")
    } else {
        unlink.on_hover_text(
            "Linked to video: moves and trims with the clip.\nUnlink turns it into an independent audio clip that keeps its own position.",
        )
    };
    if unlink.clicked() {
        action = Some(EmbeddedAudioAction::Unlink);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::SLIDERS), "Audio properties", None)
        .on_hover_text("Open the Audio inspector for this clip")
        .clicked()
    {
        super::select_editor_tool(ui, EditorTool::Audio);
        ui.close();
    }

    if let Some(action) = action {
        apply_embedded_action(studio, segment, track_id, action);
    }
}

fn apply_embedded_action(
    studio: &mut Studio,
    segment: usize,
    track_id: u32,
    action: EmbeddedAudioAction,
) {
    if matches!(action, EmbeddedAudioAction::ToggleSolo) {
        let target = if studio.preview_solo == Some((segment, track_id)) {
            None
        } else {
            Some((segment, track_id))
        };
        if target.is_some() {
            ensure_individual_for_stem(studio, segment, track_id);
        }
        studio.preview_solo = target;
        studio.refresh_live_audio();
        return;
    }
    let Some(project) = studio.project.as_mut() else {
        return;
    };
    let result: anyhow::Result<()> = match action {
        EmbeddedAudioAction::Remove(scope) => project.remove_audio_source(segment, track_id, scope),
        EmbeddedAudioAction::Restore(track_id) => {
            project.restore_audio_source(segment, track_id, AudioRemovalScope::ThisClip)
        }
        EmbeddedAudioAction::RestoreAll => project.restore_all_audio_sources(segment),
        EmbeddedAudioAction::ToggleMute => project
            .edit_segment(segment, |segment| {
                if let Some(track) = segment
                    .audio_tracks
                    .iter_mut()
                    .find(|track| track.track_id == track_id)
                {
                    track.muted = !track.muted;
                    let include = !track.muted;
                    segment.switch_to_individual_for_stem_control(track_id, include);
                }
                Ok(())
            })
            .map(|_| ()),
        EmbeddedAudioAction::Unlink => project.unlink_audio(segment, track_id).map(|_| ()),
        EmbeddedAudioAction::ToggleSolo => Ok(()),
    };
    match result {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn ensure_individual_for_stem(studio: &mut Studio, segment: usize, track_id: u32) {
    let Some(project) = studio.project.as_mut() else {
        return;
    };
    let needs_switch = project.segments.get(segment).is_some_and(|segment| {
        segment.resolved_audio_mode() == AudioMode::Combined
            && segment.combined_audio_track_id() != Some(track_id)
            && !segment.is_companion_track(track_id)
    });
    if !needs_switch {
        return;
    }
    if let Err(error) = project.edit_segment(segment, |segment| {
        segment.switch_to_individual_for_stem_control(track_id, true);
        Ok(())
    }) {
        studio.set_error(error);
    }
}

/// Draws a removed embedded source: an empty, dim, dashed span with no
/// waveform, so it reads as deliberately silenced rather than as a quiet clip.
pub fn paint_removed_audio_span(
    painter: &egui::Painter,
    rect: egui::Rect,
    name: &str,
    selected: bool,
) {
    if rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let radius = theme::R_SM as f32;
    painter.rect_filled(
        rect,
        radius,
        theme::tint(theme::TEXT_FAINT, if selected { 20 } else { 12 }),
    );
    let border = if selected {
        theme::tint(theme::ACCENT, 130)
    } else {
        theme::tint(theme::TEXT_FAINT, 130)
    };
    dashed_rect(painter, rect.shrink(0.5), Stroke::new(1.0_f32, border));
    dashed_h(
        painter,
        rect.left() + 4.0,
        rect.right() - 4.0,
        rect.center().y,
        Stroke::new(1.0_f32, theme::tint(theme::TEXT_FAINT, 80)),
    );
    if rect.width() < 52.0 {
        return;
    }
    let max_chars = (((rect.width() - 10.0) / 6.6).floor() as usize).clamp(7, 40);
    let label = format!("Removed · {name}");
    let label = compact_text(&label, max_chars);
    let galley = painter.layout_no_wrap(label, theme::small(), theme::TEXT_FAINT);
    painter.galley(
        egui::pos2(rect.left() + 5.0, rect.center().y - galley.size().y / 2.0),
        galley,
        theme::TEXT_FAINT,
    );
}

fn dashed_rect(painter: &egui::Painter, rect: egui::Rect, stroke: Stroke) {
    dashed_h(painter, rect.left(), rect.right(), rect.top(), stroke);
    dashed_h(painter, rect.left(), rect.right(), rect.bottom(), stroke);
    dashed_v(painter, rect.top(), rect.bottom(), rect.left(), stroke);
    dashed_v(painter, rect.top(), rect.bottom(), rect.right(), stroke);
}

fn dashed_h(painter: &egui::Painter, x0: f32, x1: f32, y: f32, stroke: Stroke) {
    let mut at = x0;
    while at < x1 {
        let next = (at + 4.0).min(x1);
        painter.line_segment([egui::pos2(at, y), egui::pos2(next, y)], stroke);
        at = next + 3.0;
    }
}

fn dashed_v(painter: &egui::Painter, y0: f32, y1: f32, x: f32, stroke: Stroke) {
    let mut at = y0;
    while at < y1 {
        let next = (at + 4.0).min(y1);
        painter.line_segment([egui::pos2(x, at), egui::pos2(x, next)], stroke);
        at = next + 3.0;
    }
}

fn compact_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut compact: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    compact.push('…');
    compact
}

/// One short line saying what is actually audible right now.
fn playing_line(mode: AudioMode, combined: Option<u32>, tracks: &[AudioTrackSettings]) -> String {
    if tracks.is_empty() {
        return "No audio sources".to_owned();
    }
    match mode {
        AudioMode::Combined => {
            let mix = combined
                .and_then(|id| tracks.iter().find(|track| track.track_id == id))
                .map_or_else(
                    || "Playing: original mix".to_owned(),
                    |track| format!("Playing: {}", track_label(track)),
                );
            // The microphone file is not inside the combined stream, so it
            // sounds beside it and must be named here.
            let companions = tracks
                .iter()
                .filter(|track| track.is_companion())
                .filter(|track| {
                    !track.removed
                        && track.enabled
                        && !track.muted
                        && !track.companion_unavailable
                        && track.gain > f64::EPSILON
                })
                .map(track_label)
                .collect::<Vec<_>>();
            if companions.is_empty() {
                mix
            } else {
                format!("{mix} + {}", companions.join(", "))
            }
        }
        AudioMode::Individual => {
            let audible = tracks
                .iter()
                .filter(|track| Some(track.track_id) != combined)
                .filter(|track| {
                    !track.removed
                        && track.enabled
                        && !track.muted
                        && !track.companion_unavailable
                        && track.gain > f64::EPSILON
                })
                .map(track_label)
                .collect::<Vec<_>>();
            if audible.is_empty() {
                "Playing: nothing".to_owned()
            } else {
                format!("Playing: {}", audible.join(", "))
            }
        }
    }
}

fn preview_notice(
    ui: &mut egui::Ui,
    track: &AudioTrackSettings,
    next_preview_solo: &mut Option<(usize, u32)>,
) {
    ui.add_space(theme::S1);
    ui.horizontal(|ui| {
        ui.label(theme::icon(icons::HEADPHONES, 14.0).color(theme::ACCENT));
        let width = (ui.available_width() - 76.0).max(80.0);
        theme::sized_label(
            ui,
            [width, 18.0],
            egui::Label::new(
                RichText::new(format!("Solo: {}", track_label(track)))
                    .font(theme::small())
                    .color(theme::ACCENT),
            )
            .truncate(),
        )
        .on_hover_text("Hearing this source alone. The saved mix and export are unchanged.");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::ghost_button(ui, "End solo")
                .on_hover_text("Return to the saved mix")
                .clicked()
            {
                *next_preview_solo = None;
            }
        });
    });
}

fn audio_mode_toggle(
    ui: &mut egui::Ui,
    mode: &mut AudioMode,
    combined: Option<u32>,
    saved_mode: &mut Option<AudioMode>,
    mode_changed: &mut bool,
    tracks: &mut [AudioTrackSettings],
    mix_changed: &mut bool,
) {
    let mut choice = *mode;
    let changed = theme::segmented_sized(
        ui,
        &mut choice,
        &[
            (AudioMode::Combined, "Combined"),
            (AudioMode::Individual, "Individual"),
        ],
        theme::H_SM,
    );
    if !changed {
        return;
    }
    match choice {
        AudioMode::Combined if combined.is_some() => {
            *mode = AudioMode::Combined;
            *saved_mode = Some(AudioMode::Combined);
            *mode_changed = true;
        }
        AudioMode::Individual => {
            *mode = AudioMode::Individual;
            *saved_mode = Some(AudioMode::Individual);
            *mode_changed = true;
            if enable_individual_components(tracks, combined) {
                *mix_changed = true;
            }
        }
        // Combined is only selectable when a combined stream exists.
        _ => {}
    }
}

/// Makes every non-muted separate source audible when Individual is selected.
///
/// Import defaults leave the stems disabled so Combined can play the original
/// mix alone. Switching to Individual has to turn them on or the switch would
/// stay silent. A stem the user explicitly muted is left alone.
fn enable_individual_components(tracks: &mut [AudioTrackSettings], combined: Option<u32>) -> bool {
    let mut changed = false;
    for track in tracks {
        if Some(track.track_id) == combined || track.muted {
            continue;
        }
        if !track.enabled {
            track.enabled = true;
            changed = true;
        }
    }
    changed
}

fn audio_mode_summary(
    mode: AudioMode,
    combined: Option<u32>,
    tracks: &[AudioTrackSettings],
) -> String {
    if tracks.is_empty() {
        return "No embedded audio sources".to_owned();
    }
    match mode {
        AudioMode::Combined => {
            let mix = combined
                .and_then(|id| tracks.iter().find(|track| track.track_id == id))
                .map_or_else(
                    || "Combined mix".to_owned(),
                    |track| format!("Combined mix: {}", track_label(track)),
                );
            let companions = tracks
                .iter()
                .filter(|track| track.is_companion())
                .filter(|track| {
                    !track.removed
                        && track.enabled
                        && !track.muted
                        && !track.companion_unavailable
                        && track.gain > f64::EPSILON
                })
                .count();
            match companions {
                0 => mix,
                1 => format!("{mix} + 1 microphone"),
                count => format!("{mix} + {count} microphones"),
            }
        }
        AudioMode::Individual => {
            let separate = || {
                tracks
                    .iter()
                    .filter(move |track| Some(track.track_id) != combined)
            };
            let total = separate().count();
            let audible = separate()
                .filter(|track| {
                    !track.removed
                        && track.enabled
                        && !track.muted
                        && !track.companion_unavailable
                        && track.gain > f64::EPSILON
                })
                .count();
            match total {
                0 => "No separate sources".to_owned(),
                1 if audible == 1 => "1 source audible".to_owned(),
                1 => "Source not audible".to_owned(),
                _ => format!("{audible} of {total} sources audible"),
            }
        }
    }
}

fn audio_mode_hint(mode: AudioMode, combined: Option<u32>) -> String {
    match mode {
        AudioMode::Combined => {
            "Playing the original mix stream only. Touch a stem's mute, gain or solo to switch to Individual tracks."
                .to_owned()
        }
        AudioMode::Individual if combined.is_some() => {
            "Mixing the separate sources only; the combined stream is bypassed because it already contains them."
                .to_owned()
        }
        AudioMode::Individual => {
            "Mixing every separate source with independent level, mute and solo.".to_owned()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn audio_source_controls(
    ui: &mut egui::Ui,
    segment_index: usize,
    track: &mut AudioTrackSettings,
    mode: AudioMode,
    combined: Option<u32>,
    next_preview_solo: &mut Option<(usize, u32)>,
    mix_changed: &mut bool,
    stem_control: &mut Option<(u32, bool)>,
    focused: bool,
) {
    let is_combined = combined == Some(track.track_id);
    // The combined stream is intentionally excluded from Individual mode.
    let inactive_combined = mode == AudioMode::Individual && is_combined;
    let previewing = *next_preview_solo == Some((segment_index, track.track_id));
    let label = track_label(track);
    let (badge, badge_color) = source_badge(track, previewing, mode, combined);
    let audible = badge == "Audible" || badge == "Solo";
    let hue = theme::audio_hue(&label);

    let row = ui.horizontal(|ui| {
        let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter().circle_filled(
            dot.center(),
            4.0,
            if focused {
                theme::ACCENT
            } else if audible {
                hue
            } else {
                theme::tint(hue, 110)
            },
        );
        let name_width = (ui.available_width() - 66.0).max(60.0);
        theme::sized_label(
            ui,
            [name_width, 18.0],
            egui::Label::new(
                RichText::new(label.clone())
                    .font(theme::body())
                    .color(theme::TEXT),
            )
            .truncate(),
        )
        .on_hover_text(label.clone());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(badge).font(theme::small()).color(badge_color));
            if focused {
                ui.label(
                    RichText::new("Selected")
                        .font(theme::small())
                        .color(theme::ACCENT),
                )
                .on_hover_text("Selected in the timeline");
            }
        });
    });
    if focused {
        row.response.scroll_to_me(Some(Align::Center));
    }

    let mut level = gain_percent(track.gain);
    ui.horizontal(|ui| {
        ui.add_enabled_ui(!inactive_combined, |ui| {
            let width = (ui.available_width() - 116.0).max(70.0);
            let response = theme::slider(ui, &mut level, 0.0..=200.0, width).on_hover_text(
                if inactive_combined {
                    "The combined stream is bypassed in Individual mode"
                } else {
                    "Saved edit level. 100% is the source level; 200% doubles it."
                },
            );
            if response.changed() {
                track.gain = gain_from_percent(level);
                *mix_changed = true;
                mark_stem_control(stem_control, combined, track.track_id, true);
            }
        });
        ui.label(
            RichText::new(format!("{:.0}%", gain_percent(track.gain)))
                .font(theme::small())
                .color(theme::TEXT_MUTED),
        );
        let mute = source_toggle(
            ui,
            if track.muted { None } else { Some("M") },
            track.muted.then_some(icons::SPEAKER_X),
            track.muted,
            !inactive_combined,
            if inactive_combined {
                "The combined stream is bypassed in Individual mode"
            } else if track.muted {
                "Unmute this source in the saved mix"
            } else {
                "Mute this source in the saved mix"
            },
        );
        if mute.clicked() && !inactive_combined {
            track.muted = !track.muted;
            *mix_changed = true;
            mark_stem_control(stem_control, combined, track.track_id, !track.muted);
        }
        let solo = source_toggle(
            ui,
            Some("S"),
            None,
            previewing,
            !inactive_combined,
            if inactive_combined {
                "The combined stream is bypassed in Individual mode"
            } else {
                "Hear this source alone while previewing. The audition never changes the saved mix."
            },
        );
        if solo.clicked() && !inactive_combined {
            *next_preview_solo = if previewing {
                None
            } else {
                Some((segment_index, track.track_id))
            };
            mark_stem_control(stem_control, combined, track.track_id, true);
        }
    });
}

/// Small 26 px letter/glyph toggle used for the per-source M and S buttons.
fn source_toggle(
    ui: &mut egui::Ui,
    text: Option<&str>,
    glyph: Option<&str>,
    selected: bool,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    let enabled = enabled && ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, tooltip)
    });
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            Color32::TRANSPARENT
        } else if selected {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R_SM), fill);
        let color = if !enabled {
            theme::TEXT_FAINT
        } else if selected {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        if let Some(glyph) = glyph {
            theme::paint_icon(ui.painter(), rect.center(), glyph, 14.0, color);
        } else if let Some(text) = text {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                theme::semibold(13.0),
                color,
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                egui::CornerRadius::same(theme::R),
                Stroke::new(1.5_f32, theme::FOCUS),
                egui::StrokeKind::Outside,
            );
        }
    }
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text(tooltip)
}

/// Records the component track the user just edited. The combined stream is
/// never a stem edit; everything else may switch the clip to Individual.
fn mark_stem_control(
    stem_control: &mut Option<(u32, bool)>,
    combined: Option<u32>,
    track_id: u32,
    include_touched: bool,
) {
    if combined == Some(track_id) {
        return;
    }
    *stem_control = Some((track_id, include_touched));
}

fn track_label(track: &AudioTrackSettings) -> String {
    let name = track.name.trim();
    if name.is_empty() {
        format!("Source {}", track.track_id.saturating_add(1))
    } else {
        name.to_owned()
    }
}

/// Display badge for a source: Audible / Muted / Solo / Off.
fn source_badge(
    track: &AudioTrackSettings,
    previewing: bool,
    mode: AudioMode,
    combined: Option<u32>,
) -> (&'static str, Color32) {
    match source_status(track, previewing, mode, combined) {
        Some((status, _)) => match status.as_str() {
            "PREVIEW SOLO" => ("Solo", theme::ACCENT),
            "REMOVED" => ("Removed", theme::TEXT_FAINT),
            "UNAVAILABLE" => ("Missing", theme::TEXT_FAINT),
            "BYPASSED" | "INDIVIDUAL ONLY" | "SOURCE OFF" | "MASTER MIX OFF" => {
                ("Off", theme::TEXT_FAINT)
            }
            "MUTED" | "SILENT" => ("Muted", theme::TEXT_MUTED),
            _ => ("Audible", theme::TEXT_MUTED),
        },
        None => ("Audible", theme::TEXT_MUTED),
    }
}

fn source_status(
    track: &AudioTrackSettings,
    previewing: bool,
    mode: AudioMode,
    combined: Option<u32>,
) -> Option<(String, Color32)> {
    let is_combined = combined == Some(track.track_id);
    if track.removed {
        Some(("REMOVED".to_owned(), MUTED))
    } else if track.is_companion() && track.companion_unavailable {
        Some(("UNAVAILABLE".to_owned(), MUTED))
    } else if previewing {
        Some(("PREVIEW SOLO".to_owned(), ACCENT))
    } else if mode == AudioMode::Individual && is_combined {
        Some(("BYPASSED".to_owned(), MUTED))
    } else if mode == AudioMode::Combined
        && combined.is_some()
        && !is_combined
        && !track.is_companion()
    {
        // A companion file is not inside the combined stream, so it stays
        // audible in Combined mode.
        Some(("INDIVIDUAL ONLY".to_owned(), MUTED))
    } else if !track.enabled {
        Some((
            if is_combined {
                "MASTER MIX OFF".to_owned()
            } else {
                "SOURCE OFF".to_owned()
            },
            MUTED,
        ))
    } else if track.muted {
        Some(("MUTED".to_owned(), MUTED))
    } else if track.gain <= f64::EPSILON {
        Some(("SILENT".to_owned(), MUTED))
    } else {
        None
    }
}

fn preview_solo_matches(
    solo: (usize, u32),
    segment_index: usize,
    tracks: &[AudioTrackSettings],
) -> bool {
    solo.0 == segment_index && tracks.iter().any(|track| track.track_id == solo.1)
}

fn gain_percent(gain: f64) -> f32 {
    (gain * 100.0).clamp(0.0, 200.0) as f32
}

fn gain_from_percent(percent: f32) -> f64 {
    (f64::from(percent) / 100.0).clamp(0.0, 2.0)
}

fn pan_label(value: f64) -> String {
    if value.abs() < 0.005 {
        "Center".to_owned()
    } else if value < 0.0 {
        format!("{:.0}% L", -value * 100.0)
    } else {
        format!("{:.0}% R", value * 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(track_id: u32, name: &str, enabled: bool) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            name: name.to_owned(),
            enabled,
            ..AudioTrackSettings::default()
        }
    }

    #[test]
    fn gain_controls_clamp_and_round_trip_percentages() {
        assert_eq!(gain_percent(0.0), 0.0);
        assert_eq!(gain_percent(1.0), 100.0);
        assert_eq!(gain_percent(4.0), 200.0);
        assert_eq!(gain_from_percent(50.0), 0.5);
        assert_eq!(gain_from_percent(250.0), 2.0);
    }

    #[test]
    fn combined_mode_marks_stems_as_individual_only_and_individual_bypasses_the_mix() {
        let mixed = settings(0, "All Audio", true);
        let stem = settings(1, "Discord", false);

        let (status, _) = source_status(&stem, false, AudioMode::Combined, Some(0)).unwrap();
        assert_eq!(status, "INDIVIDUAL ONLY");
        let (status, _) = source_status(&mixed, false, AudioMode::Individual, Some(0)).unwrap();
        assert_eq!(status, "BYPASSED");
        // Without a combined stream the ordinary status behaviour is unchanged.
        let (status, _) = source_status(&stem, false, AudioMode::Individual, None).unwrap();
        assert_eq!(status, "SOURCE OFF");
    }

    #[test]
    fn switching_to_individual_enables_non_muted_stems_and_leaves_removed_ones_off() {
        let mut tracks = vec![
            settings(0, "All Audio", true),
            settings(1, "Game", false),
            settings(2, "Discord", false),
            settings(3, "Microphone", false),
        ];
        tracks[3].muted = true;

        assert!(enable_individual_components(&mut tracks, Some(0)));
        assert!(tracks[0].enabled, "combined flag is left untouched");
        assert!(tracks[1].enabled);
        assert!(tracks[2].enabled);
        assert!(!tracks[3].enabled, "muted sources are not force-included");
        assert!(!enable_individual_components(&mut tracks, Some(0)));
    }

    #[test]
    fn mode_summaries_name_the_routed_streams() {
        let tracks = vec![
            settings(0, "All Audio", true),
            settings(1, "Game", false),
            settings(2, "Microphone", false),
        ];
        assert_eq!(
            audio_mode_summary(AudioMode::Combined, Some(0), &tracks),
            "Combined mix: All Audio"
        );
        assert_eq!(
            audio_mode_summary(AudioMode::Individual, Some(0), &tracks),
            "0 of 2 sources audible"
        );
        let mut enabled = tracks.clone();
        enabled[1].enabled = true;
        assert_eq!(
            audio_mode_summary(AudioMode::Individual, Some(0), &enabled),
            "1 of 2 sources audible"
        );
        assert!(audio_mode_hint(AudioMode::Combined, Some(0)).contains("original mix stream"));
        assert!(audio_mode_hint(AudioMode::Individual, Some(0)).contains("bypassed"));
    }

    #[test]
    fn audition_status_takes_priority_and_is_visibly_distinct() {
        let track = settings(0, "Game", false);
        let (preview, preview_color) =
            source_status(&track, true, AudioMode::Individual, None).unwrap();
        let (disabled, _) = source_status(&track, false, AudioMode::Individual, None).unwrap();

        assert_eq!(preview, "PREVIEW SOLO");
        assert_eq!(preview_color, ACCENT);
        assert_eq!(disabled, "SOURCE OFF");
    }

    #[test]
    fn stem_edits_are_recorded_for_every_component_track() {
        let mut touched = None;
        mark_stem_control(&mut touched, Some(0), 1, true);
        assert_eq!(touched, Some((1, true)));
        // A control on the combined stream is not a stem edit.
        let mut combined = Some((5, true));
        mark_stem_control(&mut combined, Some(0), 0, true);
        assert_eq!(combined, Some((5, true)));
        // Without a combined stream every source is a stem.
        let mut no_combined = None;
        mark_stem_control(&mut no_combined, None, 2, false);
        assert_eq!(no_combined, Some((2, false)));
    }

    #[test]
    fn audition_is_cleared_when_selection_or_source_changes() {
        let tracks = vec![settings(0, "Game", true), settings(1, "Microphone", false)];

        assert!(preview_solo_matches((0, 1), 0, &tracks));
        assert!(!preview_solo_matches((1, 1), 0, &tracks));
        assert!(!preview_solo_matches((0, 2), 0, &tracks));
    }

    #[test]
    fn removed_sources_are_listed_and_reported_as_removed() {
        let mut tracks = vec![
            settings(0, "All Audio", true),
            settings(1, "Discord", true),
            settings(2, "Microphone", true),
        ];
        tracks[2].removed = true;

        assert_eq!(removed_sources(&tracks), vec![(2, "Microphone".to_owned())]);
        assert!(removed_sources(&tracks[..2]).is_empty());

        let (status, _) = source_status(&tracks[2], true, AudioMode::Combined, Some(0)).unwrap();
        assert_eq!(status, "REMOVED", "removal wins over every other state");
        let (badge, _) = source_badge(&tracks[2], false, AudioMode::Combined, Some(0));
        assert_eq!(badge, "Removed");
    }

    #[test]
    fn summaries_do_not_count_removed_sources_as_audible() {
        let mut tracks = vec![settings(0, "Game", true), settings(1, "Microphone", true)];
        tracks[1].removed = true;

        assert_eq!(
            audio_mode_summary(AudioMode::Individual, None, &tracks),
            "1 of 2 sources audible"
        );
        assert_eq!(
            playing_line(AudioMode::Individual, None, &tracks),
            "Playing: Game"
        );
    }

    #[test]
    fn compact_labels_stay_within_their_budget() {
        assert_eq!(compact_text("Mic", 10), "Mic");
        let trimmed = compact_text("Microphone", 6);
        assert_eq!(trimmed.chars().count(), 6);
        assert!(trimmed.ends_with('…'));
    }

    #[test]
    fn inspector_restore_action_restores_a_removed_source_as_one_history_step() {
        use noisetoggle_clip_studio::project::Project;
        use std::path::PathBuf;

        let mut project = Project::new(PathBuf::from("clip.mp4"), 1_000);
        let mut microphone = settings(4, "Microphone", true);
        microphone.removed = true;
        project.segments[0].audio_tracks = vec![microphone];

        let changed =
            apply_inspector_action(&mut project, 0, AudioInspectorAction::RestoreSource(4))
                .unwrap();
        assert!(changed);
        assert!(!project.segments[0].audio_tracks[0].removed);

        assert!(project.can_undo());
        project.undo().unwrap();
        assert!(project.segments[0].audio_tracks[0].removed);
    }
}
