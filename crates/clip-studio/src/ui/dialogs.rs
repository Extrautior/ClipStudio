use super::icons;
use super::theme;
use super::*;
use crate::app::{ExportOptions, format_bytes};
use eframe::egui::vec2;
use noisetoggle_clip_studio::media_install::{self, InstallStage, MediaHealth};
use noisetoggle_clip_studio::queue::DeliveryOption;

const DIALOG_WIDTH: f32 = 440.0;
const SHARE_DIALOG_WIDTH: f32 = 500.0;
const SHARE_BODY_MAX_HEIGHT: f32 = 440.0;
const SHARE_DESTINATION_ID: &str = "clip-studio-share-destination";

pub(super) fn dialogs(studio: &mut Studio, context: &egui::Context) {
    // An editor action can place the native video host after `show` has begun.
    // Hide it again before the current priority modal is painted.
    hide_video_host_for_dialog(studio);

    if studio.confirm_exit {
        close_confirmation(studio, context);
    } else if studio.media_consent_open {
        media_consent_dialog(studio, context);
    } else if studio.export_confirmation.is_some() {
        heavy_export_confirmation(studio, context);
    } else if let Some(id) = studio.confirm_delete.clone() {
        delete_confirmation(studio, context, &id);
    } else if studio.confirm_start_new_edit {
        start_new_edit_confirmation(studio, context);
    } else if studio.removed_recordings.is_some() {
        removed_recordings_dialog(studio, context);
    } else if studio.rename_target.is_some() {
        rename_dialog(studio, context);
    } else if studio.share_confirmation.is_some() {
        share_dialog(studio, context);
    }
}

fn removed_recordings_dialog(studio: &mut Studio, context: &egui::Context) {
    let mut restore = None;
    let mut close = false;
    let removed = studio.removed_recordings.clone().unwrap_or_default();
    let response = dialog_modal(context, "clip-studio-removed-dialog", DIALOG_WIDTH, |ui| {
        dialog_header(
            ui,
            "Removed recordings",
            "Recordings hidden with Remove from library. Their files were never deleted.",
        );
        if removed.is_empty() {
            ui.label(theme::muted_text("No recordings have been removed."));
        } else {
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    for recording in &removed {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width() - 96.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&recording.title).color(theme::TEXT),
                                    )
                                    .truncate(),
                                );
                                ui.add(
                                    egui::Label::new(theme::muted_text(
                                        recording.path.display().to_string(),
                                    ))
                                    .truncate(),
                                );
                            });
                            if dialog_secondary_button(ui, "Restore").clicked() {
                                restore = Some(recording.id.clone());
                            }
                        });
                        ui.add_space(theme::S2);
                    }
                });
        }
        dialog_actions(ui, |ui| {
            if dialog_secondary_button(ui, "Close").clicked() {
                close = true;
            }
        });
    });
    if let Some(id) = restore {
        studio.restore_removed_recording(&id);
    }
    if close || response.should_close() {
        studio.removed_recordings = None;
    }
}

fn close_confirmation(studio: &mut Studio, context: &egui::Context) {
    let mut keep_working = false;
    let mut cancel_and_close = false;

    dialog_modal(context, "clip-studio-close-dialog", DIALOG_WIDTH, |ui| {
        dialog_header(
            ui,
            "Export or upload in progress",
            "A render or upload is still running.",
        );
        ui.label(theme::muted_text(
            "Keep jobs running in the background, or cancel them before closing.",
        ));
        dialog_actions(ui, |ui| {
            if dialog_primary_button(ui, "Keep working in background").clicked() {
                keep_working = true;
            }
            if dialog_danger_button(ui, "Cancel jobs and close").clicked() {
                cancel_and_close = true;
            }
        });
    });

    if keep_working {
        studio.request_background_and_exit();
        context.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    } else if cancel_and_close {
        studio.request_cancel_and_close();
    }
}

