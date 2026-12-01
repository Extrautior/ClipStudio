use super::icons;
use super::theme;
use super::*;
use eframe::egui::{pos2, vec2};
use noisetoggle_clip_studio::project::FitMode;

const CROP_SESSION_ID: &str = "clip-studio-crop-session";
const CROP_HANDLE_HIT_RADIUS: f32 = 12.0;
const MIN_CROP_SIZE_POINTS: f64 = 8.0;

/// Pointer target for crop gestures.
///
/// Handles are centred on the crop edges, so half of each handle sits outside
/// the image. The interaction rectangle reaches one handle radius past the
/// image on every side; that keeps edge and corner handles grabbable when the
/// crop touches or exceeds the visible preview.
pub(super) fn interaction_rect(image_rect: egui::Rect) -> egui::Rect {
    image_rect.expand(CROP_HANDLE_HIT_RADIUS + 4.0)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum CropAspect {
    #[default]
    Free,
    Original,
    Landscape16x9,
    Portrait9x16,
    Square,
    Classic4x3,
}

impl CropAspect {
    fn label(self) -> &'static str {
        match self {
            Self::Free => "Free",
            Self::Original => "Original",
            Self::Landscape16x9 => "16:9",
            Self::Portrait9x16 => "9:16",
            Self::Square => "1:1",
            Self::Classic4x3 => "4:3",
        }
    }

    fn ratio(self, source_width: f64, source_height: f64) -> Option<f64> {
        match self {
            Self::Free => None,
            Self::Original => Some(source_width / source_height),
            Self::Landscape16x9 => Some(16.0 / 9.0),
            Self::Portrait9x16 => Some(9.0 / 16.0),
            Self::Square => Some(1.0),
            Self::Classic4x3 => Some(4.0 / 3.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CropHandle {
    New,
    Move,
    North,
    NorthEast,
    East,
    SouthEast,
    South,
    SouthWest,
    West,
    NorthWest,
}

impl CropHandle {
    fn cursor(self) -> egui::CursorIcon {
        match self {
            Self::New => egui::CursorIcon::Crosshair,
            Self::Move => egui::CursorIcon::Move,
            Self::North | Self::South => egui::CursorIcon::ResizeVertical,
            Self::East | Self::West => egui::CursorIcon::ResizeHorizontal,
            Self::NorthEast | Self::SouthWest => egui::CursorIcon::ResizeNeSw,
            Self::NorthWest | Self::SouthEast => egui::CursorIcon::ResizeNwSe,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CropBounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl CropBounds {
    fn full() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        }
    }

    fn from_crop(crop: &noisetoggle_clip_studio::project::CropRect) -> Self {
        Self {
            left: crop.left,
            top: crop.top,
            right: 1.0 - crop.right,
            bottom: 1.0 - crop.bottom,
        }
        .clamped()
    }

    fn to_crop(self) -> noisetoggle_clip_studio::project::CropRect {
        let bounds = self.clamped();
        noisetoggle_clip_studio::project::CropRect {
            left: bounds.left,
            top: bounds.top,
            right: 1.0 - bounds.right,
            bottom: 1.0 - bounds.bottom,
        }
    }

    fn overlay_bounds(self) -> [f64; 4] {
        [self.left, self.top, self.width(), self.height()]
    }

    fn width(self) -> f64 {
        self.right - self.left
    }

    fn height(self) -> f64 {
        self.bottom - self.top
    }

    fn clamped(self) -> Self {
        let left = self.left.clamp(0.0, 1.0);
        let top = self.top.clamp(0.0, 1.0);
        let right = self.right.clamp(left, 1.0);
        let bottom = self.bottom.clamp(top, 1.0);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn moved(self, delta_x: f64, delta_y: f64) -> Self {
        let delta_x = delta_x.clamp(-self.left, 1.0 - self.right);
        let delta_y = delta_y.clamp(-self.top, 1.0 - self.bottom);
        Self {
            left: self.left + delta_x,
            top: self.top + delta_y,
            right: self.right + delta_x,
            bottom: self.bottom + delta_y,
        }
    }

    fn dragged(
        self,
        handle: CropHandle,
        anchor: (f64, f64),
        pointer: (f64, f64),
        aspect: CropAspect,
        source_size: (u32, u32),
    ) -> Self {
        let source_width = f64::from(source_size.0.max(1));
        let source_height = f64::from(source_size.1.max(1));
        if handle == CropHandle::Move {
            return self.moved(pointer.0 - anchor.0, pointer.1 - anchor.1);
        }
        if handle == CropHandle::New {
            return match aspect.ratio(source_width, source_height) {
                Some(ratio) => {
                    new_fixed_bounds(anchor, pointer, ratio, source_width, source_height)
                }
                None => new_free_bounds(anchor, pointer, source_width, source_height),
            };
        }
        match aspect.ratio(source_width, source_height) {
            Some(ratio) => fixed_resize(self, handle, pointer, ratio, source_width, source_height),
            None => free_resize(self, handle, pointer, source_width, source_height),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CropDrag {
    handle: CropHandle,
    anchor: (f64, f64),
    initial: CropBounds,
}

#[derive(Clone, Debug)]
struct CropSession {
    project_clip: Option<String>,
    segment_index: usize,
    bounds: CropBounds,
    /// Crop saved on the project (last Apply, or the value when the panel
    /// opened). Cancel and Close return the preview to this crop.
    baseline: CropBounds,
    aspect: CropAspect,
    source_size: (u32, u32),
    drag: Option<CropDrag>,
    undo: Vec<(CropBounds, CropAspect)>,
    redo: Vec<(CropBounds, CropAspect)>,
}

impl CropSession {
    fn new(
        project_clip: Option<String>,
        segment_index: usize,
        crop: CropBounds,
        source_size: (u32, u32),
    ) -> Self {
        Self {
            project_clip,
            segment_index,
            bounds: crop,
            baseline: crop,
            aspect: CropAspect::Free,
            source_size,
            drag: None,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    fn geometry(&self) -> (CropBounds, CropAspect) {
        (self.bounds, self.aspect)
    }

    fn has_unapplied(&self) -> bool {
        self.bounds != self.baseline
    }

    /// Records that the draft was written to the project, so Cancel and Close
    /// keep it instead of reverting it.
    fn mark_applied(&mut self) {
        self.baseline = self.bounds;
    }

    /// Discards the working draft and returns to the last saved crop.
    fn revert(&mut self) {
        self.bounds = self.baseline;
        self.aspect = CropAspect::Free;
        self.drag = None;
        self.undo.clear();
        self.redo.clear();
    }

    fn update_source_size(&mut self, size: (u32, u32)) {
        if size == self.source_size || size.0 == 0 || size.1 == 0 {
            return;
        }
        self.source_size = size;
        if self.aspect != CropAspect::Free {
            self.bounds = fitted_bounds(self.aspect, size);
        }
    }
}

pub(super) fn sync_tool(studio: &mut Studio, context: &egui::Context) {
    let active = editor::active_editor_tool_at(context) == Some(EditorTool::Crop);
    let existing = load_session(context);
    if !active {
        if existing.is_some() {
            discard_session(studio, context);
        }
        return;
    }

    let Some(index) = studio.selected_segment else {
        finish_and_leave(studio, context);
        return;
    };
    let Some(project) = studio.project.as_ref() else {
        return;
    };
    let Some(segment) = project.segments.get(index) else {
        return;
    };
    let needs_new_session = existing.as_ref().is_none_or(|session| {
        session.segment_index != index || session.project_clip != studio.project_clip
    });
    if !needs_new_session {
        // Playback is never paused or moved while the session is alive: the
        // clean-source preview simply follows the segment on screen.
        studio.set_crop_preview(true);
        studio.set_crop_preview_segment(Some(index));
        return;
    }

    let bounds = CropBounds::from_crop(&segment.transform.crop);
    let plan = session_entry_plan(project, index, studio.playhead_ms, studio.playback_paused());
    let source_size = studio
        .segment_preview_dimensions(index)
        .or_else(|| studio.preview_dimensions())
        .unwrap_or((1920, 1080));

    studio.set_crop_preview(true);
    studio.set_crop_preview_segment(Some(index));
    if plan.pause_playback && !studio.playback_paused() {
        // `session_entry_plan` keeps this false; the branch stays as the one
        // auditable place where entering Crop could ever touch playback.
        studio.toggle_playback();
    }
    if let Some(playhead) = plan
        .seek_to
        .filter(|playhead| *playhead != studio.playhead_ms)
    {
        studio.set_playhead(playhead);
    }
    studio.set_status("Cropping the selected clip — playback stays available".to_owned());
    store_session(
        context,
        CropSession::new(studio.project_clip.clone(), index, bounds, source_size),
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SessionEntryPlan {
    /// Only ever set when playback is already paused and the playhead sits on
    /// another clip, so the first edited frame matches the selected clip.
    seek_to: Option<u64>,
    /// Entering or rebinding the Crop panel must never pause playback.
    pause_playback: bool,
}

fn session_entry_plan(
    project: &noisetoggle_clip_studio::project::Project,
    selected: usize,
    playhead: u64,
    playback_paused: bool,
) -> SessionEntryPlan {
    SessionEntryPlan {
        seek_to: playback_paused
            .then(|| pinned_playhead_for_segment(project, selected, playhead))
            .flatten(),
        pause_playback: false,
    }
}

fn pinned_playhead_for_segment(
    project: &noisetoggle_clip_studio::project::Project,
    selected: usize,
    playhead: u64,
) -> Option<u64> {
    let span = project
        .timeline_map()
        .spans
        .into_iter()
        .find(|span| span.segment_index == selected)?;
    let last_visible_ms = span
        .timeline_end_ms
        .saturating_sub(1)
        .max(span.timeline_start_ms);
    (playhead < span.timeline_start_ms || playhead > last_visible_ms)
        .then(|| playhead.clamp(span.timeline_start_ms, last_visible_ms))
}

pub(super) fn close_session(studio: &mut Studio, context: &egui::Context) {
    finish_and_leave(studio, context);
}

pub(super) fn preview_interaction(
    studio: &mut Studio,
    ui: &egui::Ui,
    response: &egui::Response,
    image_rect: egui::Rect,
) -> bool {
    sync_tool(studio, ui.ctx());
    let Some(mut session) = load_session(ui.ctx()) else {
        return false;
    };

    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        cancel_session(studio, ui.ctx());
        return true;
    }

    // The panel stays open while playback runs. Handles are only live while
    // the cropped clip is the frame on screen; elsewhere the preview renders
    // that other clip normally and dragging must not edit this crop.
    let visible = studio.preview_segment() == Some(session.segment_index);
    if visible {
        if let Some(source_size) = studio.segment_preview_dimensions(session.segment_index) {
            session.update_source_size(source_size);
        }

        if response.drag_started()
            && let Some(origin) = ui.input(|input| input.pointer.press_origin())
            && let Some(handle) = press_handle(origin, response.rect, image_rect, session.bounds)
        {
            session.drag = Some(CropDrag {
                handle,
                anchor: pointer_to_normalized(origin, image_rect),
                initial: session.bounds,
            });
        }

        if session.drag.is_some()
            && let Some(pointer) = response.interact_pointer_pos()
            && let Some(drag) = session.drag
        {
            session.bounds = drag.initial.dragged(
                drag.handle,
                drag.anchor,
                pointer_to_normalized(pointer, image_rect),
                session.aspect,
                session.source_size,
            );
            ui.ctx().request_repaint();
        }
        if response.drag_stopped() {
            if let Some(drag) = session.drag
                && drag.initial != session.bounds
            {
                let previous = (drag.initial, session.aspect);
                push_crop_undo(&mut session, previous);
            }
            session.drag = None;
        } else if !ui.input(|input| input.pointer.primary_down()) {
            session.drag = None;
        }

        if response.hovered()
            && let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
        {
            let handle = session.drag.map_or_else(
                || handle_at(pointer, image_rect, session.bounds),
                |drag| drag.handle,
            );
            ui.ctx().set_cursor_icon(handle.cursor());
        }
    } else {
        session.drag = None;
    }

    studio.set_crop_preview(true);
    studio.set_crop_preview_segment(Some(session.segment_index));
    studio.show_crop_selection(visible.then(|| session.bounds.overlay_bounds()));
    store_session(ui.ctx(), session);
    true
}

pub(super) fn history_shortcut(studio: &mut Studio, context: &egui::Context, redo: bool) -> bool {
    sync_tool(studio, context);
    let Some(mut session) = load_session(context) else {
        return false;
    };
    let changed = if redo {
        redo_crop(&mut session)
    } else {
        undo_crop(&mut session)
    };
    if changed {
        let visible = studio.preview_segment() == Some(session.segment_index);
        studio.show_crop_selection(visible.then(|| session.bounds.overlay_bounds()));
        context.request_repaint();
    }
    store_session(context, session);
    true
}

pub(super) fn has_draft(context: &egui::Context) -> bool {
    load_session(context).is_some()
}

pub(super) fn can_undo(context: &egui::Context) -> bool {
    load_session(context).is_some_and(|session| !session.undo.is_empty())
}

pub(super) fn can_redo(context: &egui::Context) -> bool {
    load_session(context).is_some_and(|session| !session.redo.is_empty())
}

pub(super) fn change_history(studio: &mut Studio, ui: &egui::Ui, redo: bool) {
    let _ = history_shortcut(studio, ui.ctx(), redo);
}

pub(super) fn crop_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    sync_tool(studio, ui.ctx());
    let Some(mut session) = load_session(ui.ctx()) else {
        ui.label(theme::small_text("Choose a clip to crop."));
        return;
    };

    if let Some(source_size) = studio.segment_preview_dimensions(session.segment_index) {
        session.update_source_size(source_size);
    }

    // Playback keeps running while this panel is open. The clean source frame
    // and the crop frame only replace the preview while the cropped clip is
    // the one on screen; other clips render normally.
    let visible = studio.preview_segment() == Some(session.segment_index);
    studio.set_crop_preview(true);
    studio.set_crop_preview_segment(Some(session.segment_index));
    studio.show_crop_selection(visible.then(|| session.bounds.overlay_bounds()));

    let guidance = if visible {
        "Drag the frame or its handles on the video."
    } else {
        "Play or seek to the crop clip to adjust its frame."
    };
    ui.label(theme::small_text(guidance)).on_hover_text(
        "Drag inside the frame to move it, drag a handle to resize, or drag outside to draw a new frame. Edits stay a draft until Apply. Playback is not paused.",
    );

    // Draft history sits beside the aspect presets it affects.
    let mut undo = false;
    let mut redo = false;
    ui.add_space(theme::S2);
    ui.horizontal(|ui| {
        ui.label(theme::section_text("Aspect"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_enabled_ui(!session.redo.is_empty(), |ui| {
                if theme::icon_button_sized(
                    ui,
                    icons::ARROW_CLOCKWISE,
                    "Redo crop change",
                    theme::H_SM,
                    false,
                )
                .clicked()
                {
                    redo = true;
                }
            });
            ui.add_enabled_ui(!session.undo.is_empty(), |ui| {
                if theme::icon_button_sized(
                    ui,
                    icons::ARROW_COUNTER_CLOCKWISE,
                    "Undo crop change",
                    theme::H_SM,
                    false,
                )
                .clicked()
                {
                    undo = true;
                }
            });
        });
    });
    ui.add_space(2.0);
    let mut aspect_clicked = None;
    ui.horizontal_wrapped(|ui| {
        for aspect in [
            CropAspect::Free,
            CropAspect::Original,
            CropAspect::Landscape16x9,
            CropAspect::Portrait9x16,
            CropAspect::Square,
            CropAspect::Classic4x3,
        ] {
            if aspect_chip(ui, aspect.label(), session.aspect == aspect).clicked() {
                aspect_clicked = Some(aspect);
            }
        }
    });
    if let Some(aspect) = aspect_clicked {
        let before = session.geometry();
        session.aspect = aspect;
        session.bounds = fitted_bounds(aspect, session.source_size);
        session.drag = None;
        if before != session.geometry() {
            push_crop_undo(&mut session, before);
        }
    }
    let mut locked = session.aspect != CropAspect::Free;
    if theme::switch_row(ui, "Lock aspect ratio", None, &mut locked)
        .on_hover_text("Locked ratios keep their shape while handles move")
        .changed()
    {
        let before = session.geometry();
        session.aspect = if locked {
            CropAspect::Original
        } else {
            CropAspect::Free
        };
        if locked {
            session.bounds = fitted_bounds(session.aspect, session.source_size);
        }
        if before != session.geometry() {
            push_crop_undo(&mut session, before);
        }
        session.drag = None;
    }

    let pixel_width = session.bounds.width() * f64::from(session.source_size.0);
    let pixel_height = session.bounds.height() * f64::from(session.source_size.1);
    theme::detail_row(
        ui,
        "Source",
        &format!("{} × {}", session.source_size.0, session.source_size.1),
    );
    ui.scope(|ui| {
        theme::detail_row(
            ui,
            "Crop",
            &format!(
                "{} × {}",
                pixel_width.round() as u32,
                pixel_height.round() as u32
            ),
        );
    })
    .response
    .on_hover_text(
        "Crop coordinates use the rotated source frame, before clip rotation and scale.",
    );

    let mut reset = false;
    let mut close = false;
    let mut cancel = false;
    let mut apply = false;
    ui.add_space(theme::S2);
    ui.horizontal_wrapped(|ui| {
        if theme::primary_button(ui, "Apply")
            .on_hover_text(
                "Save this crop as one undoable edit. The panel stays open for further adjustment.",
            )
            .clicked()
        {
            apply = true;
        }
        if theme::secondary_button(ui, "Cancel")
            .on_hover_text(
                "Discard unapplied crop changes and close the panel (Esc). Applied crops stay.",
            )
            .clicked()
        {
            cancel = true;
        }
        if theme::ghost_button(ui, "Reset")
            .on_hover_text("Restore the full source frame")
            .clicked()
        {
            reset = true;
        }
        if theme::icon_button_sized(
            ui,
            icons::X,
            "Close the Crop panel. The last applied crop stays; unapplied changes are discarded.",
            theme::H,
            false,
        )
        .clicked()
        {
            close = true;
        }
    });

    if undo {
        undo_crop(&mut session);
    }
    if redo {
        redo_crop(&mut session);
    }
    if reset {
        let before = session.geometry();
        session.bounds = CropBounds::full();
        session.aspect = CropAspect::Free;
        session.drag = None;
        if before != session.geometry() {
            push_crop_undo(&mut session, before);
        }
    }

    let _ = theme::disclosure(ui, "crop-precise", "Precise crop", false, |ui| {
        precise_crop_controls(ui, &mut session);
    });
    let _ = theme::disclosure(ui, "crop-format-motion", "Format & motion", false, |ui| {
        format_and_motion_controls(studio, ui);
    });

    store_session(ui.ctx(), session);
    if apply {
        // Saving must not close the panel; the draft's baseline is updated so
        // Cancel/Close keep the crop that was just committed.
        apply_session(studio, ui.ctx());
    } else if cancel {
        cancel_session(studio, ui.ctx());
    } else if close {
        studio.set_status("Crop panel closed — last applied crop kept".to_owned());
        finish_and_leave(studio, ui.ctx());
    }
}

fn precise_crop_controls(ui: &mut egui::Ui, session: &mut CropSession) {
    let mut left = session.bounds.left * 100.0;
    let mut top = session.bounds.top * 100.0;
    let mut width = session.bounds.width() * 100.0;
    let mut height = session.bounds.height() * 100.0;
    ui.label(theme::small_text("Percent of the rotated source frame."));
    let mut changed = false;
    for (label, value) in [
        ("X", &mut left),
        ("Y", &mut top),
        ("W", &mut width),
        ("H", &mut height),
    ] {
        ui.horizontal(|ui| {
            theme::sized_label(ui, [54.0, 20.0], egui::Label::new(theme::small_text(label)));
            changed |= ui
                .add(
                    egui::DragValue::new(value)
                        .range(0.0..=100.0)
                        .speed(0.1)
                        .suffix("%"),
                )
                .changed();
        });
    }
    if changed {
        let before = session.geometry();
        let minimum_width = (MIN_CROP_SIZE_POINTS / f64::from(session.source_size.0)) * 100.0;
        let minimum_height = (MIN_CROP_SIZE_POINTS / f64::from(session.source_size.1)) * 100.0;
        width = width.max(minimum_width).min(100.0 - left);
        height = height.max(minimum_height).min(100.0 - top);
        left = left.min(100.0 - width);
        top = top.min(100.0 - height);
        session.bounds = CropBounds {
            left: left / 100.0,
            top: top / 100.0,
            right: (left + width) / 100.0,
            bottom: (top + height) / 100.0,
        };
        session.aspect = CropAspect::Free;
        if before != session.geometry() {
            push_crop_undo(session, before);
        }
    }
}

fn push_crop_undo(session: &mut CropSession, previous: (CropBounds, CropAspect)) {
    if session.undo.last().copied() != Some(previous) {
        session.undo.push(previous);
        if session.undo.len() > 32 {
            session.undo.remove(0);
        }
    }
    session.redo.clear();
}

fn undo_crop(session: &mut CropSession) -> bool {
    let Some(previous) = session.undo.pop() else {
        return false;
    };
    session.redo.push(session.geometry());
    (session.bounds, session.aspect) = previous;
    session.drag = None;
    true
}

fn redo_crop(session: &mut CropSession) -> bool {
    let Some(next) = session.redo.pop() else {
        return false;
    };
    session.undo.push(session.geometry());
    (session.bounds, session.aspect) = next;
    session.drag = None;
    true
}

fn format_and_motion_controls(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(index) = studio.selected_segment else {
        return;
    };
    let Some(segment) = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .cloned()
    else {
        return;
    };
    let mut transform = segment.transform.clone();
    let mut filters = segment.filters.clone();
    let mut fade_in = segment.video_fade_in_ms;
    let mut fade_out = segment.video_fade_out_ms;
    let mut audio_fade_in = segment.audio_fade_in_ms;
    let mut audio_fade_out = segment.audio_fade_out_ms;
    let mut changed = false;
    let mut fit = transform.fit;
    if theme::segmented(
        ui,
        &mut fit,
        &[
            (FitMode::Fit, "Fit"),
            (FitMode::Fill, "Fill"),
            (FitMode::Stretch, "Stretch"),
        ],
    ) {
        transform.fit = fit;
        changed = true;
    }
    changed |= slider_row_f64(ui, "Scale", &mut transform.scale, 0.1, 4.0, 2);
    changed |= slider_row_f64(
        ui,
        "Rotation",
        &mut transform.rotation_degrees,
        -180.0,
        180.0,
        0,
    );
    ui.add_space(theme::S1);
    ui.label(
        RichText::new("Fades")
            .font(theme::semibold(theme::SIZE_SMALL))
            .color(theme::TEXT),
    );
    for (label, id, value) in [
        ("Video in", "crop-video-fade-in", &mut fade_in),
        ("Video out", "crop-video-fade-out", &mut fade_out),
        ("Audio in", "crop-audio-fade-in", &mut audio_fade_in),
        ("Audio out", "crop-audio-fade-out", &mut audio_fade_out),
    ] {
        ui.horizontal(|ui| {
            theme::sized_label(ui, [70.0, 20.0], egui::Label::new(theme::small_text(label)));
            changed |= super::timecode_field(
                ui,
                egui::Id::new(id),
                value,
                0,
                5_000,
                &format!("{label} fade duration"),
            );
        });
    }
    ui.add_space(theme::S1);
    changed |= theme::switch_row(ui, "Color filters", None, &mut filters.enabled).changed();
    changed |= slider_row_f64(ui, "Brightness", &mut filters.brightness, -1.0, 1.0, 2);
    changed |= slider_row_f64(ui, "Contrast", &mut filters.contrast, 0.0, 3.0, 2);
    changed |= slider_row_f64(ui, "Saturation", &mut filters.saturation, 0.0, 3.0, 2);
    changed |= slider_row_f64(ui, "Gamma", &mut filters.gamma, 0.1, 4.0, 2);
    changed |= slider_row_f64(ui, "Sharpen", &mut filters.sharpen, 0.0, 2.0, 2);

    if changed && let Some(project) = &mut studio.project {
        let result = project.edit_segment(index, |segment| {
            segment.transform = transform;
            segment.filters = filters;
            segment.video_fade_in_ms = fade_in;
            segment.video_fade_out_ms = fade_out;
            segment.audio_fade_in_ms = audio_fade_in;
            segment.audio_fade_out_ms = audio_fade_out;
            Ok(())
        });
        match result {
            Ok(()) => studio.save_editor_now(),
            Err(error) => studio.set_error(error),
        }
    }
}

/// Small wrapping aspect-ratio chip drawn in the segmented style.
fn aspect_chip(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), theme::body(), theme::TEXT);
    let size = vec2(galley.size().x + 20.0, theme::H_SM);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), selected, label)
    });
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            theme::CONTROL
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
        let color = if selected {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        };
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            color,
        );
        theme::focus_ring(ui, &response);
    }
    response
}

/// Label, thin slider and a tabular value for an `f64` field.
fn slider_row_f64(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    minimum: f32,
    maximum: f32,
    decimals: usize,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        theme::sized_label(ui, [84.0, 20.0], egui::Label::new(theme::small_text(label)));
        let mut slider_value = *value as f32;
        let width = (ui.available_width() - 52.0).max(60.0);
        if theme::slider(ui, &mut slider_value, minimum..=maximum, width).changed() {
            *value = f64::from(slider_value);
            changed = true;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:.1$}", *value, decimals))
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            );
        });
    });
    changed
}

