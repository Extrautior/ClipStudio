use super::icons;
use super::theme;
use super::*;
use crate::app::{ExportDisposition, UploadView, format_bytes};
use app_update::{InstallMode, UpdateStatus};
use eframe::egui::vec2;
use noisetoggle_clip_studio::media_install;
use noisetoggle_clip_studio::queue::JobStage;
use noisetoggle_clip_studio::updates;
use std::path::PathBuf;

const SETTINGS_CATEGORY_ID: &str = "clip-studio-settings-category";
const SETTINGS_CONTENT_WIDTH: f32 = 640.0;
const UPLOAD_STATE_WIDTH: f32 = 260.0;
const CLEANUP_CONFIRM_ID: &str = "clip-studio-cleanup-retained";
const CLEAR_HISTORY_CONFIRM_ID: &str = "clip-studio-clear-history";

// ------------------------------------------------------------------ uploads --

pub(super) fn uploads(studio: &mut Studio, context: &egui::Context) {
    upload_confirmations(studio, context);
    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(24, 20)),
        )
        .show(context, |ui| {
            let jobs = studio.upload_views();
            let count = jobs.len();
            let shared_count = studio.completed_shares().len();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Uploads")
                        .font(theme::semibold(theme::SIZE_TITLE))
                        .color(theme::TEXT),
                );
                if count > 0 {
                    ui.add_space(theme::S1);
                    let mut summary =
                        format!("{count} {}", if count == 1 { "upload" } else { "uploads" });
                    if shared_count > 0 {
                        summary.push_str(&format!(" · {shared_count} shared"));
                    }
                    ui.label(theme::small_text(summary));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    upload_page_actions(studio, ui, context);
                });
            });
            ui.add_space(2.0);
            ui.label(theme::small_text(
                "Rendering, Fireshare transfers and server-side processing.",
            ));
            ui.add_space(theme::S4);

            if let Some(pending) = studio.pending_original_upload.clone() {
                original_upload_choice(studio, ui, &pending);
                ui.add_space(theme::S3);
            }

            if jobs.is_empty() {
                theme::empty_state(
                    ui,
                    icons::CLOUD_ARROW_UP,
                    "No uploads yet",
                    "Use Export & Share in the editor, or Upload original from the library. Share-only uploads never keep a local copy.",
                    None,
                );
                return;
            }

            // The queue keeps the originating recording id, so a row can show
            // that recording's cached thumbnail when one has been decoded.
            let clip_ids = studio
                .upload_jobs
                .iter()
                .map(|job| {
                    job.request.source_clip_id.clone().or_else(|| {
                        studio
                            .clips
                            .iter()
                            .find(|clip| clip.path == job.request.source_path)
                            .map(|clip| clip.id.clone())
                    })
                })
                .collect::<Vec<_>>();
            for clip_id in clip_ids.iter().flatten() {
                if let Some(clip) = studio
                    .clips
                    .iter()
                    .find(|clip| clip.id == *clip_id)
                    .cloned()
                {
                    studio.request_thumbnail(&clip);
                }
            }

            egui::ScrollArea::vertical()
                .id_salt("clip-studio-uploads-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (job, clip_id) in jobs.iter().zip(clip_ids.iter()) {
                        upload_row(studio, ui, job, clip_id.as_deref());
                    }
                });
        });
}

fn upload_page_actions(studio: &mut Studio, ui: &mut egui::Ui, context: &egui::Context) {
    let retained = studio.retained_export_count();
    let completed = studio.completed_upload_count();
    if completed > 0 && theme::ghost_button(ui, "Clear completed").clicked() {
        let id = egui::Id::new(CLEAR_HISTORY_CONFIRM_ID);
        context.data_mut(|data| data.insert_temp(id, true));
    }
    if retained > 0 {
        let label = format!(
            "Clean up retained export{}",
            if retained == 1 { "" } else { "s" }
        );
        if theme::secondary_button(ui, &label).clicked() {
            let id = egui::Id::new(CLEANUP_CONFIRM_ID);
            context.data_mut(|data| data.insert_temp(id, true));
        }
    }
}

fn upload_confirmations(studio: &mut Studio, context: &egui::Context) {
    let cleanup_id = egui::Id::new(CLEANUP_CONFIRM_ID);
    let cleanup = context
        .data(|data| data.get_temp::<bool>(cleanup_id))
        .unwrap_or(false);
    if cleanup {
        let retained = studio.retained_export_count();
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(cleanup_id.with("modal"))
            .backdrop_color(Color32::from_black_alpha(150))
            .frame(theme::dialog_frame())
            .show(context, |ui| {
                ui.set_width(400.0);
                ui.label(
                    RichText::new("Clean up retained exports?")
                        .font(theme::semibold(18.0))
                        .color(theme::TEXT),
                );
                ui.add_space(4.0);
                ui.label(theme::muted_text(format!(
                    "Removes {retained} temporary export{} that Clip Studio created for failed or cancelled uploads. Original recordings, saved exports and microphone files are never touched.",
                    if retained == 1 { "" } else { "s" }
                )));
                ui.add_space(theme::S4);
                theme::divider(ui);
                ui.add_space(theme::S2);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::danger_button(ui, "Remove temporary exports").clicked() {
                        confirm = true;
                    }
                    if theme::secondary_button(ui, "Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            studio.cleanup_retained_exports();
        }
        if confirm || cancel || context.input(|input| input.key_pressed(egui::Key::Escape)) {
            context.data_mut(|data| data.remove::<bool>(cleanup_id));
            if confirm {
                context.data_mut(|data| data.remove::<bool>(cleanup_id));
            }
        }
    }

    let clear_id = egui::Id::new(CLEAR_HISTORY_CONFIRM_ID);
    let clear = context
        .data(|data| data.get_temp::<bool>(clear_id))
        .unwrap_or(false);
    if clear {
        let completed = studio.completed_upload_count();
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(clear_id.with("modal"))
            .backdrop_color(Color32::from_black_alpha(150))
            .frame(theme::dialog_frame())
            .show(context, |ui| {
                ui.set_width(400.0);
                ui.label(
                    RichText::new("Clear completed uploads?")
                        .font(theme::semibold(18.0))
                        .color(theme::TEXT),
                );
                ui.add_space(4.0);
                ui.label(theme::muted_text(format!(
                    "Removes {completed} completed row{} from the history. Share links stay saved and no files are deleted.",
                    if completed == 1 { "" } else { "s" }
                )));
                ui.add_space(theme::S4);
                theme::divider(ui);
                ui.add_space(theme::S2);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::danger_button(ui, "Clear history").clicked() {
                        confirm = true;
                    }
                    if theme::secondary_button(ui, "Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            studio.clear_completed_uploads();
        }
        if confirm || cancel || context.input(|input| input.key_pressed(egui::Key::Escape)) {
            context.data_mut(|data| data.remove::<bool>(clear_id));
        }
    }
}

fn original_upload_choice(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    pending: &crate::app::PendingOriginalUpload,
) {
    Frame::new()
        .fill(theme::PANEL)
        .corner_radius(egui::CornerRadius::same(theme::R_LG))
        .inner_margin(Margin::same(theme::S4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(theme::icon(icons::MICROPHONE, 16.0).color(theme::TEXT_MUTED));
                ui.label(
                    RichText::new(format!("Upload “{}”", pending.title))
                        .font(theme::semibold(theme::SIZE_BODY))
                        .color(theme::TEXT),
                );
            });
            ui.add_space(theme::S1);
            ui.label(theme::small_text(format!(
                "A separate microphone recording was found: {}",
                pending
                    .companion
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| pending.companion.display().to_string())
            )));
            ui.add_space(theme::S2);
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Upload original video only").clicked() {
                    studio.confirm_original_upload_without_microphone();
                }
                if theme::secondary_button(ui, "Upload with microphone").clicked() {
                    studio.confirm_original_upload_with_microphone();
                }
                if theme::ghost_button(ui, "Cancel").clicked() {
                    studio.cancel_original_upload_choice();
                }
            });
            ui.add_space(theme::S1);
            ui.label(theme::small_text(
                "Video only uploads the recording unchanged; the microphone file is not included. Upload with microphone creates a temporary combined copy once the combined-export update is available.",
            ));
        });
}

