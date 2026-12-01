//! Timeline selection model for NoiseToggle Clip Studio.
//!
//! The editor keeps a [`TimelineSelection`] of [`TimelineItem`]s. Older callers
//! still read the legacy `selected_segment` value, which is derived from the
//! selection through [`TimelineSelection::legacy_selected_segment`].
//!
//! Linked items (a video segment and its embedded audio) are never selected
//! together; instead [`TimelineSelection::is_linked_to_selection`] lets the
//! renderer draw the partner with a subtle secondary indication.
//!
//! Segment indices, clip IDs and effect indices change when the timeline is
//! edited. Callers must revalidate the selection against the project after any
//! such edit ([`TimelineSelection::revalidate`]) and remap indices when they
//! know which operation ran ([`TimelineSelection::remap_after_segment_delete`],
//! [`TimelineSelection::remap_after_segment_split`]). Stale indices are the
//! cause of the Round 4 overlap bug.

use std::collections::HashSet;

use crate::project::Project;

/// One selectable item on the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimelineItem {
    /// A video segment, addressed by its index in `Project::segments`.
    Video { segment: usize },
    /// One embedded audio stream of a video segment.
    EmbeddedAudio { segment: usize, track_id: u32 },
    /// An independent audio clip.
    AudioClip { id: u64 },
    /// A text overlay, addressed by its index in `Project::overlays`.
    Text { index: usize },
    /// A blur region, addressed by its index in `Project::blur_regions`.
    Blur { index: usize },
}

/// Primary item plus every selected item (the primary is also in `items`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimelineSelection {
    pub primary: Option<TimelineItem>,
    pub items: Vec<TimelineItem>,
}

impl TimelineSelection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the selection with one item.
    pub fn select(&mut self, item: TimelineItem) {
        self.items.clear();
        self.items.push(item);
        self.primary = Some(item);
    }

    /// Ctrl+click behaviour: add the item, or remove it when already selected.
    ///
    /// Removing the primary promotes the last remaining item; emptying the
    /// selection clears the primary.
    pub fn toggle(&mut self, item: TimelineItem) {
        if let Some(position) = self.items.iter().position(|selected| *selected == item) {
            self.items.remove(position);
            if self.primary == Some(item) {
                self.primary = self.items.last().copied();
            }
        } else {
            self.items.push(item);
            self.primary = Some(item);
        }
    }

    /// Clears every selected item and the primary.
    pub fn clear(&mut self) {
        self.items.clear();
        self.primary = None;
    }

    pub fn is_selected(&self, item: TimelineItem) -> bool {
        self.items.contains(&item)
    }

    /// The primary item, if any.
    pub fn primary(&self) -> Option<TimelineItem> {
        self.primary
    }

    /// True when `item` is not selected but its linked partner is.
    ///
    /// A video segment and its embedded audio are linked. The renderer uses
    /// this to draw the partner with a subtle secondary indication.
    pub fn is_linked_to_selection(&self, item: TimelineItem) -> bool {
        if self.is_selected(item) {
            return false;
        }
        match item {
            TimelineItem::Video { segment } => self.items.iter().any(
                |selected| matches!(selected, TimelineItem::EmbeddedAudio { segment: s, .. } if *s == segment),
            ),
            TimelineItem::EmbeddedAudio { segment, .. } => {
                self.items.iter().any(|selected| match selected {
                    TimelineItem::Video { segment: s } => *s == segment,
                    TimelineItem::EmbeddedAudio { segment: s, .. } => *s == segment,
                    _ => false,
                })
            }
            TimelineItem::AudioClip { .. }
            | TimelineItem::Text { .. }
            | TimelineItem::Blur { .. } => false,
        }
    }

    /// Legacy `selected_segment` value derived from the primary item.
    ///
    /// Returns `None` for items that do not address a segment, so callers can
    /// leave the existing inspector target unchanged.
    pub fn legacy_selected_segment(&self) -> Option<usize> {
        match self.primary {
            Some(TimelineItem::Video { segment })
            | Some(TimelineItem::EmbeddedAudio { segment, .. }) => Some(segment),
            _ => None,
        }
    }

    /// Drops items that no longer address anything in `project`.
    ///
    /// Invalid indices/IDs are removed rather than clamped, so the selection
    /// can never silently point at a different item after a delete. The primary
    /// is promoted from the remaining items when it was dropped.
    pub fn revalidate(&mut self, project: &Project) {
        let mut seen = HashSet::new();
        self.items
            .retain(|item| item_is_valid(*item, project) && seen.insert(*item));
        if self
            .primary
            .is_none_or(|primary| !self.items.contains(&primary))
        {
            self.primary = self.items.first().copied();
        }
    }

    /// Shifts segment-addressed items after one segment is deleted.
    ///
    /// Items pointing at the deleted segment are dropped; items after it move
    /// left by one. Call [`Self::revalidate`] afterwards to catch anything else.
    pub fn remap_after_segment_delete(&mut self, removed: usize) {
        self.items.retain_mut(|item| match item {
            TimelineItem::Video { segment } | TimelineItem::EmbeddedAudio { segment, .. } => {
                if *segment == removed {
                    false
                } else {
                    if *segment > removed {
                        *segment -= 1;
                    }
                    true
                }
            }
            _ => true,
        });
        if self
            .primary
            .is_none_or(|primary| !self.items.contains(&primary))
        {
            self.primary = self.items.first().copied();
        }
    }

    /// Shifts segment-addressed items after a segment is split at `index`.
    ///
    /// The left half keeps `index`; the new right half takes `index + 1`, so
    /// items already pointing after the split move right by one.
    pub fn remap_after_segment_split(&mut self, index: usize) {
        for item in &mut self.items {
            shift_after_split(item, index);
        }
        if let Some(primary) = &mut self.primary {
            shift_after_split(primary, index);
        }
    }
}