fn apply_crop(
    project: &mut noisetoggle_clip_studio::project::Project,
    session: &CropSession,
) -> anyhow::Result<()> {
    let crop = session.bounds.to_crop();
    project
        .edit_segment(session.segment_index, |segment| {
            segment.transform.crop = crop;
            Ok(())
        })
        .map(|_| ())
}

/// Saves the draft and makes it the baseline Cancel/Close return to. The
/// session is deliberately not discarded: Apply keeps the panel open.
fn commit_session(
    project: &mut noisetoggle_clip_studio::project::Project,
    session: &mut CropSession,
) -> anyhow::Result<()> {
    apply_crop(project, session)?;
    session.mark_applied();
    Ok(())
}

fn apply_session(studio: &mut Studio, context: &egui::Context) {
    let Some(mut session) = load_session(context) else {
        return;
    };
    let result = match studio.project.as_mut() {
        Some(project) => commit_session(project, &mut session),
        None => return,
    };
    // Re-store in both arms: a failed edit must not drop the user's draft.
    store_session(context, session);
    match result {
        Ok(()) => {
            studio.save_editor_now();
            studio.set_success("Crop applied — the panel stays open".to_owned());
        }
        Err(error) => studio.set_error(error),
    }
}

/// Cancel keeps whatever was last applied and throws away the working draft,
/// then leaves the panel (Esc does the same).
fn cancel_session(studio: &mut Studio, context: &egui::Context) {
    let discarded = load_session(context).is_some_and(|mut session| {
        let unapplied = session.has_unapplied();
        session.revert();
        unapplied
    });
    if discarded {
        studio.set_status("Unapplied crop changes discarded".to_owned());
    }
    finish_and_leave(studio, context);
}