fn upload_row(studio: &mut Studio, ui: &mut egui::Ui, job: &UploadView, clip_id: Option<&str>) {
    let thumbnail = clip_id
        .and_then(|id| studio.thumbnails.get(id))
        .and_then(|slot| slot.texture.clone());
    let row_height = 66.0;
    let text_width = (ui.available_width() - UPLOAD_STATE_WIDTH - 96.0).max(140.0);

    ui.horizontal(|ui| {
        ui.set_min_height(row_height);
        upload_thumbnail(ui, thumbnail, vec2(72.0, 40.0));
        ui.add_space(theme::S3);
        ui.allocate_ui_with_layout(
            vec2(text_width, row_height),
            Layout::top_down(Align::Min),
            |ui| {
                ui.add_space(theme::S2);
                ui.add(
                    egui::Label::new(
                        RichText::new(&job.title)
                            .font(theme::semibold(theme::SIZE_BODY))
                            .color(theme::TEXT),
                    )
                    .truncate(),
                );
                ui.add_space(2.0);
                let mut meta = job.delivery.label().to_owned();
                if let Some(disposition) = job.export_disposition {
                    meta.push_str(match disposition {
                        ExportDisposition::Kept => " · Export kept",
                        ExportDisposition::Removed => " · Export removed",
                    });
                }
                ui.add(egui::Label::new(theme::small_text(meta)).truncate());
                ui.add_space(2.0);
                let detail_style = if job.error.is_some() {
                    theme::small_text(job.detail.as_str()).color(theme::DANGER)
                } else {
                    theme::small_text(job.detail.as_str())
                };
                ui.add(egui::Label::new(detail_style).truncate())
                    .on_hover_text(job.detail.as_str());
                if let Some(warning) = &job.cleanup_warning {
                    ui.add(
                        egui::Label::new(theme::small_text(warning.as_str()).color(theme::WARNING))
                            .truncate(),
                    )
                    .on_hover_text(warning.as_str());
                }
            },
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.allocate_ui_with_layout(
                vec2(UPLOAD_STATE_WIDTH, row_height),
                Layout::top_down(Align::Max),
                |ui| {
                    ui.add_space(theme::S2);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        upload_state(ui, job);
                    });
                    ui.add_space(theme::S1);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        upload_actions(studio, ui, job);
                    });
                },
            );
        });
    });
    ui.add_space(theme::S2);
    theme::divider(ui);
    ui.add_space(theme::S2);
}

fn upload_thumbnail(ui: &mut egui::Ui, texture: Option<egui::TextureHandle>, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(theme::R_SM), theme::FIELD);
    if let Some(texture) = texture {
        painter.image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        theme::paint_icon(
            painter,
            rect.center(),
            icons::FILE_VIDEO,
            16.0,
            theme::TEXT_FAINT,
        );
    }
}

fn upload_state(ui: &mut egui::Ui, job: &UploadView) {
    let label = job.stage_label;
    let paused = label == "Paused";
    let color = match job.stage {
        JobStage::Completed => theme::SUCCESS,
        JobStage::Failed => theme::DANGER,
        JobStage::Cancelled => theme::TEXT_MUTED,
        _ => theme::TEXT_MUTED,
    };
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).font(theme::small()).color(color));
        if job.stage == JobStage::Completed {
            ui.label(theme::icon(icons::CHECK_CIRCLE, 14.0).color(theme::SUCCESS));
        } else if job.stage == JobStage::Failed {
            ui.label(theme::icon(icons::WARNING_CIRCLE, 14.0).color(theme::DANGER));
        } else if job.stage == JobStage::Cancelled {
            ui.label(theme::icon(icons::PROHIBIT, 14.0).color(theme::TEXT_MUTED));
        } else if job.stage.is_active() && !paused {
            theme::spinner(ui, 13.0);
        }
    });
    if job.stage == JobStage::Uploading {
        if job.indeterminate {
            ui.horizontal(|ui| {
                theme::spinner(ui, 12.0);
                ui.label(theme::small_text("Waiting for size"));
            });
        } else {
            let percent = job.fraction * 100.0;
            ui.horizontal(|ui| {
                theme::progress_bar(ui, job.fraction, 132.0);
                ui.label(theme::small_text(format!("{percent:.0}%")));
            });
            ui.label(theme::small_text(format!(
                "{:.1} / {:.1} MB{}",
                job.bytes_sent as f64 / 1_048_576.0,
                job.total_bytes as f64 / 1_048_576.0,
                job.speed_bps.map_or(String::new(), |speed| format!(
                    " · {}/s",
                    format_bytes(speed)
                )),
            )));
        }
    } else if job.stage == JobStage::Rendering {
        let percent = job.fraction * 100.0;
        ui.horizontal(|ui| {
            theme::progress_bar(ui, job.fraction, 132.0);
            ui.label(theme::small_text(format!("{percent:.0}%")));
        });
    } else if job.stage == JobStage::Waiting {
        ui.label(theme::small_text("Server is processing"));
    } else if job.stage == JobStage::Preparing {
        ui.horizontal(|ui| {
            theme::spinner(ui, 12.0);
            ui.label(theme::small_text("Preparing upload"));
        });
    } else if job.stage == JobStage::Queued {
        ui.label(theme::small_text("Queued"));
    }
}

