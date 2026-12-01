//! Independent (external) audio clips on the timeline.
//!
//! This module owns everything for `Project::audio_clips` / `audio_lanes`
//! except preview and export mixing: import/probe helpers, lane and clip
//! drawing below the embedded audio rows, the move/trim/split/select gestures,
//! the per-lane header, the clip inspector and the clip context menu.
//!
//! All gestures route selection through [`TimelineSelection`] with
//! `TimelineItem::AudioClip` and coalesce their edits into one undo step with
//! `Project::set_history_gesture`.

use std::path::Path;

use noisetoggle_clip_studio::cache::Peak;
use noisetoggle_clip_studio::project::{AudioClipEdge, AudioLane};
use noisetoggle_clip_studio::selection::TimelineItem;

use super::*;

/// Default height of one external audio lane row (logical pixels).
pub(super) const EXTERNAL_AUDIO_ROW_HEIGHT: f32 = 34.0;
pub(super) const EXTERNAL_AUDIO_ROW_COMPACT: f32 = 24.0;

const EDGE_GRAB: f32 = 7.0;
const SNAP_PX: f32 = 8.0;
const ROW_BOUNDARY_HALF: f32 = 3.0;
const MAX_LANE_GAIN: f64 = 2.0;
const WAVE_COLUMNS: usize = 900;

const GESTURE_ID: &str = "clip-studio-external-audio-gesture-v1";
const LANE_ROWS_ID: &str = "clip-studio-external-audio-lane-rows-v1";
const LANE_GAIN_GESTURE_ID: &str = "clip-studio-external-audio-lane-gain-gesture-v1";

/// Result of probing one external audio file with FFprobe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioProbe {
    pub duration_ms: u64,
    /// Audio-relative index of the first audio stream. Every consumer of
    /// `AudioClip::stream_index` selects with `0:a:N` / `[n:a:N]` /
    /// `amovie=stream_index=N`, all of which count audio streams, so this must
    /// not be FFprobe's global stream index (a file whose audio starts after a
    /// video stream would otherwise select the wrong stream or none).
    pub first_stream_index: u32,
    pub audio_streams: Vec<u32>,
}

/// Probes `path` for its duration and audio streams.
///
/// A file without an audio stream, or unreadable metadata, is a clear error so
/// the caller can show the file name and the reason.
pub(crate) fn probe_audio_file(ffprobe: &Path, path: &Path) -> anyhow::Result<AudioProbe> {
    use anyhow::{Context, bail};

    let name = file_label(path);
    let output = std::process::Command::new(ffprobe)
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("format=duration:stream=index,codec_type,duration")
        .arg("-of")
        .arg("json")
        .arg("-i")
        .arg(path)
        .output()
        .with_context(|| format!("Run FFprobe for {name}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Can't read audio from {name}: {}", stderr.trim());
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("Read FFprobe JSON for {name}"))?;

    let mut audio_streams = Vec::new();
    let mut stream_duration_ms = 0_u64;
    if let Some(streams) = json.get("streams").and_then(|value| value.as_array()) {
        for stream in streams {
            if stream.get("codec_type").and_then(|value| value.as_str()) != Some("audio") {
                continue;
            }
            if let Some(index) = stream.get("index").and_then(|value| value.as_u64()) {
                audio_streams.push(index as u32);
            }
            let duration = stream
                .get("duration")
                .and_then(|value| value.as_str())
                .and_then(parse_seconds_ms)
                .unwrap_or(0);
            stream_duration_ms = stream_duration_ms.max(duration);
        }
    }
    if audio_streams.is_empty() {
        bail!("{name} has no audio stream");
    }
    let duration_ms = json
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(|value| value.as_str())
        .and_then(parse_seconds_ms)
        .filter(|duration| *duration > 0)
        .unwrap_or(stream_duration_ms);
    if duration_ms == 0 {
        bail!("{name} reports an unknown duration");
    }
    Ok(AudioProbe {
        duration_ms,
        // Audio-relative: the first audio stream is always `0:a:0`, whatever
        // its global FFprobe index is.
        first_stream_index: 0,
        audio_streams,
    })
}

fn parse_seconds_ms(value: &str) -> Option<u64> {
    let seconds: f64 = value.trim().parse().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1_000.0).round() as u64)
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

/// Lane under the pointer from the rows captured by the last drawn frame.
pub(crate) fn lane_under_pointer(context: &egui::Context, y: f32) -> Option<u32> {
    let rows = context
        .data(|data| data.get_temp::<Vec<(u32, egui::Rect)>>(egui::Id::new(LANE_ROWS_ID)))?;
    rows.iter()
        .find(|(_, rect)| y >= rect.top() && y < rect.bottom())
        .map(|(id, _)| *id)
}

/// Pure lane choice for a drop: honour the pointer lane only when it is free.
#[cfg(test)]
fn drop_lane_hint(
    lane: Option<u32>,
    lanes: &[AudioLane],
    free: impl Fn(u32) -> bool,
) -> Option<u32> {
    let lane = lane?;
    (lanes.iter().any(|candidate| candidate.id == lane) && free(lane)).then_some(lane)
}

// ---------------------------------------------------------------- drawing

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GestureKind {
    Move,
    TrimStart,
    TrimEnd,
}

#[derive(Clone, Copy, Debug)]
struct AudioGesture {
    id: u64,
    kind: GestureKind,
    grab_x: f32,
    start_ms: u64,
    lane_id: u32,
    source_start_ms: u64,
    source_end_ms: u64,
    source_duration_ms: u64,
    speed: f64,
}