fn shift_after_split(item: &mut TimelineItem, index: usize) {
    let segment = match item {
        TimelineItem::Video { segment } | TimelineItem::EmbeddedAudio { segment, .. } => segment,
        _ => return,
    };
    if *segment > index {
        *segment += 1;
    }
}

fn item_is_valid(item: TimelineItem, project: &Project) -> bool {
    match item {
        TimelineItem::Video { segment } => segment < project.segments.len(),
        TimelineItem::EmbeddedAudio { segment, track_id } => {
            project.segments.get(segment).is_some_and(|segment| {
                segment
                    .audio_tracks
                    .iter()
                    .any(|track| track.track_id == track_id)
            })
        }
        TimelineItem::AudioClip { id } => project.audio_clips.iter().any(|clip| clip.id == id),
        TimelineItem::Text { index } => index < project.overlays.len(),
        TimelineItem::Blur { index } => index < project.blur_regions.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{AudioTrackSettings, Project};
    use std::path::PathBuf;

    fn project_with_two_segments() -> Project {
        let mut project = Project::new(PathBuf::from("fixtures/first.mp4"), 4_000);
        project
            .append_segment(PathBuf::from("fixtures/second.mp4"), 4_000)
            .unwrap();
        project.segments[1].audio_tracks = vec![AudioTrackSettings {
            track_id: 3,
            ..AudioTrackSettings::default()
        }];
        project
    }

    #[test]
    fn select_toggle_and_clear() {
        let mut selection = TimelineSelection::new();
        let video = TimelineItem::Video { segment: 0 };
        let text = TimelineItem::Text { index: 1 };

        selection.select(video);
        assert!(selection.is_selected(video));
        assert_eq!(selection.primary(), Some(video));

        selection.toggle(text);
        assert_eq!(selection.primary, Some(text));
        assert_eq!(selection.items.len(), 2);

        selection.toggle(video);
        assert!(!selection.is_selected(video));
        assert_eq!(selection.primary, Some(text));

        selection.toggle(text);
        assert_eq!(selection.primary, None);
        assert!(selection.items.is_empty());

        selection.select(text);
        selection.clear();
        assert!(selection.items.is_empty());
        assert_eq!(selection.primary, None);
    }

    #[test]
    fn linked_video_and_embedded_audio_are_secondary() {
        let mut selection = TimelineSelection::new();
        let video = TimelineItem::Video { segment: 1 };
        let audio = TimelineItem::EmbeddedAudio {
            segment: 1,
            track_id: 3,
        };
        selection.select(video);
        assert!(selection.is_linked_to_selection(audio));
        assert!(!selection.is_linked_to_selection(video));

        selection.select(audio);
        assert!(selection.is_linked_to_selection(video));
        assert!(!selection.is_linked_to_selection(TimelineItem::Video { segment: 0 }));
    }

    #[test]
    fn legacy_selected_segment_only_follows_video_and_embedded_audio() {
        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 2 });
        assert_eq!(selection.legacy_selected_segment(), Some(2));
        selection.select(TimelineItem::EmbeddedAudio {
            segment: 1,
            track_id: 0,
        });
        assert_eq!(selection.legacy_selected_segment(), Some(1));
        selection.select(TimelineItem::Text { index: 0 });
        assert_eq!(selection.legacy_selected_segment(), None);
    }

    #[test]
    fn revalidate_drops_items_after_a_delete() {
        let mut project = project_with_two_segments();
        let mut selection = TimelineSelection::new();
        let second = TimelineItem::Video { segment: 1 };
        selection.select(second);

        project.delete_segment_leave_gap(0).unwrap();
        selection.revalidate(&project);

        assert!(selection.items.is_empty());
        assert_eq!(selection.primary, None);
    }

    #[test]
    fn revalidate_drops_embedded_audio_when_its_track_is_gone() {
        let mut project = project_with_two_segments();
        let mut selection = TimelineSelection::new();
        let audio = TimelineItem::EmbeddedAudio {
            segment: 1,
            track_id: 3,
        };
        selection.select(audio);

        project.segments[1].audio_tracks.clear();
        selection.revalidate(&project);
        assert!(selection.items.is_empty());
    }

    #[test]
    fn remap_after_delete_moves_later_indices_left() {
        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 1 });
        selection.remap_after_segment_delete(0);
        assert_eq!(selection.primary, Some(TimelineItem::Video { segment: 0 }));

        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 0 });
        selection.remap_after_segment_delete(0);
        assert!(selection.items.is_empty());
        assert_eq!(selection.primary, None);
    }

    #[test]
    fn remap_after_split_keeps_the_left_half_and_shifts_later_items() {
        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 1 });
        selection.remap_after_segment_split(0);
        assert_eq!(selection.primary, Some(TimelineItem::Video { segment: 2 }));

        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 0 });
        selection.remap_after_segment_split(0);
        assert_eq!(selection.primary, Some(TimelineItem::Video { segment: 0 }));
    }
}