fn upload_actions(studio: &mut Studio, ui: &mut egui::Ui, job: &UploadView) {
    if job.can_cancel && theme::icon_button(ui, icons::X, "Cancel upload").clicked() {
        studio.cancel_upload_id(&job.id);
    }
    let more = theme::icon_button(ui, icons::DOTS_THREE, "Upload options");
    egui::Popup::menu(&more).width(230.0).show(|ui| {
        ui.set_min_width(230.0);
        if let Some(link) = &job.share_url {
            if theme::menu_item(ui, Some(icons::COPY), "Copy link", None).clicked() {
                ui.ctx().copy_text(link.clone());
            }
            if theme::menu_item(ui, Some(icons::ARROW_SQUARE_OUT), "Open link", None).clicked() {
                open_external_link(link);
            }
            if theme::menu_item(ui, Some(icons::COPY), "Copy title + link", None).clicked() {
                ui.ctx().copy_text(format!("{}\n{link}", job.title));
            }
        }
        if job.can_reveal
            && theme::menu_item(ui, Some(icons::FOLDER_OPEN), "Reveal retained export", None)
                .clicked()
        {
            studio.reveal_retained_export(&job.id);
        }
        if job.can_retry
            && theme::menu_item(ui, Some(icons::ARROWS_CLOCKWISE), "Retry upload", None).clicked()
        {
            studio.retry_upload_id(&job.id);
        }
        if job.can_pause && theme::menu_item(ui, Some(icons::PAUSE), "Pause upload", None).clicked()
        {
            studio.pause_upload_id(&job.id);
        }
        if job.can_resume
            && theme::menu_item(ui, Some(icons::PLAY), "Resume upload", None).clicked()
        {
            studio.resume_upload_id(&job.id);
        }
    });
    if job.share_url.is_some()
        && theme::icon_button(ui, icons::ARROW_SQUARE_OUT, "Open link").clicked()
        && let Some(link) = &job.share_url
    {
        open_external_link(link);
    }
    if job.can_retry && theme::icon_button(ui, icons::ARROWS_CLOCKWISE, "Retry upload").clicked() {
        studio.retry_upload_id(&job.id);
    }
    if let Some(disposition) = job.export_disposition {
        let (glyph, color) = match disposition {
            ExportDisposition::Kept => (icons::CLOUD_CHECK, theme::WARNING),
            ExportDisposition::Removed => (icons::CLOUD_CHECK, theme::SUCCESS),
        };
        ui.label(theme::icon(glyph, 14.0).color(color));
    }
}

// ----------------------------------------------------------------- settings --

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsCategory {
    General,
    RecordingFolders,
    Playback,
    Export,
    Fireshare,
    Advanced,
    Media,
    About,
}

impl SettingsCategory {
    const ALL: [SettingsCategory; 8] = [
        SettingsCategory::General,
        SettingsCategory::RecordingFolders,
        SettingsCategory::Playback,
        SettingsCategory::Export,
        SettingsCategory::Fireshare,
        SettingsCategory::Advanced,
        SettingsCategory::Media,
        SettingsCategory::About,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsCategory::General => "General",
            SettingsCategory::RecordingFolders => "Recording folders",
            SettingsCategory::Playback => "Playback",
            SettingsCategory::Export => "Export",
            SettingsCategory::Fireshare => "Fireshare",
            SettingsCategory::Advanced => "Advanced",
            SettingsCategory::Media => "Media components",
            SettingsCategory::About => "About & Updates",
        }
    }

    fn description(self) -> &'static str {
        match self {
            SettingsCategory::General => "Shortcuts and everyday preferences.",
            SettingsCategory::RecordingFolders => "Where recordings are discovered.",
            SettingsCategory::Playback => "Preview decoding and the thumbnail cache.",
            SettingsCategory::Export => "Defaults for clips you export or share.",
            SettingsCategory::Fireshare => "Upload server, defaults and transfer settings.",
            SettingsCategory::Advanced => "Encoder selection and hardware verification.",
            SettingsCategory::Media => "FFmpeg, FFprobe and mpv used for video.",
            SettingsCategory::About => "Installed version, updates and release notes.",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            SettingsCategory::General => icons::GEAR_SIX,
            SettingsCategory::RecordingFolders => icons::FOLDER,
            SettingsCategory::Playback => icons::PLAY_CIRCLE,
            SettingsCategory::Export => icons::EXPORT,
            SettingsCategory::Fireshare => icons::CLOUD_ARROW_UP,
            SettingsCategory::Advanced => icons::SLIDERS,
            SettingsCategory::Media => icons::DOWNLOAD_SIMPLE,
            SettingsCategory::About => icons::INFO,
        }
    }
}

/// QA-only entry point for screenshot automation.
pub(super) fn open_settings_about(context: &egui::Context) {
    context.data_mut(|data| {
        data.insert_persisted(egui::Id::new(SETTINGS_CATEGORY_ID), SettingsCategory::About)
    });
}

pub(super) fn settings(studio: &mut Studio, context: &egui::Context) {
    let category_id = egui::Id::new(SETTINGS_CATEGORY_ID);
    let mut category = context.data_mut(|data| {
        data.get_persisted::<SettingsCategory>(category_id)
            .unwrap_or(SettingsCategory::General)
    });

    settings_footer(studio, context);

    let mut chosen = category;
    egui::SidePanel::left("clip-studio-settings-categories")
        .resizable(false)
        .exact_width(200.0)
        .frame(
            Frame::new()
                .fill(theme::PANEL)
                .inner_margin(Margin::same(theme::S3 as i8)),
        )
        .show(context, |ui| {
            ui.add_space(theme::S2);
            for option in SettingsCategory::ALL {
                if settings_category_row(ui, option == category, option.icon(), option.label())
                    .clicked()
                {
                    chosen = option;
                }
            }
        });
    if chosen != category {
        category = chosen;
        context.data_mut(|data| data.insert_persisted(category_id, category));
    }

    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(24, 20)),
        )
        .show(context, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("clip-studio-settings-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(SETTINGS_CONTENT_WIDTH);
                    ui.label(
                        RichText::new(category.label())
                            .font(theme::semibold(theme::SIZE_TITLE))
                            .color(theme::TEXT),
                    );
                    ui.add_space(2.0);
                    ui.label(theme::small_text(category.description()));
                    ui.add_space(theme::S4);
                    match category {
                        SettingsCategory::General => settings_general(studio, ui),
                        SettingsCategory::RecordingFolders => {
                            settings_recording_folders(studio, ui)
                        }
                        SettingsCategory::Playback => settings_playback(studio, ui),
                        SettingsCategory::Export => settings_export(studio, ui),
                        SettingsCategory::Fireshare => settings_fireshare(studio, ui),
                        SettingsCategory::Advanced => settings_advanced(studio, ui),
                        SettingsCategory::Media => settings_media(studio, ui),
                        SettingsCategory::About => settings_about(studio, ui),
                    }
                    ui.add_space(theme::S5);
                });
        });
}