/// Consent panel for the GPL media runtime. Nothing is downloaded until the
/// user clicks the primary button; every action runs on a background thread.
fn media_consent_dialog(studio: &mut Studio, context: &egui::Context) {
    let downloading = studio.media_download.is_some();
    let mut dismiss = false;
    let mut download = false;
    let mut cancel = false;
    let mut choose = false;

    let response = dialog_modal(context, "clip-studio-media-dialog", 560.0, |ui| {
        dialog_header(
            ui,
            "Media components needed",
            "Clip Studio needs FFmpeg/FFprobe (GPL-3.0, from GyanD's official GitHub mirror) and mpv (GPL-2.0+, from shinchiro's official builds) for video. They are not bundled.",
        );
        ui.label(theme::muted_text(format!(
                "Download the verified builds once (about {}) from the publishers' official GitHub releases, or choose a folder that already contains the exact pinned files.",
                format_bytes(media_install::total_download_size())
            )));
        ui.add_space(theme::S3);

        for archive in media_install::MEDIA_ARCHIVES {
            media_component_row(ui, archive);
        }

        if let MediaHealth::Invalid { problems } = &studio.media_health {
            ui.add_space(theme::S2);
            ui.label(theme::small_text(format!(
                "The installed files do not match the published hashes: {}",
                problems.join("; ")
            )));
        }

        if let Some(task) = &studio.media_download {
            ui.add_space(theme::S3);
            if let Some(progress) = &task.progress {
                let fraction = if progress.total == 0 {
                    0.0
                } else {
                    (progress.received as f32 / progress.total as f32).clamp(0.0, 1.0)
                };
                ui.label(
                    egui::RichText::new(format!(
                        "{} {} ({}/{}) · {} of {}",
                        match progress.stage {
                            InstallStage::Downloading => "Downloading",
                            InstallStage::Extracting => "Extracting",
                            InstallStage::Installing => "Installing",
                        },
                        progress.archive,
                        progress.archive_index,
                        progress.archive_count,
                        format_bytes(progress.received),
                        format_bytes(progress.total),
                    ))
                    .font(theme::body())
                    .color(theme::TEXT),
                );
                ui.add_space(theme::S2);
                theme::progress_bar(ui, fraction, ui.available_width());
            } else {
                ui.horizontal(|ui| {
                    theme::spinner(ui, 14.0);
                    ui.label(theme::muted_text("Preparing the download…"));
                });
            }
        } else if let Some(error) = &studio.media_error {
            ui.add_space(theme::S2);
            ui.label(
                egui::RichText::new(error)
                    .font(theme::small())
                    .color(theme::DANGER),
            );
        }

        dialog_actions(ui, |ui| {
            if downloading {
                if dialog_secondary_button(ui, "Cancel download").clicked() {
                    cancel = true;
                }
            } else {
                let label = if studio.media_error.is_some() {
                    "Retry download"
                } else {
                    "Download media components"
                };
                if dialog_primary_button(ui, label).clicked() {
                    download = true;
                }
                if dialog_secondary_button(ui, "Choose folder…").clicked() {
                    choose = true;
                }
                if dialog_secondary_button(ui, "Not now").clicked() {
                    dismiss = true;
                }
            }
        });
    });

    if choose {
        studio.choose_media_folder();
    } else if download {
        studio.start_media_download();
    } else if cancel {
        studio.cancel_media_download();
    } else if dismiss || (response.should_close() && !downloading) {
        studio.media_consent_open = false;
        studio.media_consent_dismissed = true;
        studio.media_error = None;
    }
}

fn media_component_row(ui: &mut egui::Ui, archive: &media_install::MediaArchivePin) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new(format!("{} {}", archive.label, archive.version))
                    .font(theme::semibold(theme::SIZE_BODY))
                    .color(theme::TEXT),
            );
            ui.label(theme::small_text(format!(
                "{} · {} · {}",
                archive.license,
                archive.publisher,
                format_bytes(archive.size)
            )));
            ui.horizontal(|ui| {
                external_link(ui, "Source", archive.source_url);
                ui.label(theme::small_text("·"));
                external_link(ui, "License", archive.license_url);
            });
        });
    });
    ui.add_space(theme::S2);
}

fn external_link(ui: &mut egui::Ui, label: &str, url: &str) -> egui::Response {
    let response = ui.add(egui::Link::new(
        egui::RichText::new(label)
            .font(theme::small())
            .color(theme::ACCENT),
    ));
    if response.clicked() {
        super::open_external_link(url);
    }
    response
}

fn heavy_export_confirmation(studio: &mut Studio, context: &egui::Context) {
    let mut cancel = false;
    let mut start_export = false;

    let response = dialog_modal(
        context,
        "clip-studio-heavy-export-dialog",
        DIALOG_WIDTH,
        |ui| {
            dialog_header(
                ui,
                "Game is fullscreen",
                "A fullscreen game is active right now.",
            );
            ui.label(theme::muted_text(
                "Hardware encoding may affect game performance while the recording renders.",
            ));
            dialog_actions(ui, |ui| {
                if dialog_primary_button(ui, "Start export").clicked() {
                    start_export = true;
                }
                if dialog_secondary_button(ui, "Cancel").clicked() {
                    cancel = true;
                }
            });
        },
    );

    if response.should_close() {
        cancel = true;
    }
    if start_export {
        studio.confirm_heavy_export();
    } else if cancel {
        studio.export_confirmation = None;
    }
}