impl AudioGesture {
    fn duration_ms(self) -> u64 {
        let span = self.source_end_ms.saturating_sub(self.source_start_ms);
        ((span as f64) / self.speed.max(1e-6)).round() as u64
    }
}

#[derive(Clone)]
struct ClipDraw {
    id: u64,
    lane_id: u32,
    name: String,
    start_ms: u64,
    end_ms: u64,
    source_start_ms: u64,
    source_end_ms: u64,
    source_duration_ms: u64,
    gain: f64,
    muted: bool,
    path: std::path::PathBuf,
    stream: Option<u32>,
}

/// Draws the external lanes and clips and runs their gestures.
///
/// Called once per frame from `timeline.rs`, immediately below the embedded
/// audio lanes. `content` is the scrollable lane rectangle, `viewport` its
/// visible clip and `rows` the lane geometry produced by `timeline_layout`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    content: egui::Rect,
    canvas_right: f32,
    viewport: egui::Rect,
    rows: &[(u32, egui::Rect)],
    view_duration: u64,
    video_end_ms: u64,
    studio: &mut Studio,
) {
    if rows.is_empty() {
        return;
    }
    ui.data_mut(|data| data.insert_temp(egui::Id::new(LANE_ROWS_ID), rows.to_vec()));

    let Some(project) = studio.project.as_ref() else {
        return;
    };
    let lanes: Vec<AudioLane> = project.audio_lanes.clone();
    let clips: Vec<ClipDraw> = project
        .audio_clips
        .iter()
        .map(|clip| ClipDraw {
            id: clip.id,
            lane_id: clip.lane_id,
            name: clip.name.clone(),
            start_ms: clip.timeline_start_ms,
            end_ms: clip.timeline_end_ms(),
            source_start_ms: clip.source_start_ms,
            source_end_ms: clip.source_end_ms,
            source_duration_ms: clip.source_duration_ms,
            gain: clip.gain,
            muted: clip.muted,
            path: clip.path.clone(),
            stream: clip.stream_index,
        })
        .collect();
    let mut snap_targets: Vec<u64> = Vec::with_capacity(clips.len() * 2 + 8);
    snap_targets.push(0);
    snap_targets.push(video_end_ms);
    for span in project.timeline_map().spans {
        snap_targets.push(span.timeline_start_ms);
        snap_targets.push(span.timeline_end_ms);
    }
    for clip in &clips {
        snap_targets.push(clip.start_ms);
        snap_targets.push(clip.end_ms);
    }
    snap_targets.push(studio.playhead_ms);
    snap_targets.sort_unstable();
    snap_targets.dedup();

    // Lane backgrounds stretch to the whole scroll canvas, like the embedded
    // lanes, so empty time never shows a dark strip.
    for (index, (_, row)) in rows.iter().enumerate() {
        let background = egui::Rect::from_min_max(row.min, egui::pos2(canvas_right, row.max.y));
        painter.rect_filled(
            background,
            0.0,
            if index % 2 == 0 {
                theme::PANEL
            } else {
                lane_alt()
            },
        );
        painter.line_segment(
            [background.left_bottom(), background.right_bottom()],
            Stroke::new(1.0_f32, theme::LINE),
        );
    }

    let gesture = ui.data(|data| data.get_temp::<AudioGesture>(egui::Id::new(GESTURE_ID)));
    let pointer = ui.input(|input| input.pointer.latest_pos());
    let primary_down = ui.input(|input| input.pointer.primary_down());

    for clip in &clips {
        let Some((_, row)) = rows.iter().find(|(id, _)| *id == clip.lane_id) else {
            continue;
        };
        let left = time_x(content, view_duration, clip.start_ms);
        let right = time_x(content, view_duration, clip.end_ms);
        let rect = egui::Rect::from_min_max(
            egui::pos2(left + 1.0, row.top() + 2.0),
            egui::pos2((right - 1.0).max(left + 3.0), row.bottom() - 2.0),
        );
        if rect.width() < 2.0 || !rect.intersects(viewport) {
            continue;
        }
        let lane = lanes.iter().find(|lane| lane.id == clip.lane_id);
        let selected = studio.timeline_item_selected(TimelineItem::AudioClip { id: clip.id });
        let hue = theme::audio_hue(clip.name.as_str());
        let silent = clip.muted || lane.is_some_and(|lane| lane.muted);
        let fill = if selected {
            theme::tint(theme::ACCENT, 46)
        } else if silent {
            theme::tint(hue, 12)
        } else {
            theme::tint(hue, 28)
        };
        painter.rect_filled(rect, theme::R_SM as f32, fill);
        painter.rect_stroke(
            rect,
            theme::R_SM as f32,
            Stroke::new(
                if selected { 1.5_f32 } else { 1.0 },
                if selected {
                    theme::ACCENT
                } else {
                    theme::tint(hue, 120)
                },
            ),
            egui::StrokeKind::Inside,
        );

        let waveform = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 4.0, rect.top() + 3.0),
            egui::pos2(rect.right() - 4.0, rect.bottom() - 3.0),
        );
        if waveform.width() > 2.0
            && let Some(peaks) = studio.audio_clip_waveform(&clip.path, clip.stream)
        {
            draw_waveform_range(
                painter,
                waveform,
                &peaks,
                clip.source_start_ms,
                clip.source_end_ms,
                clip.source_duration_ms,
                theme::tint(hue, if silent { 130 } else { 220 }),
            );
        }

        // Past the video end: dimmed and hatched, and not exported.
        let overhang_from = time_x(
            content,
            view_duration,
            clip.end_ms.min(video_end_ms.max(clip.start_ms)),
        );
        if clip.end_ms > video_end_ms && overhang_from < rect.right() {
            let overhang = egui::Rect::from_min_max(
                egui::pos2(overhang_from.max(rect.left()), rect.top()),
                rect.right_bottom(),
            );
            let clipped = painter.with_clip_rect(overhang.intersect(painter.clip_rect()));
            clipped.rect_filled(overhang, 0.0, Color32::from_black_alpha(110));
            let mut x = overhang.left();
            while x < overhang.right() {
                clipped.line_segment(
                    [
                        egui::pos2(x, overhang.bottom()),
                        egui::pos2(
                            (x + overhang.height()).min(overhang.right()),
                            overhang.top(),
                        ),
                    ],
                    Stroke::new(1.0_f32, theme::tint(theme::TEXT_FAINT, 90)),
                );
                x += 6.0;
            }
            let response = ui
                .interact(
                    overhang,
                    egui::Id::new(("clip-studio-audio-overhang", clip.id)),
                    Sense::hover(),
                )
                .on_hover_text("Past the end of the video – not exported");
            let _ = response;
        }

        if rect.height() > 20.0 && rect.width() > 26.0 {
            let label_painter = painter.with_clip_rect(rect.shrink(3.0));
            let label = shorten(
                &clip.name,
                ((rect.width() - 10.0) / 6.6).floor().max(3.0) as usize,
            );
            label_painter.text(
                egui::pos2(rect.left() + 5.0, rect.top() + 9.0),
                Align2::LEFT_CENTER,
                label,
                theme::small(),
                if silent {
                    theme::TEXT_MUTED
                } else {
                    theme::TEXT
                },
            );
        }

        let item = TimelineItem::AudioClip { id: clip.id };
        let response = ui
            .interact(
                rect,
                egui::Id::new(("clip-studio-audio-clip", clip.id)),
                Sense::click_and_drag(),
            )
            .on_hover_cursor(egui::CursorIcon::Grab)
            .on_hover_text(format!(
                "{} · {}–{} · Gain {} · Drag to move · Drag an edge to trim · Right-click for actions",
                clip.name,
                timecode(clip.start_ms),
                timecode(clip.end_ms),
                gain_label(clip.gain)
            ));
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                selected,
                format!("Audio clip {}", clip.name),
            )
        });
        if response.secondary_clicked() && !selected {
            studio.select_timeline_item(item, false);
        }
        response.context_menu(|ui| audio_clip_menu(ui, studio, clip.id));
        if response.has_focus() {
            painter.rect_stroke(
                rect.expand(1.5),
                theme::R_SM as f32,
                Stroke::new(1.5_f32, theme::FOCUS),
                egui::StrokeKind::Inside,
            );
        }

        let press_here = ui.input(|input| {
            input.pointer.primary_pressed()
                && input
                    .pointer
                    .press_origin()
                    .is_some_and(|origin| rect.contains(origin))
        });
        if press_here
            && gesture.is_none()
            && !near_row_boundary(rows, ui.input(|input| input.pointer.press_origin()))
        {
            let origin = ui
                .input(|input| input.pointer.press_origin())
                .unwrap_or(rect.center());
            let extend = ui.input(|input| input.modifiers.command);
            studio.select_timeline_item(item, extend);
            let kind = if origin.x <= rect.left() + EDGE_GRAB {
                GestureKind::TrimStart
            } else if origin.x >= rect.right() - EDGE_GRAB {
                GestureKind::TrimEnd
            } else {
                GestureKind::Move
            };
            let next = AudioGesture {
                id: clip.id,
                kind,
                grab_x: origin.x,
                start_ms: clip.start_ms,
                lane_id: clip.lane_id,
                source_start_ms: clip.source_start_ms,
                source_end_ms: clip.source_end_ms,
                source_duration_ms: clip.source_duration_ms,
                speed: clip.source_end_ms.saturating_sub(clip.source_start_ms) as f64
                    / clip.end_ms.saturating_sub(clip.start_ms).max(1) as f64,
            };
            if let Some(project) = studio.project.as_mut() {
                project.set_history_gesture(true);
            }
            ui.data_mut(|data| data.insert_temp(egui::Id::new(GESTURE_ID), next));
        }
    }

    let Some(mut gesture) =
        ui.data(|data| data.get_temp::<AudioGesture>(egui::Id::new(GESTURE_ID)))
    else {
        return;
    };
    if !primary_down {
        if let Some(project) = studio.project.as_mut() {
            project.set_history_gesture(false);
        }
        ui.data_mut(|data| data.remove::<AudioGesture>(egui::Id::new(GESTURE_ID)));
        studio.revalidate_timeline_selection();
        studio.refresh_live_audio();
        studio.save_editor_now();
        return;
    }
    let Some(pointer) = pointer else {
        return;
    };
    apply_gesture(
        studio,
        &mut gesture,
        pointer,
        content,
        view_duration,
        rows,
        &snap_targets,
        ui.input(|input| input.modifiers.shift),
    );
    ui.data_mut(|data| data.insert_temp(egui::Id::new(GESTURE_ID), gesture));
    ui.ctx().request_repaint();
}