fn settings_footer(studio: &mut Studio, context: &egui::Context) {
    egui::TopBottomPanel::bottom("clip-studio-settings-footer")
        .frame(
            Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(24, 12)),
        )
        .show(context, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::primary_button(ui, "Save settings").clicked() {
                    match studio.save_preferences() {
                        Ok(()) => {
                            studio.set_success("Settings saved".to_owned());
                            studio.apply_upload_settings();
                        }
                        Err(error) => studio.set_error(error),
                    }
                }
            });
        });
}

fn settings_category_row(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    label: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, label)
    });
    if ui.is_rect_visible(rect) {
        let fill = if response.is_pointer_button_down_on() || selected {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
        let color = if selected || response.hovered() {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        theme::paint_icon(
            ui.painter(),
            egui::pos2(rect.left() + 14.0, rect.center().y),
            glyph,
            16.0,
            color,
        );
        ui.painter().text(
            egui::pos2(rect.left() + 36.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            if selected {
                theme::semibold(theme::SIZE_BODY)
            } else {
                theme::body()
            },
            color,
        );
        theme::focus_ring(ui, &response);
    }
    response
}

/// One preference row: label and optional description on the left, control on
/// the right. The control area lays out left to right at a fixed width.
fn settings_row(
    ui: &mut egui::Ui,
    label: &str,
    description: Option<&str>,
    control_width: f32,
    add_control: impl FnOnce(&mut egui::Ui),
) {
    let total = ui.available_width();
    // Reserve the control area first so long descriptions wrap instead of
    // pushing the control out of the column.
    let width = control_width.min((total - 160.0).max(120.0));
    let label_width = (total - width - theme::S3).max(80.0);
    ui.horizontal(|ui| {
        ui.set_min_height(theme::H);
        ui.allocate_ui_with_layout(
            vec2(label_width, theme::H),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_min_width(label_width);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(theme::label_text(label));
                if let Some(text) = description {
                    ui.label(theme::small_text(text));
                }
            },
        );
        ui.allocate_ui_with_layout(
            vec2(width, theme::H),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_width(width);
                add_control(ui);
            },
        );
    });
}

fn settings_general(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Keyboard shortcuts");
    ui.label(theme::small_text(
        "Leave a shortcut blank to disable it. Quick share always confirms first.",
    ));
    ui.add_space(theme::S2);

    settings_row(ui, "Open Clip Studio", None, 190.0, |ui| {
        let changed = ui
            .add_sized(
                [180.0, theme::H],
                egui::TextEdit::singleline(&mut studio.hotkeys.open).hint_text("Disabled"),
            )
            .changed();
        studio.hotkeys_dirty |= changed;
    });
    settings_row(ui, "Open latest recording", None, 190.0, |ui| {
        let changed = ui
            .add_sized(
                [180.0, theme::H],
                egui::TextEdit::singleline(&mut studio.hotkeys.latest).hint_text("Disabled"),
            )
            .changed();
        studio.hotkeys_dirty |= changed;
    });
    settings_row(ui, "Confirm quick share", None, 190.0, |ui| {
        let changed = ui
            .add_sized(
                [180.0, theme::H],
                egui::TextEdit::singleline(&mut studio.hotkeys.quick_share).hint_text("Disabled"),
            )
            .changed();
        studio.hotkeys_dirty |= changed;
    });
    ui.add_space(theme::S2);
    let save = ui
        .add_enabled_ui(studio.hotkeys_dirty, |ui| {
            theme::secondary_button(ui, "Save shortcuts")
        })
        .inner;
    if save.clicked() {
        match studio.save_hotkeys() {
            Ok(()) => studio.hotkeys_dirty = false,
            Err(error) => studio.set_error(error),
        }
    }
}

fn settings_recording_folders(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Folders");
    ui.label(theme::small_text(
        "Recordings in these folders are discovered and shown in the library.",
    ));
    ui.add_space(theme::S2);

    let folders = studio
        .folders
        .iter()
        .map(|folder| folder.path.clone())
        .collect::<Vec<_>>();
    if folders.is_empty() {
        ui.label(theme::small_text("No recording folders added yet."));
        ui.add_space(theme::S1);
    }
    for (index, path) in folders.iter().enumerate() {
        settings_row(ui, &path.display().to_string(), None, 40.0, |ui| {
            if theme::icon_button(ui, icons::X, "Remove folder").clicked() {
                studio.remove_recording_directory(index);
            }
        });
    }
    settings_row(
        ui,
        "Add folder",
        Some("Type a path or browse for a folder."),
        300.0,
        |ui| {
            ui.add_sized(
                [220.0, theme::H],
                egui::TextEdit::singleline(&mut studio.settings_new_directory)
                    .hint_text("Folder path"),
            );
            if theme::ghost_button(ui, "Browse…").clicked() {
                studio.choose_recording_directory();
            }
            let can_add = !studio.settings_new_directory.trim().is_empty();
            let add = ui
                .add_enabled_ui(can_add, |ui| theme::secondary_button(ui, "Add"))
                .inner;
            if add.clicked() {
                let path = PathBuf::from(studio.settings_new_directory.trim());
                if !path.as_os_str().is_empty() {
                    studio.add_recording_directory(path);
                    studio.settings_new_directory.clear();
                }
            }
        },
    );

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Discovery");
    let mut changed = false;
    changed |= theme::switch_row(
        ui,
        "Notify when new recordings are discovered",
        Some("Shows a notification the first time a clip appears."),
        &mut studio.preferences.notifications,
    )
    .changed();
    changed |= theme::switch_row(
        ui,
        "Watch recording folders while Clip Studio is closed",
        Some("Keeps the library current in the background."),
        &mut studio.preferences.monitor_while_closed,
    )
    .changed();
    if changed && let Err(error) = studio.save_preferences() {
        studio.set_error(error);
    }
}

