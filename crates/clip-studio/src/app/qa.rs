//! QA-only screenshot script. Inert unless `NOISETOGGLE_CLIP_STUDIO_QA_SHOT`
//! is set; it never runs in a normal launch.
//!
//! Variables:
//! - `NOISETOGGLE_CLIP_STUDIO_QA_SHOT`: PNG path written from egui's own
//!   framebuffer capture (no desktop access needed), after which the app exits.
//! - `NOISETOGGLE_CLIP_STUDIO_QA_STEP`: library | projects | removed | delete |
//!   rename | details | editor | share | uploads.
//! - `NOISETOGGLE_CLIP_STUDIO_QA_CLIP`: case-insensitive title substring of the
//!   recording the step acts on.
//! - `NOISETOGGLE_CLIP_STUDIO_QA_FOLDER`: recording folder added at startup.

use super::*;

const TIMEOUT: Duration = Duration::from_secs(45);

pub(crate) struct QaScript {
    shot: PathBuf,
    step: String,
    clip: Option<String>,
    folder: Option<PathBuf>,
    started: Instant,
    applied: bool,
    settle: u32,
    settle_frames: u32,
    requested: bool,
}

impl QaScript {
    pub(crate) fn from_env() -> Option<Self> {
        let shot = PathBuf::from(std::env::var_os("NOISETOGGLE_CLIP_STUDIO_QA_SHOT")?);
        Some(Self {
            shot,
            step: std::env::var("NOISETOGGLE_CLIP_STUDIO_QA_STEP")
                .unwrap_or_else(|_| "library".to_owned()),
            clip: std::env::var("NOISETOGGLE_CLIP_STUDIO_QA_CLIP")
                .ok()
                .map(|value| value.to_lowercase()),
            folder: std::env::var_os("NOISETOGGLE_CLIP_STUDIO_QA_FOLDER").map(PathBuf::from),
            started: Instant::now(),
            applied: false,
            settle: 0,
            settle_frames: std::env::var("NOISETOGGLE_CLIP_STUDIO_QA_SETTLE")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(120),
            requested: false,
        })
    }
}

impl Studio {
    pub(super) fn run_qa_script(&mut self, context: &egui::Context) {
        let Some(mut qa) = self.qa.take() else {
            return;
        };
        context.request_repaint();
        if let Some(folder) = qa.folder.take() {
            self.add_recording_directory(folder);
        }
        let timed_out = qa.started.elapsed() > TIMEOUT;
        if !qa.applied {
            let target = qa.clip.as_ref().and_then(|needle| {
                self.clips
                    .iter()
                    .find(|clip| clip.title.to_lowercase().contains(needle))
                    .map(|clip| clip.id.clone())
            });
            if target.is_some() || qa.clip.is_none() || timed_out {
                self.apply_qa_step(context, &qa.step, target.as_deref());
                qa.applied = true;
            }
        } else if !qa.requested {
            qa.settle += 1;
            if qa.settle >= qa.settle_frames {
                context.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                qa.requested = true;
            }
        } else {
            let image = context.input(|input| {
                input.raw.events.iter().find_map(|event| match event {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(image) = image {
                let [width, height] = image.size;
                let bytes: Vec<u8> = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_array())
                    .collect();
                if let Some(buffer) = image::RgbaImage::from_raw(width as u32, height as u32, bytes)
                {
                    let _ = buffer.save(&qa.shot);
                }
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if timed_out && qa.started.elapsed() > TIMEOUT * 2 {
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        self.qa = Some(qa);
    }

    fn apply_qa_step(&mut self, context: &egui::Context, step: &str, clip: Option<&str>) {
        match (step, clip) {
            ("projects", _) => {
                self.tab = Tab::Library;
                self.scope = LibraryScope::Projects;
            }
            ("uploads", _) => self.tab = Tab::Uploads,
            ("removed", _) => self.open_removed_recordings(),
            ("delete", Some(id)) => self.begin_delete(id),
            ("rename", Some(id)) => self.begin_rename(id),
            ("details", Some(id)) => self.open_details(id),
            ("reveal", Some(id)) => crate::ui::qa_reveal(self, id),
            ("editor", Some(id)) => self.open_editor(id),
            ("audio", Some(id)) => {
                self.open_editor(id);
                crate::ui::qa_show_audio(context);
            }
            ("share", Some(id)) => {
                self.open_editor(id);
                self.request_share();
            }
            _ => self.tab = Tab::Library,
        }
    }
}