#[allow(clippy::too_many_arguments)]
fn apply_gesture(
    studio: &mut Studio,
    gesture: &mut AudioGesture,
    pointer: egui::Pos2,
    content: egui::Rect,
    view_duration: u64,
    rows: &[(u32, egui::Rect)],
    snap_targets: &[u64],
    shift: bool,
) {
    let Some(project) = studio.project.as_mut() else {
        return;
    };
    let duration = view_duration.max(1);
    let threshold = ((SNAP_PX as f64 / content.width().max(1.0) as f64) * duration as f64)
        .round()
        .max(1.0) as u64;
    match gesture.kind {
        GestureKind::Move => {
            let delta_px = pointer.x - gesture.grab_x;
            let delta_ms = (delta_px as f64 / content.width().max(1.0) as f64 * duration as f64)
                .round() as i64;
            let raw = gesture.start_ms as i64 + delta_ms;
            let mut start = raw.max(0) as u64;
            if !shift {
                start = snap_time(start, snap_targets, threshold);
            }
            let lane = lane_at(rows, pointer.y).unwrap_or(gesture.lane_id);
            let clip_duration = gesture.duration_ms();
            start = clamp_start_against(project, gesture.id, lane, start, clip_duration);
            gesture.lane_id = lane;
            let _ = project.move_audio_clip(gesture.id, start, lane);
        }
        GestureKind::TrimStart => {
            let timeline_ms = x_time(content, duration, pointer.x);
            let delta = timeline_ms as i64 - gesture.start_ms as i64;
            let new_source = (gesture.source_start_ms as i64
                + (delta as f64 * gesture.speed).round() as i64)
                .clamp(0, gesture.source_end_ms.saturating_sub(1) as i64)
                as u64;
            let new_start = gesture.start_ms.saturating_add(
                ((new_source as i64 - gesture.source_start_ms as i64) as f64
                    / gesture.speed.max(1e-6))
                .round()
                .max(0.0) as u64,
            );
            let new_start = if new_source < gesture.source_start_ms {
                gesture.start_ms.saturating_sub(
                    ((gesture.source_start_ms as i64 - new_source as i64) as f64
                        / gesture.speed.max(1e-6))
                    .round()
                    .max(0.0) as u64,
                )
            } else {
                new_start
            };
            let span = gesture.source_end_ms.saturating_sub(new_source);
            let new_duration = (span as f64 / gesture.speed.max(1e-6)).round() as u64;
            if free_on_lane(
                project,
                gesture.id,
                gesture.lane_id,
                new_start,
                new_duration,
            ) && project
                .trim_audio_clip(gesture.id, AudioClipEdge::Start, new_source)
                .is_ok()
            {
                let _ = project.move_audio_clip(gesture.id, new_start, gesture.lane_id);
            }
        }
        GestureKind::TrimEnd => {
            let timeline_ms = x_time(content, duration, pointer.x);
            let end_ms = gesture.start_ms.saturating_add(gesture.duration_ms());
            let delta = timeline_ms as i64 - end_ms as i64;
            let new_source = (gesture.source_end_ms as i64
                + (delta as f64 * gesture.speed).round() as i64)
                .clamp(
                    gesture.source_start_ms.saturating_add(1) as i64,
                    full_source_end(gesture),
                );
            let _ = project.trim_audio_clip(gesture.id, AudioClipEdge::End, new_source as u64);
        }
    }
}