fn settings_playback(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Preview");
    let decoding = theme::switch_row(
        ui,
        "Prefer hardware video decoding",
        Some("Uses the GPU for preview playback when supported."),
        &mut studio.preferences.hardware_decoding,
    );
    if decoding.changed()
        && let Some(clip) = studio.editor_clip().cloned()
    {
        studio.stop_playback();
        if let Err(error) = studio.restart_preview(&clip) {
            studio.set_error(error);
        }
    }

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Cache & storage");
    let mut cache_gib = studio.preferences.cache_bytes as f32 / 1_073_741_824.0;
    settings_row(
        ui,
        "Thumbnail cache",
        Some("Disk space reserved for thumbnails and reference frames."),
        300.0,
        |ui| {
            if theme::slider(ui, &mut cache_gib, 0.0..=20.0, 200.0).changed() {
                studio.preferences.cache_bytes =
                    (f64::from(cache_gib) * 1_073_741_824.0).round() as u64;
            }
            ui.label(theme::small_text(format_bytes(
                studio.preferences.cache_bytes,
            )));
        },
    );
    settings_row(
        ui,
        "Clean thumbnail cache",
        Some("Removes cached previews; they rebuild on demand."),
        180.0,
        |ui| {
            if theme::secondary_button(ui, "Clean cache").clicked() {
                match studio.clean_cache() {
                    Ok((removed, bytes)) => {
                        studio.status =
                            format!("Removed {removed} cache entries ({})", format_bytes(bytes));
                    }
                    Err(error) => studio.set_error(error),
                }
            }
        },
    );
}

fn settings_export(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Default preset");
    settings_row(ui, "Preset", None, 220.0, |ui| {
        egui::ComboBox::from_id_salt("settings-preset")
            .selected_text(preset_label(&studio.preferences.default_preset))
            .width(200.0)
            .show_ui(ui, |ui| {
                for id in [
                    "original", "1440p60", "1440p30", "1080p60", "1080p30", "720p60", "720p30",
                    "custom",
                ] {
                    ui.selectable_value(
                        &mut studio.preferences.default_preset,
                        id.to_owned(),
                        preset_label(id),
                    );
                }
            });
    });
    if studio.preferences.default_preset != "original" {
        ui.label(
            RichText::new("Presets limit size and frame rate; sources are never upscaled.")
                .font(theme::small())
                .color(theme::WARNING),
        )
        .on_hover_text(
            "Preset dimensions are output limits. Upscaling and frame duplication stay off, so lower-resolution or lower-frame-rate sources are not enlarged or retimed.",
        );
    }
    if studio.preferences.default_preset == "custom" {
        settings_row(ui, "Size", None, 320.0, |ui| {
            ui.add(
                egui::DragValue::new(&mut studio.preferences.custom_width)
                    .range(64..=7680)
                    .prefix("W "),
            );
            ui.add(
                egui::DragValue::new(&mut studio.preferences.custom_height)
                    .range(64..=4320)
                    .prefix("H "),
            );
            ui.add(
                egui::DragValue::new(&mut studio.preferences.custom_fps)
                    .range(1.0..=240.0)
                    .speed(0.1)
                    .suffix(" fps"),
            );
        });
        settings_row(
            ui,
            "Save preset",
            Some("Stores these values under a name you can reuse."),
            300.0,
            |ui| {
                ui.add_sized(
                    [180.0, theme::H],
                    egui::TextEdit::singleline(&mut studio.settings_preset_name)
                        .hint_text("Preset name"),
                );
                let can_save = !studio.settings_preset_name.trim().is_empty();
                let save = ui
                    .add_enabled_ui(can_save, |ui| theme::secondary_button(ui, "Save preset"))
                    .inner;
                if save.clicked() {
                    let preset = CustomPreset {
                        name: studio.settings_preset_name.trim().to_owned(),
                        width: studio.preferences.custom_width,
                        height: studio.preferences.custom_height,
                        fps: studio.preferences.custom_fps,
                        codec: studio.preferences.export_codec.clone(),
                        quality: studio.preferences.export_quality.clone(),
                        audio_bitrate_kbps: studio.preferences.audio_bitrate_kbps,
                    };
                    studio
                        .preferences
                        .custom_presets
                        .retain(|saved| saved.name != preset.name);
                    studio.preferences.custom_presets.push(preset);
                    studio.settings_preset_name.clear();
                }
            },
        );
    }
    for preset in studio.preferences.custom_presets.clone() {
        let meta = format!("{}×{} · {:.0} fps", preset.width, preset.height, preset.fps);
        let name = preset.name.clone();
        settings_row(ui, &name, Some(&meta), 120.0, |ui| {
            if theme::ghost_button(ui, "Use").clicked() {
                studio.preferences.default_preset = "custom".to_owned();
                studio.preferences.custom_width = preset.width;
                studio.preferences.custom_height = preset.height;
                studio.preferences.custom_fps = preset.fps;
                studio.preferences.export_codec = preset.codec.clone();
                studio.preferences.export_quality = preset.quality.clone();
                studio.preferences.audio_bitrate_kbps = preset.audio_bitrate_kbps;
            }
            if theme::icon_button(ui, icons::X, "Remove preset").clicked() {
                studio
                    .preferences
                    .custom_presets
                    .retain(|saved| saved.name != preset.name);
            }
        });
    }

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Encoding");
    settings_row(ui, "Codec", None, 180.0, |ui| {
        egui::ComboBox::from_id_salt("export-codec")
            .selected_text(studio.preferences.export_codec.to_ascii_uppercase())
            .width(160.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut studio.preferences.export_codec,
                    "h264".to_owned(),
                    "H.264",
                );
                ui.selectable_value(
                    &mut studio.preferences.export_codec,
                    "hevc".to_owned(),
                    "HEVC",
                );
                ui.selectable_value(
                    &mut studio.preferences.export_codec,
                    "av1".to_owned(),
                    "AV1",
                );
            });
    });
    if studio.preferences.export_codec != "h264" {
        ui.label(
            RichText::new("HEVC and AV1 have limited browser playback compatibility.")
                .font(theme::small())
                .color(theme::WARNING),
        );
    }
    settings_row(ui, "Quality", None, 180.0, |ui| {
        egui::ComboBox::from_id_salt("export-quality")
            .selected_text(match studio.preferences.export_quality.as_str() {
                "high" => "High",
                "smaller" => "Smaller file",
                _ => "Balanced",
            })
            .width(160.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut studio.preferences.export_quality,
                    "high".to_owned(),
                    "High",
                );
                ui.selectable_value(
                    &mut studio.preferences.export_quality,
                    "balanced".to_owned(),
                    "Balanced",
                );
                ui.selectable_value(
                    &mut studio.preferences.export_quality,
                    "smaller".to_owned(),
                    "Smaller file",
                );
            });
    });
    let mut bitrate = studio.preferences.audio_bitrate_kbps as f32;
    settings_row(ui, "Audio bitrate", None, 280.0, |ui| {
        if theme::slider(ui, &mut bitrate, 64.0..=512.0, 200.0).changed() {
            studio.preferences.audio_bitrate_kbps = bitrate.round() as u32;
        }
        ui.label(theme::small_text(format!(
            "{} kbps",
            studio.preferences.audio_bitrate_kbps
        )));
    });
    theme::switch_row(
        ui,
        "Tone-map HDR sources to SDR",
        Some("Keeps HDR clips watchable in browsers."),
        &mut studio.preferences.tone_map_hdr,
    );
    settings_row(
        ui,
        "Cut mode",
        Some("Fast copy only cuts at existing keyframes."),
        240.0,
        |ui| {
            egui::ComboBox::from_id_salt("cut-mode")
                .selected_text(match studio.preferences.cut_mode.as_str() {
                    "keyframe" => "Fast keyframe stream copy",
                    "reencode" => "Frame-accurate re-encode",
                    _ => "Automatic (best safe path)",
                })
                .width(220.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut studio.preferences.cut_mode,
                        "auto".to_owned(),
                        "Automatic (best safe path)",
                    );
                    ui.selectable_value(
                        &mut studio.preferences.cut_mode,
                        "keyframe".to_owned(),
                        "Fast keyframe stream copy",
                    );
                    ui.selectable_value(
                        &mut studio.preferences.cut_mode,
                        "reencode".to_owned(),
                        "Frame-accurate re-encode",
                    );
                });
        },
    );

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Output");
    let mut output_directory = studio.preferences.output_directory.display().to_string();
    settings_row(
        ui,
        "Output folder",
        Some("Empty uses the recording's folder."),
        300.0,
        |ui| {
            ui.add_sized(
                [210.0, theme::H],
                egui::TextEdit::singleline(&mut output_directory),
            );
            if theme::ghost_button(ui, "Browse…").clicked()
                && let Some(path) = rfd::FileDialog::new().pick_folder()
            {
                output_directory = path.display().to_string();
            }
        },
    );
    if std::path::Path::new(&output_directory) != studio.preferences.output_directory.as_path() {
        studio.preferences.output_directory = PathBuf::from(output_directory);
    }
    settings_row(
        ui,
        "Filename",
        Some("Use {title} and {preset}; .mp4 is added automatically."),
        260.0,
        |ui| {
            ui.add_sized(
                [240.0, theme::H],
                egui::TextEdit::singleline(&mut studio.preferences.output_filename)
                    .hint_text("{title}-clip"),
            );
        },
    );
    settings_row(ui, "Concurrent exports", None, 210.0, |ui| {
        let mut concurrent = studio.preferences.concurrent_exports;
        if theme::segmented(
            ui,
            &mut concurrent,
            &[(1, "1"), (2, "2"), (3, "3"), (4, "4")],
        ) {
            studio.preferences.concurrent_exports = concurrent;
        }
    });
    settings_row(
        ui,
        "During games",
        Some("Ask before a heavy export, queue it, or allow it."),
        260.0,
        |ui| {
            egui::ComboBox::from_id_salt("gaming-export")
                .selected_text(match studio.preferences.gaming_export_mode {
                    GamingExportMode::Allow => "Allow during games",
                    GamingExportMode::Queue => "Queue until gaming ends",
                    GamingExportMode::Ask => "Ask before a heavy export",
                })
                .width(230.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut studio.preferences.gaming_export_mode,
                        GamingExportMode::Allow,
                        "Allow during games",
                    );
                    ui.selectable_value(
                        &mut studio.preferences.gaming_export_mode,
                        GamingExportMode::Queue,
                        "Queue until gaming ends",
                    );
                    ui.selectable_value(
                        &mut studio.preferences.gaming_export_mode,
                        GamingExportMode::Ask,
                        "Ask before a heavy export",
                    );
                });
        },
    );
}