fn discard_session(studio: &mut Studio, context: &egui::Context) {
    remove_session(context);
    studio.show_crop_selection(None);
    studio.set_crop_preview_segment(None);
    studio.set_crop_preview(false);
}

fn finish_and_leave(studio: &mut Studio, context: &egui::Context) {
    discard_session(studio, context);
    editor::select_editor_tool_at(context, EditorTool::QuickTrim);
}

fn load_session(context: &egui::Context) -> Option<CropSession> {
    context.data_mut(|data| data.get_temp::<CropSession>(egui::Id::new(CROP_SESSION_ID)))
}

fn store_session(context: &egui::Context, session: CropSession) {
    context.data_mut(|data| {
        data.insert_temp(egui::Id::new(CROP_SESSION_ID), session);
    });
}

fn remove_session(context: &egui::Context) {
    context.data_mut(|data| data.remove::<CropSession>(egui::Id::new(CROP_SESSION_ID)));
}

fn pointer_to_normalized(pointer: egui::Pos2, image_rect: egui::Rect) -> (f64, f64) {
    (
        f64::from(((pointer.x - image_rect.left()) / image_rect.width().max(1.0)).clamp(0.0, 1.0)),
        f64::from(((pointer.y - image_rect.top()) / image_rect.height().max(1.0)).clamp(0.0, 1.0)),
    )
}