fn full_source_end(gesture: &AudioGesture) -> i64 {
    if gesture.source_duration_ms > 0 {
        gesture.source_duration_ms as i64
    } else {
        gesture.source_end_ms as i64
    }
}

fn near_row_boundary(rows: &[(u32, egui::Rect)], press: Option<egui::Pos2>) -> bool {
    let Some(press) = press else {
        return false;
    };
    rows.iter()
        .any(|(_, row)| (press.y - row.bottom()).abs() <= ROW_BOUNDARY_HALF)
}

fn lane_at(rows: &[(u32, egui::Rect)], y: f32) -> Option<u32> {
    rows.iter()
        .find(|(_, row)| y >= row.top() && y < row.bottom())
        .map(|(id, _)| *id)
}

fn free_on_lane(
    project: &noisetoggle_clip_studio::project::Project,
    id: u64,
    lane: u32,
    start: u64,
    duration: u64,
) -> bool {
    let end = start.saturating_add(duration);
    !project.audio_clips.iter().any(|clip| {
        clip.id != id
            && clip.lane_id == lane
            && clip.timeline_start_ms < end
            && start < clip.timeline_end_ms()
    })
}

/// Nearest start at or after zero on `lane` that does not overlap another clip.
fn clamp_start_against(
    project: &noisetoggle_clip_studio::project::Project,
    id: u64,
    lane: u32,
    desired: u64,
    duration: u64,
) -> u64 {
    let intervals: Vec<(u64, u64)> = project
        .audio_clips
        .iter()
        .filter(|clip| clip.id != id && clip.lane_id == lane)
        .map(|clip| (clip.timeline_start_ms, clip.timeline_end_ms()))
        .collect();
    clamp_start_to_intervals(&intervals, desired, duration)
}

fn clamp_start_to_intervals(intervals: &[(u64, u64)], desired: u64, duration: u64) -> u64 {
    let fits = |start: u64| {
        let end = start.saturating_add(duration);
        !intervals
            .iter()
            .any(|(left, right)| *left < end && start < *right)
    };
    if fits(desired) {
        return desired;
    }
    let mut candidates = vec![0_u64];
    for (left, right) in intervals {
        candidates.push(*right);
        candidates.push(left.saturating_sub(duration));
    }
    candidates
        .into_iter()
        .filter(|candidate| fits(*candidate))
        .min_by_key(|candidate| candidate.abs_diff(desired))
        .unwrap_or(desired)
}

fn snap_time(raw: u64, targets: &[u64], threshold: u64) -> u64 {
    let mut best = raw;
    let mut best_distance = threshold.saturating_add(1);
    for target in targets {
        let distance = target.abs_diff(raw);
        if distance <= threshold && distance < best_distance {
            best_distance = distance;
            best = *target;
        }
    }
    best
}