fn settings_fireshare(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Server");
    settings_row(
        ui,
        "Server URL",
        Some("Fireshare server used for uploads and share links."),
        320.0,
        |ui| {
            ui.add_sized(
                [300.0, theme::H],
                egui::TextEdit::singleline(&mut studio.preferences.fireshare_url)
                    .hint_text("https://fireshare.example.com"),
            );
        },
    );
    let token_hint = if studio.token_configured() {
        "Token saved"
    } else {
        "Paste upload token"
    };
    settings_row(
        ui,
        "Upload token",
        Some("Stored in Windows Credential Manager."),
        440.0,
        |ui| {
            let changed = ui
                .add_sized(
                    [180.0, theme::H],
                    egui::TextEdit::singleline(&mut studio.settings_token)
                        .password(true)
                        .hint_text(token_hint),
                )
                .changed();
            studio.settings_token_dirty |= changed;
            let can_save = studio.settings_token_dirty && !studio.settings_token.is_empty();
            let save = ui
                .add_enabled_ui(can_save, |ui| theme::secondary_button(ui, "Save token"))
                .inner;
            if save.clicked() {
                studio.save_fireshare_token();
            }
            if theme::secondary_button(ui, "Test connection").clicked() {
                studio.test_fireshare_connection();
            }
        },
    );

    settings_row(ui, "Default folder", None, 320.0, |ui| {
        ui.add_sized(
            [190.0, theme::H],
            egui::TextEdit::singleline(&mut studio.preferences.fireshare_folder)
                .hint_text("Server default"),
        );
        let selected = if studio.preferences.fireshare_folder.trim().is_empty() {
            "Server default".to_owned()
        } else {
            studio.preferences.fireshare_folder.clone()
        };
        egui::ComboBox::from_id_salt("settings-fireshare-folder")
            .selected_text(selected)
            .width(140.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        studio.preferences.fireshare_folder.is_empty(),
                        "Server default",
                    )
                    .clicked()
                {
                    studio.preferences.fireshare_folder.clear();
                }
                for folder in studio.fireshare_folders.clone() {
                    if ui
                        .selectable_label(studio.preferences.fireshare_folder == folder, &folder)
                        .clicked()
                    {
                        studio.preferences.fireshare_folder = folder;
                    }
                }
            });
    });
    if !studio.fireshare_tags.is_empty() {
        ui.add_space(theme::S2);
        ui.label(theme::label_text("Default tags"));
        ui.label(theme::small_text("Applied to new uploads."));
        ui.horizontal_wrapped(|ui| {
            for (id, name) in studio.fireshare_tags.clone() {
                let mut selected = studio.preferences.default_tag_ids.contains(&id);
                if ui.checkbox(&mut selected, name).changed() {
                    if selected {
                        studio.preferences.default_tag_ids.push(id);
                    } else {
                        studio
                            .preferences
                            .default_tag_ids
                            .retain(|value| *value != id);
                    }
                    studio.preferences.default_tag_ids.sort_unstable();
                    studio.preferences.default_tag_ids.dedup();
                }
            }
        });
    }
    theme::switch_row(
        ui,
        "Copy the verified share link automatically",
        Some("Copies the link once Fireshare confirms the stored media."),
        &mut studio.preferences.auto_copy_link,
    );

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Transfer");
    settings_row(
        ui,
        "Chunk size",
        Some("Larger chunks use fewer requests; smaller chunks resume more finely."),
        280.0,
        |ui| {
            let mut chunk_mib = studio.preferences.chunk_bytes as f32 / 1_048_576.0;
            if theme::slider(ui, &mut chunk_mib, 1.0..=1024.0, 200.0).changed() {
                studio.preferences.chunk_bytes = (f64::from(chunk_mib) * 1_048_576.0)
                    .round()
                    .max(1_048_576.0) as u64;
            }
            ui.label(theme::small_text(format_bytes(
                studio.preferences.chunk_bytes,
            )));
        },
    );
    settings_row(
        ui,
        "Bandwidth limit",
        Some("0 is unlimited. Above 0 uploads use resumable chunks."),
        280.0,
        |ui| {
            let mut kib = studio.preferences.upload_bandwidth_kib as f32;
            if theme::slider(ui, &mut kib, 0.0..=102_400.0, 200.0).changed() {
                studio.preferences.upload_bandwidth_kib = kib.round() as u64;
            }
            ui.label(theme::small_text(
                if studio.preferences.upload_bandwidth_kib == 0 {
                    "Unlimited".to_owned()
                } else {
                    format!("{} KiB/s", studio.preferences.upload_bandwidth_kib)
                },
            ));
        },
    );
}