fn delete_confirmation(studio: &mut Studio, context: &egui::Context, id: &str) {
    let recording = studio.catalog.recording(id).ok().flatten();
    let resolved = studio.catalog.resolve_source(id).ok();
    let file_missing = resolved.as_ref().is_some_and(|source| !source.exists);
    let title = recording
        .as_ref()
        .map(|recording| recording.title.clone())
        .or_else(|| {
            studio
                .clips
                .iter()
                .find(|clip| clip.id == id)
                .map(|clip| clip.title.clone())
        })
        .unwrap_or_else(|| "this recording".to_owned());
    let video_path = resolved
        .as_ref()
        .map(|source| source.path.clone())
        .or_else(|| recording.as_ref().map(|recording| recording.path.clone()));
    let companion = recording
        .as_ref()
        .and_then(|recording| recording.companion_audio.clone())
        .filter(|companion| companion.path.is_file());
    let has_edit = studio.has_saved_project(id);

    let armed_id = egui::Id::new(("clip-studio-delete-armed", id));
    let include_id = egui::Id::new(("clip-studio-delete-companion", id));
    let mut armed = context.data(|data| data.get_temp::<bool>(armed_id).unwrap_or(false));
    let mut include_companion =
        context.data(|data| data.get_temp::<bool>(include_id).unwrap_or(true));

    let mut cancel = false;
    let mut remove = false;
    let mut arm = false;
    let mut delete = false;

    let response = dialog_modal(context, "clip-studio-delete-dialog", DIALOG_WIDTH, |ui| {
        dialog_header(
            ui,
            if file_missing {
                "Remove missing recording?"
            } else if armed {
                "Delete from disk?"
            } else {
                "Remove or delete recording?"
            },
            if file_missing {
                "The video file is already missing. Its library entry can be removed."
            } else if armed {
                "The files move to the Recycle Bin. This can be undone from Windows."
            } else {
                "Remove only hides it here. Delete removes the files from disk."
            },
        );
        ui.label(
            RichText::new(format!("“{title}”"))
                .font(theme::semibold(theme::SIZE_BODY))
                .color(theme::TEXT),
        );
        ui.add_space(theme::S2);
        dialog_field_label(ui, "Files");
        if let Some(path) = &video_path {
            dialog_note(
                ui,
                &if file_missing {
                    format!("Video (missing): {}", path.display())
                } else {
                    format!("Video: {}", path.display())
                },
            );
        }
        if let Some(companion) = &companion {
            ui.horizontal(|ui| {
                ui.checkbox(&mut include_companion, "Delete companion audio too");
                ui.label(theme::small_text(companion.kind.label()));
            });
            dialog_note(ui, &format!("Audio: {}", companion.path.display()));
        }
        ui.add_space(theme::S2);
        if has_edit {
            ui.label(
                RichText::new("A saved edit exists for this recording. It stays saved.")
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            );
        }
        if !armed {
            ui.label(theme::small_text(
                "Remove from library keeps the file, its saved edit, favorites and upload state.",
            ));
        } else if !file_missing {
            ui.label(
                RichText::new("Confirm to move the listed files to the Recycle Bin.")
                    .font(theme::small())
                    .color(theme::DANGER),
            );
        }
        dialog_actions(ui, |ui| {
            if armed {
                let label = if file_missing {
                    "Remove missing entry"
                } else {
                    "Move to Recycle Bin"
                };
                if dialog_danger_button(ui, label).clicked() {
                    delete = true;
                }
                if dialog_secondary_button(ui, "Back").clicked() {
                    cancel = true;
                }
            } else {
                if dialog_danger_button(ui, "Delete from disk…").clicked() {
                    arm = true;
                }
                if dialog_secondary_button(ui, "Remove from library").clicked() {
                    remove = true;
                }
                if dialog_secondary_button(ui, "Cancel").clicked() {
                    cancel = true;
                }
            }
        });
    });

    if response.should_close() {
        cancel = true;
    }
    if arm {
        armed = true;
    }
    if cancel {
        armed = false;
        studio.confirm_delete = None;
    } else if remove {
        armed = false;
        studio.confirm_delete = None;
        studio.remove_from_library(id);
    } else if delete {
        armed = false;
        studio.confirm_delete = None;
        studio.delete_recording(id, include_companion);
    }
    context.data_mut(|data| {
        if armed {
            data.insert_temp(armed_id, true);
        } else {
            data.remove::<bool>(armed_id);
        }
        if include_companion {
            data.insert_temp(include_id, true);
        } else {
            data.insert_temp(include_id, false);
        }
    });
}