fn bounds_rect(bounds: CropBounds, image_rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(
            image_rect.left() + image_rect.width() * bounds.left as f32,
            image_rect.top() + image_rect.height() * bounds.top as f32,
        ),
        egui::pos2(
            image_rect.left() + image_rect.width() * bounds.right as f32,
            image_rect.top() + image_rect.height() * bounds.bottom as f32,
        ),
    )
}

/// Handle a press would grab, or `None` when the press falls outside the
/// gesture rectangle or would start a new selection outside the frame.
fn press_handle(
    origin: egui::Pos2,
    hit_rect: egui::Rect,
    image_rect: egui::Rect,
    bounds: CropBounds,
) -> Option<CropHandle> {
    if !hit_rect.contains(origin) {
        return None;
    }
    let handle = handle_at(origin, image_rect, bounds);
    (handle != CropHandle::New || image_rect.contains(origin)).then_some(handle)
}

fn handle_at(pointer: egui::Pos2, image_rect: egui::Rect, bounds: CropBounds) -> CropHandle {
    let area = bounds_rect(bounds, image_rect);
    let radius = CROP_HANDLE_HIT_RADIUS;
    let near_left = (pointer.x - area.left()).abs() <= radius;
    let near_right = (pointer.x - area.right()).abs() <= radius;
    let near_top = (pointer.y - area.top()).abs() <= radius;
    let near_bottom = (pointer.y - area.bottom()).abs() <= radius;
    let within_x = (area.left() - radius..=area.right() + radius).contains(&pointer.x);
    let within_y = (area.top() - radius..=area.bottom() + radius).contains(&pointer.y);

    if near_left && near_top {
        CropHandle::NorthWest
    } else if near_right && near_top {
        CropHandle::NorthEast
    } else if near_left && near_bottom {
        CropHandle::SouthWest
    } else if near_right && near_bottom {
        CropHandle::SouthEast
    } else if near_left && within_y {
        CropHandle::West
    } else if near_right && within_y {
        CropHandle::East
    } else if near_top && within_x {
        CropHandle::North
    } else if near_bottom && within_x {
        CropHandle::South
    } else if area.expand(2.0).contains(pointer) {
        CropHandle::Move
    } else {
        CropHandle::New
    }
}