fn settings_advanced(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Encoder");
    settings_row(ui, "Preferred encoder", None, 260.0, |ui| {
        let selected = if studio.preferences.preferred_encoder.is_empty() {
            "Automatic".to_owned()
        } else {
            studio.preferences.preferred_encoder.clone()
        };
        egui::ComboBox::from_id_salt("encoder")
            .selected_text(selected)
            .width(240.0)
            .show_ui(ui, |ui| {
                for encoder in [
                    "",
                    "h264_nvenc",
                    "hevc_nvenc",
                    "av1_nvenc",
                    "h264_amf",
                    "hevc_amf",
                    "av1_amf",
                    "h264_qsv",
                    "hevc_qsv",
                    "av1_qsv",
                ] {
                    ui.selectable_value(
                        &mut studio.preferences.preferred_encoder,
                        encoder.to_owned(),
                        if encoder.is_empty() {
                            "Automatic"
                        } else {
                            encoder
                        },
                    );
                }
            });
    });
    let available_gpus = studio
        .hardware_catalog
        .as_ref()
        .map(|catalog| {
            catalog
                .hardware
                .gpus
                .iter()
                .enumerate()
                .map(|(index, gpu)| {
                    (
                        index as u32,
                        format!("{index}: {} · driver {}", gpu.name, gpu.driver_version),
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    settings_row(ui, "Preferred GPU", None, 300.0, |ui| {
        let selected = studio
            .preferences
            .preferred_gpu
            .and_then(|chosen| {
                available_gpus
                    .iter()
                    .find(|(index, _)| *index == chosen)
                    .map(|(_, label)| label.clone())
            })
            .unwrap_or_else(|| "Automatic".to_owned());
        egui::ComboBox::from_id_salt("preferred-gpu")
            .selected_text(selected)
            .width(280.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut studio.preferences.preferred_gpu, None, "Automatic");
                for (index, label) in &available_gpus {
                    ui.selectable_value(&mut studio.preferences.preferred_gpu, Some(*index), label);
                }
            });
    });
    ui.label(theme::small_text(
        "GPU selection applies to NVENC and QSV. AMF follows the Windows adapter selection.",
    ));
    if studio.preferences.preferred_encoder.ends_with("_amf")
        && studio.preferences.preferred_gpu.is_some()
    {
        ui.label(
            RichText::new(
                "Choose Automatic GPU with an AMF encoder. AMF does not expose an adapter index in this build.",
            )
            .font(theme::small())
            .color(theme::DANGER),
        );
    }

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Hardware verification");
    theme::switch_row(
        ui,
        "Allow software fallback",
        Some("Use a verified CPU encoder when hardware encoding is unavailable."),
        &mut studio.preferences.allow_software_fallback,
    );
    if let Some(catalog) = &studio.hardware_catalog {
        let verified = catalog
            .checks
            .iter()
            .filter(|check| check.status.is_verified())
            .map(|check| check.encoder.as_str())
            .collect::<Vec<_>>();
        let status = if verified.is_empty() {
            if studio.preferences.allow_software_fallback {
                "No verified hardware encoders; verified software fallback will be used."
            } else {
                "No verified hardware encoders; exports will stop because fallback is off."
            }
        } else {
            "Verified encoders are listed below."
        };
        ui.label(
            RichText::new(status)
                .font(theme::small())
                .color(if verified.is_empty() {
                    theme::DANGER
                } else {
                    theme::SUCCESS
                }),
        );
        if !verified.is_empty() {
            ui.label(
                RichText::new(format!("Verified: {}", verified.join(", ")))
                    .font(theme::small())
                    .color(theme::SUCCESS),
            );
        }
    } else {
        ui.horizontal(|ui| {
            theme::spinner(ui, 14.0);
            ui.label(theme::small_text("Running real encoder smoke tests…"));
        });
    }
}

// ----------------------------------------------------------- media components --

fn settings_media(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Installed components");
    let color = if studio.media_health.usable() {
        theme::SUCCESS
    } else {
        theme::DANGER
    };
    ui.label(
        RichText::new(studio.media_health.summary())
            .font(theme::body())
            .color(color),
    );
    ui.add_space(theme::S2);
    theme::detail_row(
        ui,
        "Location",
        &studio.media_location.directory.display().to_string(),
    );
    if !studio.media_location.fallback_dir.as_os_str().is_empty()
        && studio.media_location.directory != studio.media_location.fallback_dir
    {
        theme::detail_row(
            ui,
            "Fallback",
            &studio.media_location.fallback_dir.display().to_string(),
        );
    }

    ui.add_space(theme::S3);
    for archive in media_install::MEDIA_ARCHIVES {
        ui.label(theme::small_text(format!(
            "{} {} · {} · {}",
            archive.label,
            archive.version,
            archive.license,
            format_bytes(archive.size)
        )));
    }
    ui.add_space(theme::S3);
    ui.horizontal(|ui| {
        if theme::secondary_button(ui, "Open download panel").clicked() {
            studio.media_consent_dismissed = false;
            studio.media_consent_open = true;
            studio.media_error = None;
        }
        if theme::secondary_button(ui, "Choose folder…").clicked() {
            studio.choose_media_folder();
        }
    });
    if let Some(error) = &studio.media_error {
        ui.add_space(theme::S2);
        ui.label(
            RichText::new(error)
                .font(theme::small())
                .color(theme::DANGER),
        );
    }
    ui.add_space(theme::S2);
    ui.label(theme::small_text(
        "Clip Studio never redistributes these GPL programs. Downloads start only after you approve them, use HTTPS only and are checked against the published SHA-256 before any file is used.",
    ));
}

// -------------------------------------------------------------- about & update --

fn settings_about(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Clip Studio");
    theme::detail_row(ui, "Installed version", env!("CARGO_PKG_VERSION"));

    let status = studio
        .updater
        .as_ref()
        .map(|controller| controller.status());
    let release = status.as_ref().and_then(|status| match status {
        UpdateStatus::Available(info) | UpdateStatus::Ready(info, _) => Some(info),
        _ => None,
    });
    theme::detail_row(
        ui,
        "Available version",
        studio
            .update_available_version
            .as_deref()
            .unwrap_or("None available"),
    );
    theme::detail_row(ui, "Status", &update_status_text(status.as_ref()));

    ui.add_space(theme::S2);
    let checking = matches!(status.as_ref(), Some(UpdateStatus::Checking));
    ui.horizontal(|ui| {
        let can_check = studio.updater.is_some() && !checking;
        let check = ui
            .add_enabled_ui(can_check, |ui| {
                theme::secondary_button(ui, "Check for updates")
            })
            .inner;
        if check.clicked() {
            studio.check_for_updates();
        }
        if matches!(status.as_ref(), Some(UpdateStatus::Available(_)))
            && !studio.update_preferences.auto_download
            && theme::secondary_button(ui, "Download update").clicked()
        {
            studio.download_update();
        }
        let safe = studio.current_install_safety();
        let ready = matches!(status.as_ref(), Some(UpdateStatus::Ready(_, _)));
        let restart_enabled = ready && safe.is_safe() && !studio.update_handoff;
        let restart = ui
            .add_enabled_ui(restart_enabled, |ui| {
                theme::secondary_button(ui, "Restart and update")
            })
            .inner;
        if restart.clicked()
            && let Err(error) = studio.restart_and_update(ui.ctx())
        {
            studio.set_error(error);
        }
    });

    if ready_then_blocked(&status, studio) {
        for reason in studio.current_install_safety().reasons() {
            ui.label(
                RichText::new(reason)
                    .font(theme::small())
                    .color(theme::DANGER),
            );
        }
    }
    if studio.update_handoff {
        ui.label(
            RichText::new("Restarting to finish the update…")
                .font(theme::small())
                .color(theme::SUCCESS),
        );
    }
    if let Some(error) = &studio.update_install_error {
        ui.label(
            RichText::new(error)
                .font(theme::small())
                .color(theme::DANGER),
        );
    }

    ui.add_space(theme::S3);
    theme::divider(ui);
    theme::section_title(ui, "Automatic updates");
    let mut preferences = studio.update_preferences;
    let mut changed = false;
    changed |= theme::switch_row(
        ui,
        "Check automatically",
        Some(
            "About 15 seconds after opening when the last check is over six hours old, then every twelve hours while Clip Studio is open. Nothing runs when the app is closed.",
        ),
        &mut preferences.auto_check,
    )
    .changed();
    changed |= theme::switch_row(
        ui,
        "Download automatically",
        Some("Fetch and verify a new version in the background."),
        &mut preferences.auto_download,
    )
    .changed();
    ui.add_space(theme::S2);
    ui.label(theme::label_text("When an update is ready"));
    if theme::segmented(
        ui,
        &mut preferences.install_mode,
        &[
            (InstallMode::Automatic, "Automatic on exit"),
            (InstallMode::Ask, "Ask first"),
        ],
    ) {
        changed = true;
    }
    ui.label(theme::small_text(match preferences.install_mode {
        InstallMode::Automatic => {
            "Installs on a normal close, only when no export or upload is running and the open edit is saved. Never closes or discards work."
        }
        InstallMode::Ask => "Shows a notice and waits for you to restart and update.",
    }));
    if changed {
        studio.set_update_preferences(preferences);
    }

    if let Some(release) = release {
        ui.add_space(theme::S3);
        theme::divider(ui);
        theme::section_title(ui, "Release notes");
        if release.notes.trim().is_empty() {
            ui.label(theme::small_text("No release notes."));
        } else {
            egui::ScrollArea::vertical()
                .id_salt("clip-studio-update-notes")
                .max_height(180.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(truncate_notes(&release.notes))
                                .font(theme::body())
                                .color(theme::TEXT_MUTED),
                        )
                        .wrap(),
                    );
                });
        }
        ui.add_space(theme::S2);
        ui.horizontal(|ui| {
            if release
                .html_url
                .starts_with("https://github.com/Extrautior/ClipStudio/releases/")
            {
                settings_link(ui, "View release", &release.html_url);
            }
            settings_link(ui, "GitHub repository", updates::REPOSITORY_URL);
        });
    }

    if let Some(error) = &studio.updater_error {
        ui.add_space(theme::S2);
        ui.label(
            RichText::new(error)
                .font(theme::small())
                .color(theme::DANGER),
        );
    }
}

