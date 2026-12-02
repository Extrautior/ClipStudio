//! Saved-edit summaries for the Library "Projects" scope.
//!
//! A saved edit (a draft) lives in the `drafts` table of `studio.sqlite3` and
//! is keyed by the library recording id. This module turns those rows into
//! cheap, UI-ready summaries and decides whether a draft represents real work
//! or is merely the untouched default project for its recording.
//!
//! Everything here is pure data work: no FFmpeg, decoding or rendering. The UI
//! layer parses on a worker thread and caches the result.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Datelike, Local, Timelike};

use crate::project::{AudioTrackSettings, Project, combined_audio_track_id};
use crate::storage::Storage;

/// One saved edit, ready for the Projects list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSummary {
    /// The library recording id the draft is keyed by.
    pub recording_id: String,
    /// Display name derived from the primary source file.
    pub title: String,
    /// Every distinct media path the edit uses (video segments and audio clips).
    pub source_paths: Vec<PathBuf>,
    /// True when every source file still exists at its saved path.
    pub source_available: bool,
    /// Unix seconds when the draft was last written.
    pub updated_at: i64,
    /// Output timeline length in milliseconds after trims, gaps and speed.
    pub timeline_duration_ms: u64,
    /// First source path; the Library thumbnail cache is keyed by it.
    pub thumbnail_path: PathBuf,
}

/// Parses one serialized draft. Kept separate so callers can skip a corrupt
/// row without failing the whole listing.
pub fn parse_draft(data: &str) -> Result<Project> {
    Ok(serde_json::from_str(data)?)
}

/// True only when the draft differs from the untouched default project for
/// the same recording.
///
/// The default is rebuilt from the draft itself (its first source path,
/// duration, frame rate and the audio sources it carries), so no library
/// metadata or re-probe is needed. Merely opening a recording, or a draft that
/// was only written back to heal stream labels, therefore counts as untouched.
/// An empty draft is never meaningful: the editor ignores it and starts fresh.
pub fn is_meaningful(project: &Project) -> bool {
    let Some(default) = default_project(project) else {
        return false;
    };
    normalize_audio_order(project.clone()) != normalize_audio_order(default)
}

/// Builds the project the editor would create for this recording on a first
/// open. `None` when the draft has no segment at all.
fn default_project(project: &Project) -> Option<Project> {
    let first = project.segments.first()?;
    let duration = if first.source_duration_ms > 0 {
        first.source_duration_ms
    } else {
        first.end_ms
    };
    let mut default = Project::new(first.path.clone(), duration);
    let segment = default.segments.first_mut()?;
    // Source metadata is discovered, not edited: copy it so it can never make
    // an otherwise untouched draft look changed.
    segment.source_duration_ms = first.source_duration_ms;
    segment.source_fps = first.source_fps;
    segment.audio_tracks = default_audio_tracks(&first.audio_tracks);
    Some(default)
}