fn time_x(content: egui::Rect, duration: u64, ms: u64) -> f32 {
    if duration == 0 {
        content.left()
    } else {
        content.left() + content.width() * ms.min(duration) as f32 / duration as f32
    }
}

fn x_time(content: egui::Rect, duration: u64, x: f32) -> u64 {
    let fraction = ((x - content.left()) / content.width().max(1.0)).clamp(0.0, 1.0);
    (duration as f32 * fraction) as u64
}

#[allow(clippy::too_many_arguments)]
fn draw_waveform_range(
    painter: &egui::Painter,
    rect: egui::Rect,
    peaks: &[Peak],
    source_start_ms: u64,
    source_end_ms: u64,
    source_duration_ms: u64,
    color: Color32,
) {
    if peaks.is_empty() || rect.width() <= 0.0 || rect.height() < 2.0 {
        return;
    }
    let total = if source_duration_ms > 0 {
        source_duration_ms
    } else {
        source_end_ms.max(1)
    };
    let start_fraction = (source_start_ms as f64 / total as f64).clamp(0.0, 1.0);
    let end_fraction = (source_end_ms as f64 / total as f64).clamp(0.0, 1.0);
    let first = (start_fraction * peaks.len() as f64).floor() as usize;
    let last = ((end_fraction * peaks.len() as f64).ceil() as usize).min(peaks.len());
    if last <= first {
        return;
    }
    let visible = rect.intersect(painter.clip_rect());
    if !visible.is_positive() {
        return;
    }
    let center = rect.center().y;
    let amplitude = (rect.height() * 0.46).max(0.5);
    let span = (last - first) as f32;
    let columns = (rect.width().min(WAVE_COLUMNS as f32)).max(1.0) as usize;
    let step = (span as usize / columns).max(1);
    let mut index = first;
    while index < last {
        let x = rect.left() + rect.width() * (index - first) as f32 / span;
        let peak = &peaks[index];
        let high = center - amplitude * peak.max as f32 / i16::MAX as f32;
        let low = center - amplitude * peak.min as f32 / i16::MAX as f32;
        painter.line_segment(
            [egui::pos2(x, low), egui::pos2(x, high)],
            Stroke::new(0.7_f32, color),
        );
        index += step;
    }
}