fn start_new_edit_confirmation(studio: &mut Studio, context: &egui::Context) {
    let title = studio
        .editor_clip()
        .map_or("the original recording", |clip| clip.title.as_str())
        .to_owned();
    let other_recordings = studio.added_recording_count();
    let mut cancel = false;
    let mut start = false;

    let response = dialog_modal(context, "clip-studio-new-edit-dialog", DIALOG_WIDTH, |ui| {
        dialog_header(
            ui,
            "Start new edit?",
            "Clears this edit and restores the complete original recording.",
        );
        ui.label(
            RichText::new(format!("“{title}”"))
                .font(theme::semibold(theme::SIZE_BODY))
                .color(theme::TEXT),
        );
        ui.label(theme::muted_text(
                "Trims, splits, gaps, crop and transform, speed, blur, text and audio changes are cleared.",
            ));
        if other_recordings > 0 {
            ui.label(theme::muted_text(format!(
                    "This edit also contains clips from {other_recordings} other recording{}. Starting a new edit removes those added clips from this edit.",
                    if other_recordings == 1 { "" } else { "s" }
                )));
        }
        ui.label(theme::muted_text(
                "The recording files and other saved drafts stay untouched. Use Undo to restore this edit.",
            ));
        dialog_actions(ui, |ui| {
            if dialog_primary_button(ui, "Start new edit").clicked() {
                start = true;
            }
            if dialog_secondary_button(ui, "Cancel").clicked() {
                cancel = true;
            }
        });
    });

    if response.should_close() {
        cancel = true;
    }
    if start {
        studio.confirm_start_new_edit = false;
        if let Err(error) = studio.start_new_edit() {
            studio.set_error(error);
        }
    } else if cancel {
        studio.confirm_start_new_edit = false;
    }
}

fn rename_dialog(studio: &mut Studio, context: &egui::Context) {
    let mut rename = false;
    let mut cancel = false;

    let response = dialog_modal(context, "clip-studio-rename-dialog", DIALOG_WIDTH, |ui| {
        dialog_header(
            ui,
            "Rename recording",
            if studio.rename_also_file {
                "Renames the video file on disk."
            } else {
                "Changes only the name shown in Clip Studio. The file keeps its name."
            },
        );
        dialog_field_label(ui, "Name");
        let edit = ui.add_sized(
            [ui.available_width(), theme::H],
            egui::TextEdit::singleline(&mut studio.rename_text)
                .hint_text("Recording name")
                .margin(Vec2::new(8.0, 5.0)),
        );
        if !edit.has_focus() {
            edit.request_focus();
        }
        if edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            rename = true;
        }
        ui.add_space(theme::S2);
        ui.checkbox(&mut studio.rename_also_file, "Also rename the file on disk");
        if studio.rename_also_file {
            ui.label(theme::small_text(
                "The video keeps its extension. A companion microphone file is renamed too only when its name derives from the video name.",
            ));
        }
        ui.label(theme::small_text(
            "Enter renames · Esc cancels. The extension is added when omitted.",
        ));
        dialog_actions(ui, |ui| {
            if dialog_primary_button(ui, "Rename").clicked() {
                rename = true;
            }
            if dialog_secondary_button(ui, "Cancel").clicked() {
                cancel = true;
            }
        });
    });

    if response.should_close() {
        cancel = true;
    }
    if rename {
        studio.apply_rename();
    } else if cancel {
        studio.rename_target = None;
        studio.rename_also_file = false;
    }
}