fn ready_then_blocked(status: &Option<UpdateStatus>, studio: &Studio) -> bool {
    matches!(status, Some(UpdateStatus::Ready(_, _))) && !studio.current_install_safety().is_safe()
}

fn update_status_text(status: Option<&UpdateStatus>) -> String {
    match status {
        None => "The updater is unavailable.".to_owned(),
        Some(UpdateStatus::Idle) => "Not checked yet".to_owned(),
        Some(UpdateStatus::Checking) => "Checking for updates…".to_owned(),
        Some(UpdateStatus::UpToDate { checked_at }) => {
            format!("Up to date · checked {checked_at}")
        }
        Some(UpdateStatus::Available(info)) => {
            format!("Version {} is available", info.version)
        }
        Some(UpdateStatus::Downloading { received, total }) => {
            let percent = if *total == 0 {
                0
            } else {
                (received.saturating_mul(100) / total) as u32
            };
            format!(
                "Downloading {percent}% · {} of {}",
                format_bytes(*received),
                format_bytes(*total)
            )
        }
        Some(UpdateStatus::Ready(info, _)) => {
            format!("Version {} is ready to install", info.version)
        }
        Some(UpdateStatus::Installing) => "Installing…".to_owned(),
        Some(UpdateStatus::Error { message, retry_at }) => match retry_at {
            Some(retry_at) => format!("{message} · retry after {retry_at}"),
            None => message.clone(),
        },
        Some(UpdateStatus::Disabled) => "Automatic checks are off".to_owned(),
    }
}

fn truncate_notes(notes: &str) -> String {
    const LIMIT: usize = 8_000;
    if notes.chars().count() <= LIMIT {
        notes.to_owned()
    } else {
        let mut text = notes.chars().take(LIMIT).collect::<String>();
        text.push('…');
        text
    }
}

fn settings_link(ui: &mut egui::Ui, label: &str, url: &str) -> egui::Response {
    let response = ui.add(egui::Link::new(
        RichText::new(label)
            .font(theme::body())
            .color(theme::ACCENT),
    ));
    if response.clicked() {
        super::open_external_link(url);
    }
    response
}