fn lane_alt() -> Color32 {
    theme::tint(theme::PANEL, 255).gamma_multiply(1.06)
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn gain_label(gain: f64) -> String {
    format!("{:.0}%", (gain * 100.0).round())
}

fn timecode(milliseconds: u64) -> String {
    let total_seconds = milliseconds / 1_000;
    format!(
        "{}:{:02}.{:03}",
        total_seconds / 60,
        total_seconds % 60,
        milliseconds % 1_000
    )
}

// ------------------------------------------------------------ lane header

/// Paints one external lane header in the fixed header column and handles its
/// mute, solo and gain controls.
pub(crate) fn paint_lane_header(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    header: egui::Rect,
    row: egui::Rect,
    lane_id: u32,
    index: usize,
    studio: &mut Studio,
) {
    let clip = ui.clip_rect();
    if row.bottom() <= clip.top() || row.top() >= clip.bottom() {
        return;
    }
    let lane = studio
        .project
        .as_ref()
        .and_then(|project| project.audio_lanes.iter().find(|lane| lane.id == lane_id))
        .cloned();
    let Some(lane) = lane else {
        return;
    };
    let background = egui::Rect::from_min_max(
        egui::pos2(header.left(), row.top()),
        egui::pos2(header.right(), row.bottom()),
    );
    painter.rect_filled(
        background,
        0.0,
        if index.is_multiple_of(2) {
            theme::PANEL
        } else {
            lane_alt()
        },
    );
    let label_x = header.left() + 8.0;
    let chip = (row.height() - 12.0).clamp(14.0, 18.0);
    let solo = egui::Rect::from_center_size(
        egui::pos2(header.right() - 12.0, row.top() + 11.0),
        Vec2::splat(chip),
    );
    let mute = egui::Rect::from_center_size(
        egui::pos2(solo.left() - 4.0 - chip / 2.0, row.top() + 11.0),
        Vec2::splat(chip),
    );
    let name_width = (mute.left() - label_x - 4.0).max(20.0);
    let name = shorten(&lane.name, (name_width / 6.6).floor().max(3.0) as usize);
    painter.text(
        egui::pos2(label_x, row.top() + 11.0),
        Align2::LEFT_CENTER,
        name,
        theme::small(),
        if lane.muted {
            theme::TEXT_MUTED
        } else {
            theme::TEXT
        },
    );
    draw_chip(painter, mute, "M", lane.muted);
    draw_chip(painter, solo, "S", lane.solo);

    let gain = lane.gain.clamp(0.0, MAX_LANE_GAIN);
    let bar = egui::Rect::from_min_max(
        egui::pos2(label_x, row.bottom() - 9.0),
        egui::pos2(header.right() - 8.0, row.bottom() - 5.0),
    );
    if bar.width() > 8.0 {
        painter.rect_filled(bar, 2.0, theme::LINE_STRONG);
        let t = (gain / MAX_LANE_GAIN) as f32;
        let x = bar.left() + bar.width() * t;
        painter.rect_filled(
            egui::Rect::from_min_max(bar.min, egui::pos2(x, bar.bottom())),
            2.0,
            theme::TEXT_MUTED,
        );
        painter.circle_filled(egui::pos2(x, bar.center().y), 2.2, theme::TEXT);
    }

    let mute_response = ui
        .interact(
            mute,
            egui::Id::new(("ext-audio-lane-mute", lane.id)),
            Sense::click(),
        )
        .on_hover_text(if lane.muted {
            "Unmute this lane"
        } else {
            "Mute this lane"
        });
    if mute_response.clicked()
        && let Some(project) = studio.project.as_mut()
        && project.set_audio_lane_muted(lane.id, !lane.muted).is_ok()
    {
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
    let solo_response = ui
        .interact(
            solo,
            egui::Id::new(("ext-audio-lane-solo", lane.id)),
            Sense::click(),
        )
        .on_hover_text(if lane.solo {
            "Clear solo"
        } else {
            "Solo this lane"
        });
    if solo_response.clicked()
        && let Some(project) = studio.project.as_mut()
        && project.set_audio_lane_solo(lane.id, !lane.solo).is_ok()
    {
        studio.refresh_live_audio();
        studio.save_editor_now();
    }

    let gain_response = ui
        .interact(
            bar.expand2(Vec2::new(0.0, 1.5)),
            egui::Id::new(("ext-audio-lane-gain", lane.id)),
            Sense::click_and_drag(),
        )
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
        .on_hover_text(format!("Lane gain {}", gain_label(lane.gain)));
    let gesture_id = egui::Id::new((LANE_GAIN_GESTURE_ID, lane.id));
    if gain_response.drag_started() {
        if let Some(project) = studio.project.as_mut() {
            project.set_history_gesture(true);
        }
        ui.data_mut(|data| data.insert_temp(gesture_id, true));
    }
    if let Some(pointer) = gain_response.interact_pointer_pos()
        && (gain_response.dragged() || gain_response.clicked() || gain_response.drag_started())
    {
        let t = ((pointer.x - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
        let next = (t as f64 * MAX_LANE_GAIN).clamp(0.0, MAX_LANE_GAIN);
        if let Some(project) = studio.project.as_mut()
            && project.set_audio_lane_gain(lane.id, next).is_ok()
        {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
    }
    if ui.data(|data| data.get_temp::<bool>(gesture_id).unwrap_or(false))
        && !ui.input(|input| input.pointer.primary_down())
    {
        if let Some(project) = studio.project.as_mut() {
            project.set_history_gesture(false);
        }
        ui.data_mut(|data| data.remove::<bool>(gesture_id));
    }
}

fn draw_chip(painter: &egui::Painter, rect: egui::Rect, letter: &str, active: bool) {
    if !rect.is_positive() {
        return;
    }
    painter.rect_filled(
        rect,
        theme::R_SM as f32,
        if active {
            theme::CONTROL_ACTIVE
        } else {
            Color32::from_black_alpha(80)
        },
    );
    painter.rect_stroke(
        rect,
        theme::R_SM as f32,
        Stroke::new(1.0_f32, if active { theme::ACCENT } else { theme::LINE }),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter,
        theme::small(),
        if active {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
}

// ------------------------------------------------------------ context menu

/// Context menu for one independent audio clip.
pub(crate) fn audio_clip_menu(ui: &mut egui::Ui, studio: &mut Studio, id: u64) {
    let Some(clip) = studio
        .project
        .as_ref()
        .and_then(|project| project.audio_clips.iter().find(|clip| clip.id == id))
        .cloned()
    else {
        return;
    };
    let video_end = studio
        .project
        .as_ref()
        .map_or(0, |project| project.video_end_ms());
    let can_relink = studio
        .project
        .as_ref()
        .is_some_and(|project| project.can_relink_audio(id));

    if theme::menu_item(ui, Some(icons::SCISSORS), "Split at playhead", None).clicked() {
        split_clip_at_playhead(studio, id);
        ui.close();
    }
    if theme::menu_item_danger(ui, Some(icons::TRASH), "Delete").clicked() {
        delete_clip(studio, id);
        ui.close();
    }
    ui.menu_button("Volume", |ui| {
        for percent in [0, 25, 50, 75, 100, 125, 150, 200] {
            let label = format!("{percent}%");
            let selected = (clip.gain * 100.0).round() as i32 == percent;
            if theme::menu_item(ui, selected.then_some(icons::CHECK), &label, None).clicked() {
                set_clip_gain(studio, id, percent as f64 / 100.0);
                ui.close();
            }
        }
    });
    ui.menu_button("Fade in", |ui| {
        for ms in [0_u64, 50, 250, 500, 1_000] {
            let label = if ms == 0 {
                "None".to_owned()
            } else {
                format!("{ms} ms")
            };
            let selected = clip.fade_in_ms == ms;
            if theme::menu_item(ui, selected.then_some(icons::CHECK), &label, None).clicked() {
                set_clip_fades(studio, id, ms, clip.fade_out_ms);
                ui.close();
            }
        }
    });
    ui.menu_button("Fade out", |ui| {
        for ms in [0_u64, 50, 250, 500, 1_000] {
            let label = if ms == 0 {
                "None".to_owned()
            } else {
                format!("{ms} ms")
            };
            let selected = clip.fade_out_ms == ms;
            if theme::menu_item(ui, selected.then_some(icons::CHECK), &label, None).clicked() {
                set_clip_fades(studio, id, clip.fade_in_ms, ms);
                ui.close();
            }
        }
    });
    let mute = if clip.muted { "Unmute" } else { "Mute" };
    if theme::menu_item(
        ui,
        Some(if clip.muted {
            icons::SPEAKER_SLASH
        } else {
            icons::SPEAKER_HIGH
        }),
        mute,
        None,
    )
    .clicked()
    {
        set_clip_muted(studio, id, !clip.muted);
        ui.close();
    }
    if clip.timeline_end_ms() > video_end
        && theme::menu_item(ui, Some(icons::CROP), "Trim to video end", None).clicked()
    {
        trim_to_video_end(studio, id);
        ui.close();
    }
    if can_relink && theme::menu_item(ui, Some(icons::LINK), "Relink", None).clicked() {
        relink_clip(studio, id);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::SLIDERS_HORIZONTAL), "Properties", None).clicked() {
        studio.select_timeline_item(TimelineItem::AudioClip { id }, false);
        super::editor::select_editor_tool(ui, super::editor::EditorTool::Audio);
        ui.close();
    }
}

fn split_clip_at_playhead(studio: &mut Studio, id: u64) {
    let playhead = studio.playhead_ms;
    if let Some(project) = studio.project.as_mut()
        && project.split_audio_clip(id, playhead).is_ok()
    {
        studio.revalidate_timeline_selection();
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn delete_clip(studio: &mut Studio, id: u64) {
    if let Some(project) = studio.project.as_mut()
        && project.delete_audio_clip(id).is_ok()
    {
        studio.revalidate_timeline_selection();
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn set_clip_gain(studio: &mut Studio, id: u64, gain: f64) {
    if let Some(project) = studio.project.as_mut()
        && project.set_audio_clip_gain(id, gain).is_ok()
    {
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn set_clip_muted(studio: &mut Studio, id: u64, muted: bool) {
    if let Some(project) = studio.project.as_mut()
        && project.set_audio_clip_muted(id, muted).is_ok()
    {
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn set_clip_fades(studio: &mut Studio, id: u64, fade_in_ms: u64, fade_out_ms: u64) {
    if let Some(project) = studio.project.as_mut()
        && project
            .set_audio_clip_fades(id, fade_in_ms, fade_out_ms)
            .is_ok()
    {
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn trim_to_video_end(studio: &mut Studio, id: u64) {
    let Some((clip, video_end)) = studio.project.as_ref().and_then(|project| {
        project
            .audio_clips
            .iter()
            .find(|clip| clip.id == id)
            .map(|clip| (clip.clone(), project.video_end_ms()))
    }) else {
        return;
    };
    if clip.timeline_start_ms >= video_end {
        return;
    }
    let wanted = video_end.saturating_sub(clip.timeline_start_ms);
    let source = clip
        .source_start_ms
        .saturating_add((wanted as f64 * clip.effective_speed()).round() as u64)
        .min(clip.full_source_end_ms());
    if let Some(project) = studio.project.as_mut()
        && project
            .trim_audio_clip(id, AudioClipEdge::End, source)
            .is_ok()
    {
        studio.revalidate_timeline_selection();
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

fn relink_clip(studio: &mut Studio, id: u64) {
    if let Some(project) = studio.project.as_mut()
        && project.relink_audio_clip(id).is_ok()
    {
        studio.revalidate_timeline_selection();
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
}

// -------------------------------------------------------------- inspector

/// Inspector page for the selected independent audio clip.
pub(crate) fn audio_clip_inspector(ui: &mut egui::Ui, studio: &mut Studio, id: u64) {
    let Some(clip) = studio
        .project
        .as_ref()
        .and_then(|project| project.audio_clips.iter().find(|clip| clip.id == id))
        .cloned()
    else {
        ui.label(theme::muted_text(
            "That audio clip is no longer on the timeline.",
        ));
        return;
    };
    let lane_name = studio
        .project
        .as_ref()
        .and_then(|project| {
            project
                .audio_lanes
                .iter()
                .find(|lane| lane.id == clip.lane_id)
                .map(|lane| lane.name.clone())
        })
        .unwrap_or_else(|| "Audio lane".to_owned());
    let video_end = studio
        .project
        .as_ref()
        .map_or(0, |project| project.video_end_ms());
    let can_relink = studio
        .project
        .as_ref()
        .is_some_and(|project| project.can_relink_audio(id));

    theme::section_title(ui, &clip.name);
    ui.label(theme::small_text(format!(
        "{} → {} · {} · lane {}",
        timecode(clip.timeline_start_ms),
        timecode(clip.timeline_end_ms()),
        clip.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio file"),
        lane_name
    )));
    ui.add_space(theme::S2);

    let width = ui.available_width().max(120.0);
    let mut gain = (clip.gain as f32).clamp(0.0, MAX_LANE_GAIN as f32);
    ui.label(theme::small_text("Volume"));
    let response = theme::slider(ui, &mut gain, 0.0..=(MAX_LANE_GAIN as f32), width);
    if response.drag_started()
        && let Some(project) = studio.project.as_mut()
    {
        project.set_history_gesture(true);
    }
    if response.changed() {
        set_clip_gain(studio, id, gain as f64);
    }
    if response.drag_stopped() {
        if let Some(project) = studio.project.as_mut() {
            project.set_history_gesture(false);
        }
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
    ui.label(theme::small_text(gain_label(gain as f64)));

    let mut muted = clip.muted;
    if ui.checkbox(&mut muted, "Mute this clip").changed() {
        set_clip_muted(studio, id, muted);
    }

    ui.add_space(theme::S2);
    theme::divider(ui);
    ui.add_space(theme::S2);
    let max_fade = (clip.timeline_duration_ms() / 2).clamp(1, 60_000) as f32;
    let mut fade_in = (clip.fade_in_ms.min(max_fade as u64) as f32).min(max_fade);
    let mut fade_out = (clip.fade_out_ms.min(max_fade as u64) as f32).min(max_fade);
    ui.label(theme::small_text("Fade in"));
    let fade_in_response = theme::slider(ui, &mut fade_in, 0.0..=max_fade, width);
    ui.label(theme::small_text("Fade out"));
    let fade_out_response = theme::slider(ui, &mut fade_out, 0.0..=max_fade, width);
    if (fade_in_response.drag_started() || fade_out_response.drag_started())
        && let Some(project) = studio.project.as_mut()
    {
        project.set_history_gesture(true);
    }
    if fade_in_response.changed() || fade_out_response.changed() {
        set_clip_fades(studio, id, fade_in as u64, fade_out as u64);
    }
    if fade_in_response.drag_stopped() || fade_out_response.drag_stopped() {
        if let Some(project) = studio.project.as_mut() {
            project.set_history_gesture(false);
        }
        studio.refresh_live_audio();
        studio.save_editor_now();
    }
    ui.label(theme::small_text(format!(
        "{:.0} ms in · {:.0} ms out",
        fade_in, fade_out
    )));

    ui.add_space(theme::S2);
    theme::divider(ui);
    ui.add_space(theme::S2);
    if clip.timeline_end_ms() > video_end
        && theme::button_sized(
            ui,
            theme::Kind::Secondary,
            Some(icons::CROP),
            "Trim to video end",
            theme::H_SM,
            false,
        )
        .clicked()
    {
        trim_to_video_end(studio, id);
    }
    if can_relink
        && theme::button_sized(
            ui,
            theme::Kind::Secondary,
            Some(icons::LINK),
            "Relink to the video clip",
            theme::H_SM,
            false,
        )
        .clicked()
    {
        relink_clip(studio, id);
    }
    if theme::button_sized(
        ui,
        theme::Kind::Ghost,
        Some(icons::SCISSORS),
        "Split at playhead",
        theme::H_SM,
        false,
    )
    .clicked()
    {
        split_clip_at_playhead(studio, id);
    }
    if theme::button_sized(
        ui,
        theme::Kind::Ghost,
        Some(icons::TRASH),
        "Delete clip",
        theme::H_SM,
        false,
    )
    .clicked()
    {
        delete_clip(studio, id);
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use noisetoggle_clip_studio::project::Project;
    use std::path::PathBuf;

    fn project() -> Project {
        Project::new(PathBuf::from("fixtures/video.mp4"), 10_000)
    }

    #[test]
    fn x_time_and_time_x_round_trip() {
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 0.0), Vec2::new(1_000.0, 40.0));
        for ms in [0_u64, 1_000, 5_000, 10_000] {
            let x = time_x(rect, 10_000, ms);
            assert_eq!(x_time(rect, 10_000, x), ms);
        }
        assert_eq!(x_time(rect, 10_000, -100.0), 0);
        assert_eq!(x_time(rect, 10_000, 99_999.0), 10_000);
    }

    #[test]
    fn drop_position_maps_the_pointer_fraction_over_the_timeline() {
        // Same rect/duration the drop target registers: a pointer at the
        // midpoint lands half-way through the visible timeline.
        let rect = egui::Rect::from_min_size(egui::pos2(40.0, 12.0), Vec2::new(800.0, 300.0));
        assert_eq!(x_time(rect, 12_000, 440.0), 6_000);
        assert_eq!(x_time(rect, 12_000, 40.0), 0);
        assert_eq!(x_time(rect, 12_000, 840.0), 12_000);
    }

    #[test]
    fn snap_picks_the_nearest_target_inside_the_threshold() {
        let targets = [0, 1_000, 2_000, 9_500];
        assert_eq!(snap_time(1_020, &targets, 50), 1_000);
        assert_eq!(snap_time(1_080, &targets, 50), 1_080);
        assert_eq!(snap_time(9_470, &targets, 50), 9_500);
        assert_eq!(snap_time(500, &targets, 0), 500);
    }

    #[test]
    fn clamp_start_moves_to_the_nearest_free_gap() {
        let intervals = [(1_000_u64, 2_000_u64), (3_000, 4_000)];
        // Desired start overlaps the first clip; the nearest legal position is
        // immediately after it.
        assert_eq!(clamp_start_to_intervals(&intervals, 1_500, 500), 2_000);
        // Desired end overlaps the second clip; the nearest legal position is
        // immediately before it.
        assert_eq!(clamp_start_to_intervals(&intervals, 2_700, 500), 2_500);
        // A free position is left untouched.
        assert_eq!(clamp_start_to_intervals(&intervals, 4_000, 500), 4_000);
    }

    #[test]
    fn drop_lane_hint_requires_an_existing_free_lane() {
        let lanes = vec![
            AudioLane {
                id: 1,
                name: "Music".to_owned(),
                ..AudioLane::default()
            },
            AudioLane {
                id: 2,
                name: "Voice".to_owned(),
                ..AudioLane::default()
            },
        ];
        assert_eq!(drop_lane_hint(Some(1), &lanes, |_| true), Some(1));
        assert_eq!(drop_lane_hint(Some(1), &lanes, |_| false), None);
        assert_eq!(drop_lane_hint(Some(9), &lanes, |_| true), None);
        assert_eq!(drop_lane_hint(None, &lanes, |_| true), None);
    }

    #[test]
    fn add_audio_clip_uses_the_first_free_lane_at_the_drop_position() {
        let mut project = project();
        project
            .add_audio_clip(PathBuf::from("music.mp3"), None, 4_000, 0, None)
            .unwrap();
        project
            .add_audio_clip(PathBuf::from("voice.wav"), None, 1_000, 500, None)
            .unwrap();
        assert_eq!(project.audio_lanes.len(), 2);
        assert_eq!(project.audio_clips.len(), 2);
        assert_ne!(
            project.audio_clips[0].lane_id,
            project.audio_clips[1].lane_id
        );
    }
}