fn share_dialog(studio: &mut Studio, context: &egui::Context) {
    let Some(mut confirmation) = studio.share_confirmation.take() else {
        return;
    };

    if !confirmation.game_explicit {
        confirmation.game = confirmation
            .game_id
            .and_then(|id| {
                studio
                    .fireshare_games
                    .iter()
                    .find(|(game_id, _)| i64::try_from(*game_id).ok() == Some(id))
                    .map(|(_, name)| name.clone())
            })
            .unwrap_or_default();
    }

    let source_info = studio
        .editor_clip()
        .filter(|clip| clip.id == confirmation.clip_id)
        .map(|clip| (clip.width, clip.height, clip.fps, clip.subtitle()));
    let clip_exists = source_info.is_some();
    let source_dimensions = source_info.as_ref().and_then(|(width, height, fps, _)| {
        (*width > 0 && *height > 0).then_some((*width, *height, *fps))
    });
    let source_summary = source_info
        .as_ref()
        .map(|(_, _, _, subtitle)| subtitle.clone())
        .or_else(|| {
            let details = confirmation.details.trim();
            (!details.is_empty()).then(|| details.to_owned())
        });
    let folders = studio.fireshare_folders.clone();
    let games = studio.fireshare_games.clone();
    let tags = studio.fireshare_tags.clone();
    let custom_presets = studio.preferences.custom_presets.clone();
    let server_label = if studio.preferences.fireshare_url.trim().is_empty() {
        "Not configured".to_owned()
    } else {
        studio.preferences.fireshare_url.clone()
    };
    let destination_id = egui::Id::new(SHARE_DESTINATION_ID);
    let clip_key = confirmation.clip_id.clone();
    let stored_destination =
        context.data(|data| data.get_temp::<(String, DeliveryOption)>(destination_id));
    let mut delivery = match stored_destination {
        Some((clip_id, delivery)) if clip_id == clip_key => delivery,
        _ => DeliveryOption::SaveAndShare,
    };
    let mut confirmed = None;
    let mut cancelled = false;
    let mut preview = false;

    let response = dialog_modal(
        context,
        "clip-studio-share-dialog",
        SHARE_DIALOG_WIDTH,
        |ui| {
            dialog_header(
                ui,
                "Export & Share",
                source_summary
                    .as_deref()
                    .unwrap_or("Choose the output quality and delivery."),
            );
            let body = egui::ScrollArea::vertical()
                .id_salt("clip-studio-share-body")
                .max_height(SHARE_BODY_MAX_HEIGHT)
                .auto_shrink([false, true]);
            let body = match qa_share_scroll() {
                Some(offset) => body.vertical_scroll_offset(offset),
                None => body,
            };
            body.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    share_quality_controls(
                        ui,
                        &mut confirmation.options,
                        source_dimensions,
                        &custom_presets,
                    );

                    ui.add_space(theme::S3);
                    theme::divider(ui);
                    ui.add_space(theme::S2);
                    dialog_field_label(ui, "Recording name");
                    ui.add(
                        egui::TextEdit::singleline(&mut confirmation.title)
                            .hint_text("Use recording title")
                            .desired_width(ui.available_width())
                            .margin(Vec2::new(8.0, 5.0)),
                    );

                    ui.add_space(theme::S3);
                    theme::divider(ui);
                    ui.add_space(theme::S2);
                    dialog_field_label(ui, "Deliver to");
                    ui.add_space(theme::S1);
                    if choice_row(
                        ui,
                        delivery == DeliveryOption::SaveToDisk,
                        "Save to disk",
                        Some("Your output folder"),
                        Some("Keeps the clip local. Nothing is uploaded."),
                    ) {
                        delivery = DeliveryOption::SaveToDisk;
                    }
                    ui.add_space(theme::S1);
                    if choice_row(
                        ui,
                        delivery == DeliveryOption::SaveAndShare,
                        "Save and share to Fireshare",
                        Some("Server link"),
                        Some("Keeps the export and uploads a copy to Fireshare."),
                    ) {
                        delivery = DeliveryOption::SaveAndShare;
                    }
                    ui.add_space(theme::S1);
                    if choice_row(
                        ui,
                        delivery == DeliveryOption::ShareOnly,
                        "Share to Fireshare only",
                        Some("No local copy"),
                        Some("Uploads a temporary export and removes it after the upload."),
                    ) {
                        delivery = DeliveryOption::ShareOnly;
                    }

                    if delivery.is_upload() {
                        ui.add_space(theme::S2);
                        theme::detail_row(ui, "Server", &server_label);
                        if delivery == DeliveryOption::ShareOnly {
                            ui.label(theme::small_text(
                                "Renders a temporary copy in Clip Studio's data folder, uploads it, then removes it. The original recording is never deleted.",
                            ));
                        }
                        share_delivery_controls(
                            ui,
                            ShareDeliveryFields {
                                folder: &mut confirmation.folder,
                                game_id: &mut confirmation.game_id,
                                game: &mut confirmation.game,
                                game_explicit: &mut confirmation.game_explicit,
                                tag_ids: &mut confirmation.tag_ids,
                            },
                            &folders,
                            &games,
                            &tags,
                        );
                    }

                    ui.add_space(theme::S2);
                    theme::disclosure(ui, "clip-studio-share-advanced", "Advanced", false, |ui| {
                        share_encoding_controls(
                            ui,
                            &mut confirmation.options.codec,
                            &mut confirmation.options.quality,
                        );
                    });

                    if !clip_exists {
                        ui.add_space(theme::S2);
                        ui.label(
                            RichText::new("The selected recording is no longer in the library.")
                                .font(theme::small())
                                .color(theme::DANGER),
                        );
                    }
                });
            dialog_actions(ui, |ui| {
                let primary_label = if delivery.is_upload() {
                    "Export & Share"
                } else {
                    "Export"
                };
                if dialog_primary_button(ui, primary_label).clicked() {
                    confirmed = Some(delivery);
                }
                if dialog_secondary_button(ui, "Cancel").clicked() {
                    cancelled = true;
                }
                if theme::ghost_button(ui, "Preview preset").clicked() {
                    preview = true;
                }
            });
        },
    );

    context.data_mut(|data| {
        data.insert_temp(destination_id, (clip_key, delivery));
    });
    if response.should_close() {
        cancelled = true;
    }
    if let Some(delivery) = confirmed {
        studio.set_preview_export_options(&confirmation.options);
        studio.confirm_configured_export(confirmation, delivery);
    } else if preview {
        studio.set_preview_export_options(&confirmation.options);
    } else if cancelled {
        studio.set_status("Export closed".to_owned());
    } else {
        studio.share_confirmation = Some(confirmation);
    }
}