fn fitted_bounds(aspect: CropAspect, source_size: (u32, u32)) -> CropBounds {
    let source_width = f64::from(source_size.0.max(1));
    let source_height = f64::from(source_size.1.max(1));
    let Some(ratio) = aspect.ratio(source_width, source_height) else {
        return CropBounds::full();
    };
    let source_ratio = source_width / source_height;
    if ratio >= source_ratio {
        let height = source_ratio / ratio;
        CropBounds {
            left: 0.0,
            top: (1.0 - height) * 0.5,
            right: 1.0,
            bottom: (1.0 + height) * 0.5,
        }
    } else {
        let width = ratio / source_ratio;
        CropBounds {
            left: (1.0 - width) * 0.5,
            top: 0.0,
            right: (1.0 + width) * 0.5,
            bottom: 1.0,
        }
    }
}

fn new_free_bounds(
    anchor: (f64, f64),
    pointer: (f64, f64),
    source_width: f64,
    source_height: f64,
) -> CropBounds {
    let min_width = MIN_CROP_SIZE_POINTS / source_width;
    let min_height = MIN_CROP_SIZE_POINTS / source_height;
    let left = anchor.0.min(pointer.0).min(1.0 - min_width);
    let top = anchor.1.min(pointer.1).min(1.0 - min_height);
    CropBounds {
        left,
        top,
        right: anchor.0.max(pointer.0).max(left + min_width),
        bottom: anchor.1.max(pointer.1).max(top + min_height),
    }
    .clamped()
}