fn default_audio_tracks(tracks: &[AudioTrackSettings]) -> Vec<AudioTrackSettings> {
    // Rebuild the import's selection (one enabled stream: the combined mix,
    // otherwise the first) but keep the draft's own labels. Re-running the
    // library naming helper would re-deduplicate old generic labels and make
    // an untouched draft look renamed.
    let embedded = tracks
        .iter()
        .filter(|track| track.companion.is_none())
        .cloned()
        .collect::<Vec<_>>();
    let selected =
        combined_audio_track_id(&embedded).or_else(|| embedded.first().map(|track| track.track_id));
    let mut defaults = embedded
        .iter()
        .map(|track| AudioTrackSettings {
            track_id: track.track_id,
            name: track.name.clone(),
            enabled: Some(track.track_id) == selected,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    // Companion files are discovered beside the recording, never added by the
    // user. Keep their discovered state out of the comparison so a mere open
    // cannot look edited.
    defaults.extend(
        tracks
            .iter()
            .filter(|track| track.companion.is_some())
            .cloned(),
    );
    defaults
}

/// Audio track order carries no meaning; sorting by id keeps a discovered
/// companion track from making an untouched draft look changed.
fn normalize_audio_order(mut project: Project) -> Project {
    for segment in &mut project.segments {
        segment.audio_tracks.sort_by_key(|track| track.track_id);
    }
    project
}

/// Summarizes a parsed draft. The title is the primary source file stem, which
/// is exactly what the library uses when no rename override exists.
pub fn summarize(recording_id: &str, project: &Project, updated_at: i64) -> ProjectSummary {
    let mut seen = HashSet::new();
    let mut source_paths = Vec::new();
    for path in project
        .segments
        .iter()
        .map(|segment| &segment.path)
        .chain(project.audio_clips.iter().map(|clip| &clip.path))
    {
        if !path.as_os_str().is_empty() && seen.insert(path.clone()) {
            source_paths.push(path.clone());
        }
    }
    let thumbnail_path = source_paths.first().cloned().unwrap_or_default();
    let title = display_title(&thumbnail_path);
    let source_available =
        !source_paths.is_empty() && source_paths.iter().all(|path| path.is_file());
    ProjectSummary {
        recording_id: recording_id.to_owned(),
        title,
        source_paths,
        source_available,
        updated_at,
        timeline_duration_ms: project.duration_ms(),
        thumbnail_path,
    }
}

fn display_title(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Saved edit".to_owned())
}

/// Every meaningful saved edit, newest first. Corrupt or untouched drafts are
/// skipped: they cannot be continued as a distinct edit.
pub fn list_summaries(storage: &Storage) -> Result<Vec<ProjectSummary>> {
    let mut summaries = Vec::new();
    for draft in storage.list_drafts()? {
        let Ok(project) = parse_draft(&draft.data) else {
            continue;
        };
        if is_meaningful(&project) {
            summaries.push(summarize(&draft.recording_id, &project, draft.updated_at));
        }
    }
    Ok(summaries)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Friendly "last edited" text for an `updated_at` unix timestamp.
pub fn friendly_edited_at(updated_at: i64) -> String {
    friendly_edited_at_with(updated_at, Local::now())
}

fn friendly_edited_at_with(updated_at: i64, now: DateTime<Local>) -> String {
    let Some(edited) = DateTime::from_timestamp(updated_at, 0).map(|utc| utc.with_timezone(&Local))
    else {
        return "Unknown".to_owned();
    };
    let seconds = now.signed_duration_since(edited).num_seconds();
    if seconds < 60 {
        return "Just now".to_owned();
    }
    if seconds < 3_600 {
        return format!("{} min ago", seconds / 60);
    }
    let clock = format!("{:02}:{:02}", edited.hour(), edited.minute());
    let today = now.date_naive();
    let day = edited.date_naive();
    if day == today {
        format!("Today, {clock}")
    } else if day == today.pred_opt().unwrap_or(today) {
        format!("Yesterday, {clock}")
    } else if day.year() == today.year() {
        format!("{} {}", day.day(), MONTHS[(day.month0() as usize).min(11)])
    } else {
        format!(
            "{} {} {}",
            day.day(),
            MONTHS[(day.month0() as usize).min(11)],
            day.year()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Segment, TextOverlay};

    fn default_edit() -> Project {
        default_edit_at(PathBuf::from(r"C:\clips\game.mp4"))
    }

    fn default_edit_at(path: PathBuf) -> Project {
        let mut project = Project::new(path, 30_000);
        let segment = &mut project.segments[0];
        segment.source_fps = 60.0;
        segment.audio_tracks = vec![
            AudioTrackSettings {
                track_id: 0,
                name: "All Audio".to_owned(),
                enabled: true,
                ..Default::default()
            },
            AudioTrackSettings {
                track_id: 1,
                name: "Game".to_owned(),
                enabled: false,
                ..Default::default()
            },
        ];
        project
    }

    #[test]
    fn an_untouched_default_is_not_a_meaningful_edit() {
        assert!(!is_meaningful(&default_edit()));
        // No segments: the editor ignores this draft and starts fresh.
        assert!(!is_meaningful(&Project::default()));
    }

    #[test]
    fn trims_splits_speed_gaps_and_effects_are_meaningful() {
        let mut trimmed = default_edit();
        trimmed.segments[0].end_ms = 20_000;
        assert!(is_meaningful(&trimmed));

        let mut split = default_edit();
        split.segments.push(Segment {
            path: PathBuf::from(r"C:\clips\game.mp4"),
            start_ms: 20_000,
            end_ms: 30_000,
            source_duration_ms: 30_000,
            ..Default::default()
        });
        assert!(is_meaningful(&split));

        let mut faster = default_edit();
        faster.segments[0].speed = 2.0;
        assert!(is_meaningful(&faster));

        let mut gap = default_edit();
        gap.segments[0].gap_before_ms = 500;
        assert!(is_meaningful(&gap));

        let mut loud = default_edit();
        loud.master_gain = 0.5;
        assert!(is_meaningful(&loud));

        let mut captioned = default_edit();
        captioned.overlays.push(TextOverlay::new("Hello", 0, 1_000));
        assert!(is_meaningful(&captioned));
    }

    #[test]
    fn audio_track_changes_are_meaningful() {
        let mut gain = default_edit();
        gain.segments[0].audio_tracks[0].gain = 0.25;
        assert!(is_meaningful(&gain));

        let mut muted = default_edit();
        muted.segments[0].audio_tracks[0].muted = true;
        assert!(is_meaningful(&muted));

        let mut enabled_stem = default_edit();
        enabled_stem.segments[0].audio_tracks[1].enabled = true;
        assert!(is_meaningful(&enabled_stem));
    }

    #[test]
    fn summaries_report_missing_sources_and_edited_duration() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("clip.mp4");
        std::fs::write(&source, b"media").unwrap();
        let project = Project::new(source.clone(), 8_000);

        let available = summarize("recording", &project, 1_700_000_000);
        assert!(available.source_available);
        assert_eq!(available.source_paths, vec![source.clone()]);
        assert_eq!(available.thumbnail_path, source);
        assert_eq!(available.timeline_duration_ms, 8_000);

        std::fs::remove_file(&source).unwrap();
        let missing = summarize("recording", &project, 1_700_000_000);
        assert!(!missing.source_available);
        assert_eq!(missing.source_paths.len(), 1);
    }

    #[test]
    fn list_summaries_keeps_only_meaningful_drafts() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let storage = Storage::open(folder.path())?;
        let source = folder.path().join("clip.mp4");
        std::fs::write(&source, b"media")?;

        let untouched = default_edit_at(source.clone());
        storage.save_draft("untouched", &untouched)?;
        let mut edited = untouched.clone();
        edited.segments[0].end_ms = 20_000;
        storage.save_draft("edited", &edited)?;
        storage.save_draft("empty", &Project::default())?;

        let summaries = list_summaries(&storage)?;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].recording_id, "edited");
        assert_eq!(summaries[0].timeline_duration_ms, 20_000);
        assert!(summaries[0].source_available);
        Ok(())
    }

    #[test]
    fn old_drafts_without_newer_fields_still_parse() {
        // Shape written by an earlier build: no gaps, companion audio, audio
        // clips or lanes.
        let json = r#"{"segments":[{"path":"C:\\clips\\game.mp4","start_ms":0,
            "end_ms":12000,"speed":1.0,"source_duration_ms":12000,"source_fps":60.0,
            "transform":{"scale":1.0,"offset_x":0.0,"offset_y":0.0,
            "rotation_degrees":0.0,"crop":{"left":0.0,"top":0.0,"right":0.0,"bottom":0.0},
            "fit":"fit"},"filters":{"enabled":true,"brightness":0.0,"contrast":1.0,
            "saturation":1.0,"gamma":1.0,"sharpen":0.0},"audio_tracks":[],"audio_fade_in_ms":0,
            "audio_fade_out_ms":0,"video_fade_in_ms":0,"video_fade_out_ms":0}],
            "overlays":[],"master_gain":1.0,"master_muted":false,"blur_regions":[]}"#;
        let project = parse_draft(json).unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.duration_ms(), 12_000);
        assert!(!is_meaningful(&project));
    }

    #[test]
    fn friendly_times_read_naturally() {
        use chrono::TimeZone;
        let date = Local::now().date_naive();
        let now = Local
            .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
            .single()
            .unwrap();
        let timestamp = now.timestamp();
        assert_eq!(friendly_edited_at_with(timestamp, now), "Just now");
        assert_eq!(friendly_edited_at_with(timestamp - 120, now), "2 min ago");
        assert!(friendly_edited_at_with(timestamp - 10_000, now).starts_with("Today, "));
    }

    /// Compatibility check against a copy of the user's real database.
    ///
    /// Set `CLIP_STUDIO_DBCOPY` to a directory containing `studio.sqlite3`
    /// (or to the file itself). The source is copied into a temporary folder
    /// first; the real database is never opened or modified.
    #[test]
    fn a_provided_database_copy_parses() -> Result<()> {
        let Ok(source) = std::env::var("CLIP_STUDIO_DBCOPY") else {
            return Ok(());
        };
        let source = PathBuf::from(source);
        let file = if source.is_dir() {
            source.join("studio.sqlite3")
        } else {
            source
        };
        let folder = tempfile::tempdir()?;
        let target = folder.path().join("studio.sqlite3");
        std::fs::copy(&file, &target)?;
        for suffix in ["-wal", "-shm"] {
            let mut name = file.as_os_str().to_os_string();
            name.push(suffix);
            let sidecar = PathBuf::from(name);
            if sidecar.is_file() {
                let mut copied = target.as_os_str().to_os_string();
                copied.push(suffix);
                std::fs::copy(&sidecar, PathBuf::from(copied))?;
            }
        }

        let storage = Storage::open(folder.path())?;
        let drafts = storage.list_drafts()?;
        for draft in &drafts {
            assert!(
                parse_draft(&draft.data).is_ok(),
                "draft {} does not parse",
                draft.recording_id
            );
        }
        let summaries = list_summaries(&storage)?;
        assert!(summaries.len() <= drafts.len());
        Ok(())
    }
}