fn share_quality_controls(
    ui: &mut egui::Ui,
    options: &mut ExportOptions,
    source: Option<(u32, u32, f64)>,
    custom_presets: &[CustomPreset],
) {
    dialog_field_label(ui, "Preset");
    ui.add_space(theme::S1);
    for id in [
        "original", "1440p60", "1440p30", "1080p60", "1080p30", "720p60", "720p30", "custom",
    ] {
        let meta = if id == "original" {
            source
                .map(|(width, height, _)| format!("{width}×{height}"))
                .unwrap_or_else(|| "Source".to_owned())
        } else {
            share_preset_meta(id).to_owned()
        };
        if choice_row(
            ui,
            options.preset == id,
            preset_label(id),
            Some(&meta),
            None,
        ) {
            options.preset = id.to_owned();
        }
    }
    for preset in custom_presets {
        let selected = options.preset == "custom"
            && options.width == preset.width
            && options.height == preset.height
            && (options.fps - preset.fps).abs() < 0.001;
        let meta = format!("{}×{} · {:.0} fps", preset.width, preset.height, preset.fps);
        if choice_row(ui, selected, &preset.name, Some(&meta), None) {
            options.preset = "custom".to_owned();
            options.width = preset.width;
            options.height = preset.height;
            options.fps = preset.fps;
            options.codec.clone_from(&preset.codec);
            options.quality.clone_from(&preset.quality);
        }
    }
    if options.preset == "custom" {
        ui.add_space(theme::S2);
        dialog_field_label(ui, "Size");
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::DragValue::new(&mut options.width)
                    .range(16..=7680)
                    .prefix("W "),
            );
            ui.add(
                egui::DragValue::new(&mut options.height)
                    .range(16..=4320)
                    .prefix("H "),
            );
            ui.add(
                egui::DragValue::new(&mut options.fps)
                    .range(1.0..=240.0)
                    .suffix(" fps"),
            );
        });
        dialog_note(ui, "Set the output size and frame rate for this export.");
    }
    ui.add_space(theme::S2);
    ui.label(theme::small_text(export_summary(options, source)));
    let note = match options.preset.as_str() {
        "original" => "Uses the source resolution and frame rate.",
        "custom" => "Output limits never upscale or retime the source.",
        _ => "Higher frame rates need matching source footage.",
    };
    ui.label(theme::small_text(note)).on_hover_text(
        "Preset dimensions are output limits. Upscaling and frame duplication stay off, so lower-resolution or lower-frame-rate sources are not enlarged or retimed.",
    );
}

fn share_preset_meta(id: &str) -> &'static str {
    match id {
        "1440p60" => "2560×1440 · 60 fps",
        "1440p30" => "2560×1440 · 30 fps",
        "1080p60" => "1920×1080 · 60 fps",
        "1080p30" => "1920×1080 · 30 fps",
        "720p60" => "1280×720 · 60 fps",
        "720p30" => "1280×720 · 30 fps",
        "custom" => "Your size",
        _ => "Source size",
    }
}

fn export_summary(options: &ExportOptions, source: Option<(u32, u32, f64)>) -> String {
    let mut parts = Vec::new();
    if let Some((width, height, fps)) = target_dimensions(options, source) {
        parts.push(format!("{width}×{height}"));
        if fps > 0.0 {
            parts.push(format!("{fps:.0} fps"));
        }
    } else {
        parts.push("Source resolution".to_owned());
    }
    parts.push(codec_label(&options.codec).to_owned());
    parts.join(" · ")
}