fn new_fixed_bounds(
    anchor: (f64, f64),
    pointer: (f64, f64),
    ratio: f64,
    source_width: f64,
    source_height: f64,
) -> CropBounds {
    let min_width = MIN_CROP_SIZE_POINTS / source_width;
    let min_height = MIN_CROP_SIZE_POINTS / source_height;
    let minimum_width = min_width.max(min_height * ratio * source_height / source_width);
    let sign_x = if pointer.0 < anchor.0 { -1.0 } else { 1.0 };
    let sign_y = if pointer.1 < anchor.1 { -1.0 } else { 1.0 };
    let available_width = if sign_x > 0.0 {
        1.0 - anchor.0
    } else {
        anchor.0
    };
    let available_height = if sign_y > 0.0 {
        1.0 - anchor.1
    } else {
        anchor.1
    };
    let pointer_width = (pointer.0 - anchor.0).abs();
    let pointer_height = (pointer.1 - anchor.1).abs();
    let desired_width = pointer_width.max(pointer_height * ratio * source_height / source_width);
    let maximum_width = available_width
        .min(available_height * ratio * source_height / source_width)
        .max(minimum_width);
    let width = desired_width.clamp(minimum_width, maximum_width);
    let height = width * source_width / (source_height * ratio);
    let left = if sign_x < 0.0 {
        anchor.0 - width
    } else {
        anchor.0
    };
    let top = if sign_y < 0.0 {
        anchor.1 - height
    } else {
        anchor.1
    };
    CropBounds {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
    .clamped()
}

fn free_resize(
    bounds: CropBounds,
    handle: CropHandle,
    pointer: (f64, f64),
    source_width: f64,
    source_height: f64,
) -> CropBounds {
    let min_width = (MIN_CROP_SIZE_POINTS / source_width).min(0.25);
    let min_height = (MIN_CROP_SIZE_POINTS / source_height).min(0.25);
    let mut left = bounds.left;
    let mut top = bounds.top;
    let mut right = bounds.right;
    let mut bottom = bounds.bottom;
    match handle {
        CropHandle::NorthWest | CropHandle::West | CropHandle::SouthWest => {
            left = pointer.0.clamp(0.0, right - min_width);
        }
        CropHandle::NorthEast | CropHandle::East | CropHandle::SouthEast => {
            right = pointer.0.clamp(left + min_width, 1.0);
        }
        _ => {}
    }
    match handle {
        CropHandle::NorthWest | CropHandle::North | CropHandle::NorthEast => {
            top = pointer.1.clamp(0.0, bottom - min_height);
        }
        CropHandle::SouthWest | CropHandle::South | CropHandle::SouthEast => {
            bottom = pointer.1.clamp(top + min_height, 1.0);
        }
        _ => {}
    }
    CropBounds {
        left,
        top,
        right,
        bottom,
    }
}

fn fixed_resize(
    bounds: CropBounds,
    handle: CropHandle,
    pointer: (f64, f64),
    ratio: f64,
    source_width: f64,
    source_height: f64,
) -> CropBounds {
    let source_aspect = source_width / source_height;
    let min_width = (MIN_CROP_SIZE_POINTS / source_width)
        .max(MIN_CROP_SIZE_POINTS * ratio / source_height)
        .min(0.25);
    let normalize_width =
        |width: f64, maximum: f64| width.max(min_width).min(maximum.max(min_width)).min(1.0);

    match handle {
        CropHandle::NorthWest
        | CropHandle::NorthEast
        | CropHandle::SouthWest
        | CropHandle::SouthEast => {
            let (anchor_x, anchor_y, sign_x, sign_y) = match handle {
                CropHandle::NorthWest => (bounds.right, bounds.bottom, -1.0, -1.0),
                CropHandle::NorthEast => (bounds.left, bounds.bottom, 1.0, -1.0),
                CropHandle::SouthWest => (bounds.right, bounds.top, -1.0, 1.0),
                _ => (bounds.left, bounds.top, 1.0, 1.0),
            };
            let available_width = if sign_x > 0.0 {
                1.0 - anchor_x
            } else {
                anchor_x
            };
            let available_height = if sign_y > 0.0 {
                1.0 - anchor_y
            } else {
                anchor_y
            };
            let desired_width = ((pointer.0 - anchor_x) * sign_x)
                .max(0.0)
                .max(((pointer.1 - anchor_y) * sign_y).max(0.0) * ratio / source_aspect);
            let maximum_width = available_width.min(available_height * ratio / source_aspect);
            let width = normalize_width(desired_width, maximum_width);
            let height = width * source_aspect / ratio;
            let left = if sign_x > 0.0 {
                anchor_x
            } else {
                anchor_x - width
            };
            let top = if sign_y > 0.0 {
                anchor_y
            } else {
                anchor_y - height
            };
            CropBounds {
                left,
                top,
                right: left + width,
                bottom: top + height,
            }
        }
        CropHandle::West | CropHandle::East => {
            let (anchor_x, center_y, sign_x) = if handle == CropHandle::East {
                (bounds.left, bounds.top + bounds.height() * 0.5, 1.0)
            } else {
                (bounds.right, bounds.top + bounds.height() * 0.5, -1.0)
            };
            let available_width = if sign_x > 0.0 {
                1.0 - anchor_x
            } else {
                anchor_x
            };
            let centered_height = center_y.min(1.0 - center_y) * 2.0;
            let desired_width = ((pointer.0 - anchor_x) * sign_x).max(0.0);
            let width = normalize_width(
                desired_width,
                available_width.min(centered_height * ratio / source_aspect),
            );
            let height = width * source_aspect / ratio;
            let left = if sign_x > 0.0 {
                anchor_x
            } else {
                anchor_x - width
            };
            CropBounds {
                left,
                top: center_y - height * 0.5,
                right: left + width,
                bottom: center_y + height * 0.5,
            }
        }
        CropHandle::North | CropHandle::South => {
            let (anchor_y, center_x, sign_y) = if handle == CropHandle::South {
                (bounds.top, bounds.left + bounds.width() * 0.5, 1.0)
            } else {
                (bounds.bottom, bounds.left + bounds.width() * 0.5, -1.0)
            };
            let available_height = if sign_y > 0.0 {
                1.0 - anchor_y
            } else {
                anchor_y
            };
            let centered_width = center_x.min(1.0 - center_x) * 2.0;
            let desired_height = ((pointer.1 - anchor_y) * sign_y).max(0.0);
            let maximum_height = available_height.min(centered_width * source_aspect / ratio);
            let height = desired_height
                .max(min_width * source_aspect / ratio)
                .min(maximum_height)
                .min(1.0);
            let width = height * ratio / source_aspect;
            let top = if sign_y > 0.0 {
                anchor_y
            } else {
                anchor_y - height
            };
            CropBounds {
                left: center_x - width * 0.5,
                top,
                right: center_x + width * 0.5,
                bottom: top + height,
            }
        }
        CropHandle::New | CropHandle::Move => bounds,
    }
    .clamped()
}

#[cfg(test)]
mod tests {
    use super::*;
    use noisetoggle_clip_studio::project::{Project, Transform};
    use std::path::PathBuf;

    fn image_rect() -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(100.0, 50.0), egui::pos2(1_020.0, 590.0))
    }

    #[test]
    fn pointer_round_trip_respects_letterboxed_image_rect() {
        let rect = image_rect();
        let center = pointer_to_normalized(rect.center(), rect);
        assert!((center.0 - 0.5).abs() < 1e-6);
        assert!((center.1 - 0.5).abs() < 1e-6);
        assert_eq!(
            pointer_to_normalized(rect.min - Vec2::splat(9.0), rect),
            (0.0, 0.0)
        );
        assert_eq!(
            pointer_to_normalized(rect.max + Vec2::splat(9.0), rect),
            (1.0, 1.0)
        );
    }

    #[test]
    fn edge_and_corner_hit_targets_are_stable() {
        let rect = image_rect();
        let bounds = CropBounds {
            left: 0.2,
            top: 0.2,
            right: 0.8,
            bottom: 0.8,
        };
        let area = bounds_rect(bounds, rect);
        assert_eq!(
            handle_at(area.left_top(), rect, bounds),
            CropHandle::NorthWest
        );
        assert_eq!(
            handle_at(area.right_center(), rect, bounds),
            CropHandle::East
        );
        assert_eq!(handle_at(area.center(), rect, bounds), CropHandle::Move);
        assert_eq!(handle_at(rect.left_top(), rect, bounds), CropHandle::New);
    }

    #[test]
    fn handles_stay_grabbable_outside_the_visible_frame() {
        let rect = image_rect();
        let full = CropBounds::full();
        let hit = interaction_rect(rect);
        // A full-frame crop draws its corner handle on the image corner. A
        // press just outside the image (half the handle) must still resize it.
        let outside = rect.right_bottom() + Vec2::splat(10.0);
        assert!(!rect.contains(outside));
        assert!(hit.contains(outside));
        assert_eq!(
            press_handle(outside, hit, rect, full),
            Some(CropHandle::SouthEast)
        );
        assert_eq!(
            press_handle(rect.right_bottom() - Vec2::splat(3.0), hit, rect, full),
            Some(CropHandle::SouthEast)
        );
        assert_eq!(
            press_handle(rect.center(), hit, rect, full),
            Some(CropHandle::Move)
        );
        // A press outside the interaction rectangle still does nothing.
        assert_eq!(
            press_handle(hit.max + Vec2::splat(1.0), hit, rect, full),
            None
        );
        // A brand-new selection must start inside the frame; a press in the
        // letterbox beside a smaller crop is rejected instead of clamped.
        let small = CropBounds {
            left: 0.3,
            top: 0.3,
            right: 0.7,
            bottom: 0.7,
        };
        let letterbox = egui::pos2(rect.left() - 8.0, rect.center().y);
        assert!(hit.contains(letterbox));
        assert_eq!(handle_at(letterbox, rect, small), CropHandle::New);
        assert_eq!(press_handle(letterbox, hit, rect, small), None);
    }

    #[test]
    fn free_resize_keeps_crop_inside_source() {
        let bounds = CropBounds {
            left: 0.2,
            top: 0.2,
            right: 0.8,
            bottom: 0.8,
        };
        let resized = free_resize(bounds, CropHandle::NorthWest, (-2.0, -1.0), 1920.0, 1080.0);
        assert_eq!(resized.left, 0.0);
        assert_eq!(resized.top, 0.0);
        assert_eq!(resized.right, 0.8);
        assert_eq!(resized.bottom, 0.8);
    }

    #[test]
    fn fixed_16_by_9_resize_preserves_wall_clock_aspect() {
        let bounds = CropBounds {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        };
        let resized = fixed_resize(
            bounds,
            CropHandle::NorthWest,
            (0.25, 0.2),
            16.0 / 9.0,
            1920.0,
            1080.0,
        );
        let pixel_aspect = resized.width() * 1920.0 / (resized.height() * 1080.0);
        assert!((pixel_aspect - 16.0 / 9.0).abs() < 1e-6);
        assert!((resized.right - 1.0).abs() < 1e-9);
        assert!((resized.bottom - 1.0).abs() < 1e-9);
    }

    #[test]
    fn portrait_preset_uses_rotated_source_dimensions() {
        let bounds = fitted_bounds(CropAspect::Landscape16x9, (1080, 1920));
        let pixel_aspect = bounds.width() * 1080.0 / (bounds.height() * 1920.0);
        assert!((pixel_aspect - 16.0 / 9.0).abs() < 1e-6);
        assert_eq!(bounds.left, 0.0);
        assert_eq!(bounds.right, 1.0);
    }

    #[test]
    fn fixed_presets_fit_inside_every_source_shape() {
        for source in [(1920, 1080), (1080, 1920), (1000, 1000)] {
            for aspect in [
                CropAspect::Original,
                CropAspect::Landscape16x9,
                CropAspect::Portrait9x16,
                CropAspect::Square,
                CropAspect::Classic4x3,
            ] {
                let bounds = fitted_bounds(aspect, source);
                assert!(bounds.left >= 0.0 && bounds.top >= 0.0);
                assert!(bounds.right <= 1.0 && bounds.bottom <= 1.0);
                let pixel_aspect =
                    bounds.width() * f64::from(source.0) / (bounds.height() * f64::from(source.1));
                let expected = aspect
                    .ratio(f64::from(source.0), f64::from(source.1))
                    .unwrap();
                assert!((pixel_aspect - expected).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn moved_crop_is_clamped_at_source_edges() {
        let bounds = CropBounds {
            left: 0.2,
            top: 0.2,
            right: 0.7,
            bottom: 0.7,
        };
        let moved = bounds.moved(0.9, -0.9);
        assert!((moved.right - 1.0).abs() < 1e-9);
        assert_eq!(moved.top, 0.0);
        assert!((moved.width() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn applied_crop_is_one_undoable_edit() {
        let mut project = Project::new(PathBuf::from("fixture.mp4"), 1_000);
        let mut transform = project.segments[0].transform.clone();
        transform.crop.left = 0.125;
        transform.crop.right = 0.25;
        project.set_segment_transform(0, transform).unwrap();
        assert_eq!(project.segments[0].transform.crop.left, 0.125);
        project.undo().unwrap();
        assert_eq!(project.segments[0].transform, Transform::default());
    }

    #[test]
    fn crop_entry_moves_playhead_only_when_another_segment_is_displayed() {
        let mut project = Project::new(PathBuf::from("first.mp4"), 1_000);
        project
            .append_segment(PathBuf::from("second.mp4"), 2_000)
            .unwrap();
        assert_eq!(pinned_playhead_for_segment(&project, 1, 0), Some(1_000));
        assert_eq!(pinned_playhead_for_segment(&project, 1, 1_500), None);
        assert_eq!(pinned_playhead_for_segment(&project, 0, 1_500), Some(999));
        assert_eq!(pinned_playhead_for_segment(&project, 1, 2_999), None);
        assert_eq!(pinned_playhead_for_segment(&project, 1, 3_000), Some(2_999));
    }

    #[test]
    fn entering_crop_while_playing_never_pauses_or_seeks() {
        let mut project = Project::new(PathBuf::from("first.mp4"), 1_000);
        project
            .append_segment(PathBuf::from("second.mp4"), 2_000)
            .unwrap();
        for playhead in [0, 500, 1_000, 1_500, 2_999, 3_000] {
            for selected in [0, 1] {
                let plan = session_entry_plan(&project, selected, playhead, false);
                assert!(!plan.pause_playback, "playback must keep running");
                assert_eq!(plan.seek_to, None, "playback must not jump");
            }
        }
    }

    #[test]
    fn entering_crop_while_paused_only_seeks_when_outside_the_selected_clip() {
        let mut project = Project::new(PathBuf::from("first.mp4"), 1_000);
        project
            .append_segment(PathBuf::from("second.mp4"), 2_000)
            .unwrap();
        assert_eq!(
            session_entry_plan(&project, 1, 0, true).seek_to,
            Some(1_000)
        );
        assert_eq!(session_entry_plan(&project, 1, 1_500, true).seek_to, None);
        assert_eq!(
            session_entry_plan(&project, 0, 1_500, true).seek_to,
            Some(999)
        );
        assert!(!session_entry_plan(&project, 1, 0, true).pause_playback);
    }

    #[test]
    fn apply_keeps_the_session_open_and_persists_the_crop() {
        let context = egui::Context::default();
        let mut project = Project::new(PathBuf::from("fixture.mp4"), 1_000);
        let opened = CropBounds::from_crop(&project.segments[0].transform.crop);
        let mut session = CropSession::new(Some("fixture".to_owned()), 0, opened, (1920, 1080));
        session.bounds = CropBounds {
            left: 0.1,
            top: 0.1,
            right: 0.6,
            bottom: 0.6,
        };
        store_session(&context, session);

        let mut stored = load_session(&context).expect("session should be open");
        commit_session(&mut project, &mut stored).unwrap();
        store_session(&context, stored);

        let stored = load_session(&context).expect("Apply must keep the panel open");
        assert!(!stored.has_unapplied());
        assert_eq!(stored.baseline, stored.bounds);
        assert_eq!(project.segments[0].transform.crop, stored.bounds.to_crop());

        // The same session can still be adjusted and applied again.
        let mut edited = stored;
        edited.bounds.right = 0.5;
        assert!(edited.has_unapplied());

        // Apply remains one undoable project edit.
        project.undo().unwrap();
        assert_eq!(
            project.segments[0].transform.crop,
            noisetoggle_clip_studio::project::CropRect::default()
        );
    }

    #[test]
    fn cancel_and_close_keep_the_last_applied_crop() {
        let mut project = Project::new(PathBuf::from("fixture.mp4"), 1_000);
        let opened = CropBounds::from_crop(&project.segments[0].transform.crop);
        let mut session = CropSession::new(None, 0, opened, (1920, 1080));
        session.bounds = CropBounds {
            left: 0.2,
            top: 0.2,
            right: 0.7,
            bottom: 0.7,
        };
        commit_session(&mut project, &mut session).unwrap();
        let applied = project.segments[0].transform.crop.clone();

        // Cancel (and, identically, closing the panel) discards only what has
        // not been applied.
        session.bounds = CropBounds {
            left: 0.3,
            top: 0.3,
            right: 0.6,
            bottom: 0.6,
        };
        assert!(session.has_unapplied());
        session.revert();
        assert!(!session.has_unapplied());
        assert_eq!(session.bounds, session.baseline);
        assert_eq!(
            project.segments[0].transform.crop, applied,
            "applied crops must survive Cancel and Close"
        );

        // Close drops the session without reverting; the project keeps the
        // last applied crop either way.
        session.bounds.right = 0.4;
        assert!(session.has_unapplied());
        drop(session);
        assert_eq!(project.segments[0].transform.crop, applied);
    }

    #[test]
    fn locked_aspect_ratio_survives_a_session_drag() {
        let source = (1920, 1080);
        let mut session = CropSession::new(
            None,
            0,
            fitted_bounds(CropAspect::Landscape16x9, source),
            source,
        );
        session.aspect = CropAspect::Landscape16x9;
        let dragged = session.bounds.dragged(
            CropHandle::SouthEast,
            (0.0, 0.0),
            (0.4, 0.1),
            session.aspect,
            session.source_size,
        );
        let crop = dragged.to_crop();
        let pixel_aspect = (1.0 - crop.left - crop.right) * f64::from(source.0)
            / ((1.0 - crop.top - crop.bottom) * f64::from(source.1));
        assert!((pixel_aspect - 16.0 / 9.0).abs() < 1e-6);
    }

    #[test]
    fn source_margins_round_trip_through_overlay_bounds() {
        let crop = noisetoggle_clip_studio::project::CropRect {
            left: 0.125,
            top: 0.2,
            right: 0.25,
            bottom: 0.1,
        };
        let bounds = CropBounds::from_crop(&crop);
        let overlay = bounds.overlay_bounds();
        for (actual, expected) in overlay.into_iter().zip([0.125, 0.2, 0.625, 0.7]) {
            assert!((actual - expected).abs() < 1e-12);
        }
        let round_trip = bounds.to_crop();
        assert!((round_trip.left - crop.left).abs() < 1e-12);
        assert!((round_trip.top - crop.top).abs() < 1e-12);
        assert!((round_trip.right - crop.right).abs() < 1e-12);
        assert!((round_trip.bottom - crop.bottom).abs() < 1e-12);
    }

    #[test]
    fn draft_undo_and_redo_restore_exact_bounds_and_aspect_lock() {
        let original = CropBounds {
            left: 0.1,
            top: 0.2,
            right: 0.9,
            bottom: 0.8,
        };
        let changed = CropBounds {
            left: 0.25,
            top: 0.1,
            right: 0.75,
            bottom: 0.65,
        };
        let mut session = CropSession {
            project_clip: Some("fixture".to_owned()),
            segment_index: 0,
            bounds: changed,
            baseline: original,
            aspect: CropAspect::Square,
            source_size: (1920, 1080),
            drag: None,
            undo: vec![(original, CropAspect::Free)],
            redo: Vec::new(),
        };
        assert!(undo_crop(&mut session));
        assert_eq!(session.bounds, original);
        assert_eq!(session.aspect, CropAspect::Free);
        assert!(redo_crop(&mut session));
        assert_eq!(session.bounds, changed);
        assert_eq!(session.aspect, CropAspect::Square);
    }
}