fn target_dimensions(
    options: &ExportOptions,
    source: Option<(u32, u32, f64)>,
) -> Option<(u32, u32, f64)> {
    match options.preset.as_str() {
        "original" => source,
        "1440p60" => Some((2560, 1440, 60.0)),
        "1440p30" => Some((2560, 1440, 30.0)),
        "1080p60" => Some((1920, 1080, 60.0)),
        "1080p30" => Some((1920, 1080, 30.0)),
        "720p60" => Some((1280, 720, 60.0)),
        "720p30" => Some((1280, 720, 30.0)),
        "custom" => Some((options.width.max(1), options.height.max(1), options.fps)),
        _ => None,
    }
}

fn share_encoding_controls(ui: &mut egui::Ui, codec: &mut String, quality: &mut String) {
    let field_width = ((ui.available_width() - 8.0) / 2.0).max(120.0);
    ui.horizontal_wrapped(|ui| {
        ui.vertical(|ui| {
            dialog_field_label(ui, "Codec");
            egui::ComboBox::from_id_salt("share-codec")
                .selected_text(codec_label(codec))
                .width(field_width)
                .show_ui(ui, |ui| {
                    for (value, name) in [("h264", "H.264"), ("hevc", "HEVC"), ("av1", "AV1")] {
                        ui.selectable_value(codec, value.to_owned(), name);
                    }
                });
        });
        ui.vertical(|ui| {
            dialog_field_label(ui, "Encoding quality");
            egui::ComboBox::from_id_salt("share-encode-quality")
                .selected_text(encode_quality_label(quality))
                .width(field_width)
                .show_ui(ui, |ui| {
                    for (value, name) in [
                        ("balanced", "Balanced"),
                        ("high", "High quality"),
                        ("smaller", "Smaller file"),
                    ] {
                        ui.selectable_value(quality, value.to_owned(), name);
                    }
                });
        });
    });
    ui.add_space(theme::S1);
    dialog_note(ui, encode_quality_note(quality));
}

struct ShareDeliveryFields<'a> {
    folder: &'a mut String,
    game_id: &'a mut Option<i64>,
    game: &'a mut String,
    game_explicit: &'a mut bool,
    tag_ids: &'a mut Vec<i64>,
}

fn share_delivery_controls(
    ui: &mut egui::Ui,
    fields: ShareDeliveryFields<'_>,
    folders: &[String],
    games: &[(u64, String)],
    tags: &[(u64, String)],
) {
    let ShareDeliveryFields {
        folder,
        game_id,
        game,
        game_explicit,
        tag_ids,
    } = fields;
    ui.add_space(theme::S2);
    dialog_field_label(ui, "Server folder");
    ui.horizontal(|ui| {
        let folder_width = (ui.available_width() - 112.0).max(120.0);
        ui.add(
            egui::TextEdit::singleline(folder)
                .hint_text("Server default")
                .desired_width(folder_width)
                .margin(Vec2::new(7.0, 4.0)),
        );
        egui::ComboBox::from_id_salt("share-folder")
            .selected_text(if folder.trim().is_empty() {
                "Choose folder"
            } else {
                "Server folder"
            })
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(folder.is_empty(), "Server default")
                    .clicked()
                {
                    folder.clear();
                }
                for candidate in folders {
                    if ui
                        .selectable_label(folder == candidate, candidate)
                        .clicked()
                    {
                        folder.clone_from(candidate);
                    }
                }
            });
    });

    ui.add_space(theme::S2);
    dialog_field_label(ui, "Game");
    let game_width = ui.available_width();
    if ui
        .add(
            egui::TextEdit::singleline(game)
                .hint_text("Optional game name")
                .desired_width(game_width)
                .margin(Vec2::new(8.0, 5.0)),
        )
        .changed()
    {
        *game_id = None;
        *game_explicit = true;
    }
    egui::ComboBox::from_id_salt("share-game")
        .selected_text(if game.trim().is_empty() {
            "(No game)"
        } else {
            game.as_str()
        })
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(game.trim().is_empty(), "(No game)")
                .clicked()
            {
                *game_id = None;
                game.clear();
                *game_explicit = true;
            }
            if game_id.is_some()
                && ui
                    .selectable_label(false, "Use custom game name above")
                    .clicked()
            {
                *game_id = None;
                *game_explicit = true;
            }
            for (id, name) in games {
                let Some(id) = i64::try_from(*id).ok() else {
                    continue;
                };
                if ui.selectable_label(*game_id == Some(id), name).clicked() {
                    *game_id = Some(id);
                    game.clone_from(name);
                    *game_explicit = false;
                }
            }
        });

    if !tags.is_empty() {
        ui.add_space(theme::S2);
        dialog_field_label(ui, "Tags");
        ui.horizontal_wrapped(|ui| {
            for (id, name) in tags {
                let Some(id) = i64::try_from(*id).ok() else {
                    continue;
                };
                let mut selected = tag_ids.contains(&id);
                if ui.checkbox(&mut selected, name).changed() {
                    if selected {
                        tag_ids.push(id);
                    } else {
                        tag_ids.retain(|selected| *selected != id);
                    }
                    tag_ids.sort_unstable();
                    tag_ids.dedup();
                }
            }
        });
    }
}

fn dialog_modal(
    context: &egui::Context,
    id: &str,
    width: f32,
    contents: impl FnOnce(&mut egui::Ui),
) -> egui::ModalResponse<()> {
    let content_width = context.content_rect().width();
    let width = width.min((content_width - 32.0).max(280.0));
    egui::Modal::new(egui::Id::new(id))
        .backdrop_color(Color32::from_black_alpha(160))
        .frame(theme::dialog_frame())
        .show(context, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            contents(ui);
        })
}

fn dialog_header(ui: &mut egui::Ui, title: &str, description: &str) {
    ui.label(
        RichText::new(title)
            .font(theme::semibold(18.0))
            .color(theme::TEXT),
    );
    if !description.is_empty() {
        ui.add_space(2.0);
        ui.label(theme::muted_text(description));
    }
    ui.add_space(theme::S4);
}

fn dialog_field_label(ui: &mut egui::Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .font(theme::semibold(theme::SIZE_SMALL))
            .color(theme::TEXT),
    );
}

fn dialog_note(ui: &mut egui::Ui, text: &str) {
    ui.label(theme::small_text(text));
}

fn dialog_actions(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(theme::S4);
    theme::divider(ui);
    ui.add_space(theme::S2);
    ui.with_layout(Layout::right_to_left(Align::Center), contents);
}

/// Full-width selectable row used for presets and delivery destinations.
/// Returns true when the row was clicked.
fn choice_row(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    meta: Option<&str>,
    note: Option<&str>,
) -> bool {
    let height = if note.is_some() { 46.0 } else { 34.0 };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::RadioButton, enabled, selected, label)
    });
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
        let label_y = if note.is_some() {
            rect.top() + 15.0
        } else {
            rect.center().y
        };
        let label_x = if selected {
            theme::paint_icon(
                ui.painter(),
                egui::pos2(rect.left() + 12.0, label_y),
                icons::CHECK,
                14.0,
                theme::ACCENT,
            );
            30.0
        } else {
            12.0
        };
        ui.painter().text(
            egui::pos2(rect.left() + label_x, label_y),
            Align2::LEFT_CENTER,
            label,
            if selected {
                theme::semibold(theme::SIZE_BODY)
            } else {
                theme::body()
            },
            theme::TEXT,
        );
        if let Some(meta) = meta {
            ui.painter().text(
                egui::pos2(rect.right() - 12.0, label_y),
                Align2::RIGHT_CENTER,
                meta,
                theme::small(),
                theme::TEXT_MUTED,
            );
        }
        if let Some(note) = note {
            ui.painter().text(
                egui::pos2(rect.left() + label_x, rect.top() + 31.0),
                Align2::LEFT_CENTER,
                note,
                theme::small(),
                theme::TEXT_MUTED,
            );
        }
        theme::focus_ring(ui, &response);
    }
    response.clicked()
}

fn dialog_primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    theme::primary_button(ui, label)
}

fn dialog_secondary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    theme::secondary_button(ui, label)
}

fn dialog_danger_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    theme::danger_button(ui, label)
}

fn codec_label(codec: &str) -> &'static str {
    match codec {
        "hevc" => "HEVC",
        "av1" => "AV1",
        _ => "H.264",
    }
}

fn encode_quality_label(quality: &str) -> &'static str {
    match quality {
        "high" => "High quality",
        "smaller" => "Smaller file",
        _ => "Balanced",
    }
}

fn encode_quality_note(quality: &str) -> &'static str {
    match quality {
        "high" => "Keeps more detail and uses a larger file.",
        "smaller" => "Reduces file size with lighter encoding detail.",
        _ => "Balances detail and file size.",
    }
}

/// QA-only: fixed scroll offset for the share dialog body so a screenshot
/// harness can capture the delivery section. `None` in normal use.
fn qa_share_scroll() -> Option<f32> {
    static OFFSET: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        std::env::var("NOISETOGGLE_CLIP_STUDIO_QA_SHARE_SCROLL")
            .ok()
            .and_then(|value| value.parse().ok())
    })
}
