//! Real-time project audio mixing for the native mpv audition.
//!
//! The graph is applied through mpv's `lavfi-complex` property. It contains an
//! audio sink only, leaving video decoding and presentation on mpv's existing
//! hardware path. Project audio ordinals identify streams while mpv track IDs
//! provide the input labels.

use noisetoggle_clip_studio::companion_audio::{COMPANION_TRACK_ID_BASE, CompanionAudio};
use noisetoggle_clip_studio::playback::{Track, TrackKind};
use noisetoggle_clip_studio::project::{
    AudioTrackSettings, Project, Segment, SegmentSolo, effective_clip_gain_with_solo,
    effective_segment_sources,
};

const MIX_LIMIT: &str = "0.95";

/// Builds an mpv/libavfilter graph for one segment at source PTS origin zero.
///
/// `tracks` is the current mpv track list. Embedded audio streams are numbered
/// after filtering, which is the same source ordinal used by
/// [`AudioTrackSettings::track_id`]. `audition` is an optional mpv audio track
/// ID for the existing single-track audition path. If it resolves, that track
/// is the only source in the graph and its saved gain, pan and fades apply.
/// Audition bypasses the track's saved enable and mute flags so Solo remains
/// useful as a monitoring control. The final master mute still wins.
/// After the transport seeks, mpv restarts the lavfi clock near zero. The
/// `mix_graph_at` variant accepts the current absolute source position so the
/// fade envelope is evaluated against source time without restarting.
///
/// A muted result still returns a graph using the first available source track
/// at zero gain. This keeps the filter graph reachable and prevents mpv from
/// falling back to its ordinary single-track audio output.
///
/// A single neutral embedded track returns `None` so mpv can use its native
/// audio passthrough. Track names do not affect this decision because they do
/// not alter the audio signal.
#[cfg(test)]
fn mix_graph(
    project: &Project,
    segment_index: usize,
    tracks: &[Track],
    audition: Option<i64>,
) -> Option<String> {
    let source_ms = project.segments.get(segment_index)?.start_ms;
    mix_graph_at(project, segment_index, tracks, audition, source_ms)
}

/// Builds the same graph using `source_ms` as the graph's zero-time origin.
///
/// mpv restarts lavfi timestamps near zero after a seek. Callers rebuilding a
/// graph while previewing should pass the current absolute source timestamp so
/// fade envelopes resume from the correct point instead of restarting. The
/// neutral single-track passthrough decision is unchanged.
// The app calls `mix_graph_at_with_segment_solo`; tests keep this form.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn mix_graph_at(
    project: &Project,
    segment_index: usize,
    tracks: &[Track],
    audition: Option<i64>,
    source_ms: u64,
) -> Option<String> {
    mix_graph_at_with_segment_solo(project, segment_index, tracks, audition, None, source_ms)
}

/// Variant that also accepts a transient segment-track solo.
///
/// `segment_solo` is the saved track id the user is monitoring alone. Embedded
/// ordinals keep the existing `audition` (mpv track id) path. A companion id
/// (>= [`COMPANION_TRACK_ID_BASE`]) has no mpv track, so this argument is how
/// the microphone row's Solo button isolates it.
pub(crate) fn mix_graph_at_with_segment_solo(
    project: &Project,
    segment_index: usize,
    tracks: &[Track],
    audition: Option<i64>,
    segment_solo: Option<u32>,
    source_ms: u64,
) -> Option<String> {
    let segment = project.segments.get(segment_index)?;
    if segment.end_ms <= segment.start_ms {
        return None;
    }

    let companion_solo = segment_solo.filter(|track_id| *track_id >= COMPANION_TRACK_ID_BASE);
    let available = source_audio_tracks(tracks);
    let first = available.first().copied();
    // A companion solo isolates the microphone: no embedded stream may sound.
    // An embedded segment solo reuses the existing mpv-track audition path.
    let embedded_audition = if companion_solo.is_some() {
        None
    } else if let Some(ordinal) = segment_solo {
        available
            .iter()
            .find(|(candidate, _)| *candidate == ordinal)
            .map(|(_, track)| track.id)
    } else {
        audition
    };
    let any_lane_soloed = project.audio_lanes.iter().any(|lane| lane.solo);
    let segment_solo_active = embedded_audition.is_some() || segment_solo.is_some();
    let source_offset_seconds = source_ms.clamp(segment.start_ms, segment.end_ms) as f64 / 1_000.0;
    let fade = fade_window(segment);
    // Independent audio clips live on the output timeline. Their graph
    // contributions are placed relative to the current playback origin.
    let mut clip_chains = if project.master_muted {
        Vec::new()
    } else {
        preview_clip_chains(project, segment_index, source_ms, segment_solo_active)
    };
    // The separate microphone file is decoded through the same `amovie` path
    // as an external clip and mixed into the segment's graph. A companion has
    // no mpv track, so a transient embedded-source audition silences it and a
    // lane solo silences it exactly like an embedded segment track.
    let mut companion_audible = false;
    if !project.master_muted {
        let clip_count = clip_chains.len();
        let companion_chains = preview_companion_chains(
            segment,
            source_ms,
            audition,
            segment_solo,
            any_lane_soloed,
            fade,
            source_offset_seconds,
            clip_chains.len(),
        );
        clip_chains.extend(companion_chains);
        companion_audible = clip_chains.len() > clip_count;
    }
    // A segment without any source audio can still carry external clips or a
    // companion microphone.
    if first.is_none() && clip_chains.is_empty() {
        return None;
    }
    if is_plain_single_track_passthrough(
        project,
        segment,
        tracks,
        &available,
        embedded_audition,
        any_lane_soloed,
        clip_chains.is_empty() && segment_solo.is_none(),
    ) {
        return None;
    }
    let selected = embedded_audition
        .and_then(|id| available.iter().copied().find(|(_, track)| track.id == id));

    let mut inputs = if project.master_muted || companion_solo.is_some() {
        Vec::new()
    } else if let Some((ordinal, track)) = selected {
        // Preview audition is a monitoring override: it selects exactly one
        // source regardless of routing or muted/enabled. A source removed from
        // the segment stays silent even while auditioning it.
        let settings = setting_for(segment, ordinal).unwrap_or_else(|| settings(ordinal));
        if settings.removed {
            Vec::new()
        } else {
            vec![MixInput::new(ordinal, track, settings.gain, settings.pan)]
        }
    } else if segment.audio_tracks.is_empty() {
        // Legacy segments without saved audio settings play every source, but a
        // lane solo still silences them so preview matches export.
        if any_lane_soloed {
            Vec::new()
        } else {
            available
                .iter()
                .map(|&(ordinal, track)| MixInput::new(ordinal, track, 1.0, 0.0))
                .collect()
        }
    } else {
        // Single shared definition (also used by export): routing mode,
        // removal, mute, solo and gain. Companion ids never match an mpv track;
        // their branches are built by `preview_companion_chains`.
        effective_segment_sources(
            segment,
            SegmentSolo {
                segment_track: None,
                any_lane_soloed,
            },
        )
        .into_iter()
        .filter(|source| {
            // A separate microphone replaces an embedded microphone stream so
            // the voice is never doubled. Desktop/stem tracks stay.
            !(companion_audible
                && segment.audio_tracks.iter().any(|track| {
                    track.track_id == source.track_id && is_microphone_label(&track.name)
                }))
        })
        .filter_map(|source| {
            available
                .iter()
                .find(|(ordinal, _)| *ordinal == source.track_id)
                .map(|&(ordinal, track)| MixInput::new(ordinal, track, source.gain, source.pan))
        })
        .collect()
    };

    inputs.retain(|input| input.track.id > 0);
    if inputs.is_empty()
        && clip_chains.is_empty()
        && let Some((ordinal, track)) = first
    {
        inputs.push(MixInput::new(ordinal, track, 0.0, 0.0));
    }

    let master_gain = if project.master_muted {
        0.0
    } else if project.master_gain.is_finite() && project.master_gain >= 0.0 {
        project.master_gain
    } else {
        0.0
    };
    Some(render_graph(
        &inputs,
        &clip_chains,
        fade,
        master_gain,
        source_offset_seconds,
    ))
}

#[derive(Clone, Copy)]
struct MixInput<'a> {
    ordinal: u32,
    track: &'a Track,
    gain: f64,
    pan: f64,
}

impl<'a> MixInput<'a> {
    fn new(ordinal: u32, track: &'a Track, gain: f64, pan: f64) -> Self {
        Self {
            ordinal,
            track,
            gain: if gain.is_finite() && gain >= 0.0 {
                gain
            } else {
                0.0
            },
            pan: if pan.is_finite() {
                pan.clamp(-1.0, 1.0)
            } else {
                0.0
            },
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FadeWindow {
    source_start_seconds: f64,
    source_end_seconds: f64,
    fade_in_seconds: f64,
    fade_out_seconds: f64,
}

fn source_audio_tracks(tracks: &[Track]) -> Vec<(u32, &Track)> {
    tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Audio && !track.external && track.id > 0)
        .enumerate()
        .filter_map(|(ordinal, track)| u32::try_from(ordinal).ok().map(|ordinal| (ordinal, track)))
        .collect()
}

/// Recorder label that identifies an embedded microphone stream (mirrors the
/// export-side rule). The prefix test avoids matching "Dynamic".
fn is_microphone_label(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    normalized.starts_with("mic") || normalized.contains("microphone")
}

fn is_plain_single_track_passthrough(
    project: &Project,
    segment: &Segment,
    tracks: &[Track],
    embedded: &[(u32, &Track)],
    audition: Option<i64>,
    any_lane_soloed: bool,
    no_external_clips: bool,
) -> bool {
    if audition.is_some()
        || project.master_muted
        || project.master_gain != 1.0
        || segment.audio_fade_in_ms != 0
        || segment.audio_fade_out_ms != 0
        || embedded.len() != 1
        || any_lane_soloed
        || !no_external_clips
    {
        return false;
    }
    if tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Audio)
        .count()
        != 1
    {
        return false;
    }
    match segment.audio_tracks.as_slice() {
        [] => true,
        [track] => {
            track.track_id == 0
                && track.enabled
                && !track.removed
                && !track.muted
                && track.gain == 1.0
                && track.pan == 0.0
        }
        _ => false,
    }
}

fn setting_for(segment: &Segment, ordinal: u32) -> Option<AudioTrackSettings> {
    segment
        .audio_tracks
        .iter()
        .find(|settings| settings.track_id == ordinal)
        .cloned()
}

fn settings(ordinal: u32) -> AudioTrackSettings {
    AudioTrackSettings {
        track_id: ordinal,
        ..AudioTrackSettings::default()
    }
}

/// Builds the graph fragments for independent audio clips that overlap the
/// current segment's remaining span. Every chain is anchored to the current
/// playback origin, so seeking to any position reinstates the right offset.
fn preview_clip_chains(
    project: &Project,
    segment_index: usize,
    source_ms: u64,
    segment_solo_active: bool,
) -> Vec<String> {
    if project.audio_clips.is_empty() {
        return Vec::new();
    }
    let map = project.timeline_map();
    let Some(span) = map
        .spans
        .iter()
        .find(|span| span.segment_index == segment_index)
    else {
        return Vec::new();
    };
    let graph_scale = span.speed.max(0.000_001);
    let local_source_ms = source_ms.saturating_sub(span.source_start_ms);
    let origin_ms = span
        .timeline_start_ms
        .saturating_add(checked_round(local_source_ms as f64 / graph_scale));
    let segment_end_ms = span.timeline_end_ms;

    let mut chains = Vec::new();
    for clip in &project.audio_clips {
        let Some(gain) =
            effective_clip_gain_with_solo(clip, &project.audio_lanes, segment_solo_active)
        else {
            continue;
        };
        let clip_start = clip.timeline_start_ms;
        let clip_end = clip.timeline_end_ms();
        if clip_end <= origin_ms || clip_start >= segment_end_ms {
            continue;
        }
        let play_start = origin_ms.max(clip_start);
        let play_end = clip_end.min(segment_end_ms);
        if play_end <= play_start {
            continue;
        }
        let clip_speed = clip.effective_speed();
        let elapsed_timeline_ms = play_start.saturating_sub(clip_start);
        let delay_ms = clip_start.saturating_sub(origin_ms);
        let source_seek_ms = clip
            .source_start_ms
            .saturating_add(checked_round(elapsed_timeline_ms as f64 * clip_speed))
            .min(clip.source_end_ms.saturating_sub(1));
        let remaining_timeline_s = (play_end - play_start) as f64 / 1_000.0;
        // The graph runs at source time; mpv applies the segment's own speed to
        // the rendered output, so scale the clip tempo and offsets to match.
        let graph_duration_s = remaining_timeline_s * graph_scale;

        let mut chain = vec![
            format!(
                "amovie=filename={}:seek_point={:.9}:stream_index={}",
                escape_filter_path(&clip.path),
                source_seek_ms as f64 / 1_000.0,
                clip.stream_index.unwrap_or(0)
            ),
            "asetpts=PTS-STARTPTS".to_owned(),
            "aresample=48000".to_owned(),
            "aformat=channel_layouts=stereo".to_owned(),
        ];
        if let Some(tempo) = speed_filter(clip_speed / graph_scale) {
            chain.push(tempo);
        }
        chain.push(format!("atrim=duration={graph_duration_s:.9}"));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push(clip_volume_filter(
            gain,
            elapsed_timeline_ms,
            clip.timeline_duration_ms(),
            clip.fade_in_ms,
            clip.fade_out_ms,
            graph_scale,
        ));
        if delay_ms > 0 {
            chain.push(format!("adelay={delay_ms}:all=1"));
        }
        let label = format!("nt_live_x{}", chains.len());
        chains.push(format!("{}[{label}]", chain.join(",")));
    }
    chains
}

/// Companion microphone branches for the current segment, anchored to the
/// current playback origin so seeking, scrubbing and segment boundaries stay
/// in sync. `start_index` continues the external-clip label numbering.
#[allow(clippy::too_many_arguments)]
fn preview_companion_chains(
    segment: &Segment,
    source_ms: u64,
    audition: Option<i64>,
    segment_solo: Option<u32>,
    any_lane_soloed: bool,
    fade: FadeWindow,
    source_offset_seconds: f64,
    start_index: usize,
) -> Vec<String> {
    // An embedded-source audition isolates exactly one mpv track. An embedded
    // segment solo does the same. A companion solo (track id >= the base) only
    // sounds its own row. A soloed lane silences every segment source unless a
    // companion row is itself soloed, mirroring the embedded audition override.
    let companion_solo = segment_solo.filter(|track_id| *track_id >= COMPANION_TRACK_ID_BASE);
    if segment_solo.is_some() && companion_solo.is_none() {
        return Vec::new();
    }
    if companion_solo.is_none() && (audition.is_some() || any_lane_soloed) {
        return Vec::new();
    }
    let origin_ms = source_ms.clamp(segment.start_ms, segment.end_ms);
    let span_ms = segment.end_ms.saturating_sub(origin_ms);
    if span_ms == 0 {
        return Vec::new();
    }
    let mut chains = Vec::new();
    for track in &segment.audio_tracks {
        let Some(companion) = &track.companion else {
            continue;
        };
        if track.companion_unavailable {
            continue;
        }
        match companion_solo {
            Some(soloed) if soloed == track.track_id => {
                // Monitoring override: play the soloed row even when its saved
                // mute or enable flag differs. A removed source stays silent.
                if track.removed {
                    continue;
                }
            }
            Some(_) => continue,
            None => {
                if !track.enabled || track.removed || track.muted {
                    continue;
                }
            }
        }
        let chain = companion_preview_chain(
            track,
            companion,
            origin_ms,
            span_ms,
            fade,
            source_offset_seconds,
        );
        let label = format!("nt_live_x{}", start_index + chains.len());
        chains.push(format!("{chain}[{label}]"));
    }
    chains
}

/// One companion branch decoded with `amovie` (the external-clip path).
///
/// `origin_ms` is the source position the graph starts at and `span_ms` is the
/// remaining segment length in source time. Graph time is source time because
/// mpv applies the clip's playback rate to the whole graph, so the companion
/// needs no tempo filter of its own.
fn companion_preview_chain(
    settings: &AudioTrackSettings,
    companion: &CompanionAudio,
    origin_ms: u64,
    span_ms: u64,
    fade: FadeWindow,
    source_offset_seconds: f64,
) -> String {
    let span_seconds = span_ms as f64 / 1_000.0;
    let silence = || {
        format!("anullsrc=r=48000:cl=stereo,atrim=duration={span_seconds:.9},asetpts=PTS-STARTPTS")
    };
    // Companion time of the playback origin.
    let position_ms = origin_ms as i64 - companion.offset_ms;
    let end_position_ms = position_ms.saturating_add(span_ms as i64);
    if (companion.duration_ms > 0 && position_ms >= companion.duration_ms as i64)
        || end_position_ms <= 0
    {
        return silence();
    }

    let mut chain = Vec::new();
    if position_ms < 0 {
        // The file starts after the origin: hold silence, then read from zero.
        let lead_ms = (-position_ms).min(span_ms as i64) as u64;
        let play_ms = span_ms - lead_ms;
        if play_ms == 0 {
            return silence();
        }
        chain.push(format!(
            "amovie=filename={}:seek_point=0.000000000:stream_index=0",
            escape_filter_path(&companion.path)
        ));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push("aresample=48000".to_owned());
        chain.push("aformat=channel_layouts=stereo".to_owned());
        chain.push(format!("atrim=duration={:.9}", play_ms as f64 / 1_000.0));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push(format!("adelay={lead_ms}:all=1"));
    } else {
        chain.push(format!(
            "amovie=filename={}:seek_point={:.9}:stream_index=0",
            escape_filter_path(&companion.path),
            position_ms as f64 / 1_000.0
        ));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push("aresample=48000".to_owned());
        chain.push("aformat=channel_layouts=stereo".to_owned());
        chain.push(format!("atrim=duration={span_seconds:.9}"));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
    }
    let pan = if settings.pan.is_finite() {
        settings.pan.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let left = if pan > 0.0 { 1.0 - pan } else { 1.0 };
    let right = if pan < 0.0 { 1.0 + pan } else { 1.0 };
    let gain = if settings.gain.is_finite() && settings.gain >= 0.0 {
        settings.gain
    } else {
        0.0
    };
    chain.push(volume_filter(gain, fade, source_offset_seconds));
    chain.push(format!("pan=stereo|c0={left:.8}*c0|c1={right:.8}*c1"));
    // A shorter file must not shorten the graph; silence fills the remainder.
    chain.push(format!("apad=whole_dur={span_seconds:.9}"));
    chain.push(format!("atrim=duration={span_seconds:.9}"));
    chain.push("asetpts=PTS-STARTPTS".to_owned());
    chain.join(",")
}

/// Escapes a filesystem path for the `amovie` filter's `filename` option.
///
/// FFmpeg parses a filter description twice: once for the filtergraph (where
/// `[`, `]`, `,` and `;` separate filters) and once for the option value (where
/// `:` separates options). Both levels treat `\` and `'` as escapes. Escaping
/// the option value first and then the graph result makes ordinary filenames
/// such as `Song [Remix], Artist's.wav` survive verbatim. Forward slashes avoid
/// Windows backslash ambiguity. Verified against the pinned mpv build.
fn escape_filter_path(path: &std::path::Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = absolute.to_string_lossy().replace('\\', "/");
    // Level 1: the option value.
    let option = escape_chars(&raw, |character| matches!(character, '\\' | '\'' | ':'));
    // Level 2: the filtergraph description.
    escape_chars(&option, |character| {
        matches!(character, '\\' | '\'' | '[' | ']' | ',' | ';')
    })
}

/// Prefixes every character `is_special` reports with a backslash.
fn escape_chars(value: &str, is_special: impl Fn(char) -> bool) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if is_special(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// atempo chain for a ratio, or `None` when the ratio is already 1.
fn speed_filter(speed: f64) -> Option<String> {
    if !speed.is_finite() || (speed - 1.0).abs() < 1e-9 {
        return None;
    }
    let mut remaining = speed.max(0.000_001);
    let mut tempos = Vec::new();
    while remaining > 2.0 {
        tempos.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        tempos.push(0.5);
        remaining /= 0.5;
    }
    tempos.push(remaining);
    Some(
        tempos
            .into_iter()
            .map(|value| format!("atempo={value:.8}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Volume envelope for a clip, evaluated in graph time. `elapsed_timeline_ms`
/// is how far into the clip playback begins; fades and the clip length are
/// scaled to graph time by `graph_scale`.
fn clip_volume_filter(
    gain: f64,
    elapsed_timeline_ms: u64,
    timeline_duration_ms: u64,
    fade_in_ms: u64,
    fade_out_ms: u64,
    graph_scale: f64,
) -> String {
    if fade_in_ms == 0 && fade_out_ms == 0 {
        return format!("volume={gain:.8}");
    }
    let elapsed_s = elapsed_timeline_ms as f64 / 1_000.0 * graph_scale;
    let clip_len_s = timeline_duration_ms as f64 / 1_000.0 * graph_scale;
    let mut terms = vec![format!("{gain:.8}")];
    if fade_in_ms > 0 {
        let duration = fade_in_ms as f64 / 1_000.0 * graph_scale;
        terms.push(format!("max(0,min(1,(t+{elapsed_s:.9})/{duration:.9}))"));
    }
    if fade_out_ms > 0 {
        let duration = fade_out_ms as f64 / 1_000.0 * graph_scale;
        terms.push(format!(
            "max(0,min(1,({clip_len_s:.9}-t-{elapsed_s:.9})/{duration:.9}))"
        ));
    }
    format!(
        "volume='if(isnan(t),{gain:.8},{})':eval=frame",
        terms.join("*")
    )
}

fn render_graph(
    inputs: &[MixInput<'_>],
    clip_chains: &[String],
    fade: FadeWindow,
    master_gain: f64,
    source_offset_seconds: f64,
) -> String {
    let mut graph = Vec::with_capacity(inputs.len() + clip_chains.len() + 2);
    let mut labels = Vec::with_capacity(inputs.len() + clip_chains.len());

    for input in inputs {
        let left = if input.pan > 0.0 {
            1.0 - input.pan
        } else {
            1.0
        };
        let right = if input.pan < 0.0 {
            1.0 + input.pan
        } else {
            1.0
        };
        let chain = [
            "aresample=48000".to_owned(),
            "aformat=channel_layouts=stereo".to_owned(),
            volume_filter(input.gain, fade, source_offset_seconds),
            format!("pan=stereo|c0={left:.8}*c0|c1={right:.8}*c1"),
        ];
        let label = format!("nt_live_a{}", input.ordinal);
        graph.push(format!(
            "[aid{}]{}[{label}]",
            input.track.id,
            chain.join(",")
        ));
        labels.push(format!("[{label}]"));
    }

    graph.extend(clip_chains.iter().cloned());
    for index in 0..clip_chains.len() {
        labels.push(format!("[nt_live_x{index}]"));
    }

    if labels.len() == 1 {
        graph.push(format!("{}anull[nt_live_mix]", labels[0]));
    } else {
        graph.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[nt_live_mix]",
            labels.concat(),
            labels.len()
        ));
    }
    graph.push(format!(
        "[nt_live_mix]volume={:.8},alimiter=limit={MIX_LIMIT}:level=false:latency=1[ao]",
        master_gain
    ));
    graph.join(";")
}

fn volume_filter(gain: f64, fade: FadeWindow, source_offset_seconds: f64) -> String {
    if fade.fade_in_seconds <= 0.0 && fade.fade_out_seconds <= 0.0 {
        return format!("volume={gain:.8}");
    }
    let mut terms = vec![format!("{gain:.8}")];
    if fade.fade_in_seconds > 0.0 {
        terms.push(format!(
            "max(0,min(1,(t+{source_offset_seconds:.9}-{:.9})/{:.9}))",
            fade.source_start_seconds, fade.fade_in_seconds
        ));
    }
    if fade.fade_out_seconds > 0.0 {
        terms.push(format!(
            "max(0,min(1,({:.9}-t-{source_offset_seconds:.9})/{:.9}))",
            fade.source_end_seconds, fade.fade_out_seconds
        ));
    }
    format!(
        "volume='if(isnan(t),{gain:.8},{})':eval=frame",
        terms.join("*")
    )
}

fn fade_window(segment: &Segment) -> FadeWindow {
    let speed = if segment.speed.is_finite() && segment.speed > 0.0 {
        segment.speed
    } else {
        1.0
    };
    let source_duration_ms = segment.end_ms.saturating_sub(segment.start_ms);
    let timeline_duration_ms = checked_round(source_duration_ms as f64 / speed);
    let source_duration_seconds = source_duration_ms as f64 / 1_000.0;
    let source_start_seconds = segment.start_ms as f64 / 1_000.0;
    let source_end_seconds = segment.end_ms as f64 / 1_000.0;
    let source_fade = |fade_ms: u64| {
        if fade_ms == 0 || fade_ms > timeline_duration_ms {
            return 0.0;
        }
        (fade_ms as f64 / 1_000.0 * speed).min(source_duration_seconds)
    };
    let fade_in_seconds = source_fade(segment.audio_fade_in_ms);
    let fade_out_seconds = source_fade(segment.audio_fade_out_ms);
    FadeWindow {
        source_start_seconds,
        source_end_seconds,
        fade_in_seconds,
        fade_out_seconds,
    }
}

fn checked_round(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= u64::MAX as f64 {
        return u64::MAX;
    }
    value.round() as u64
}

/// Builds an audio-only graph for the external clips that sound across an empty
/// timeline gap, so music does not stop dead when the preview crosses a gap.
///
/// `position_ms` is the graph's origin (the point the gap source starts) and
/// `gap_end_ms` is the end of the gap; clips are trimmed to that window and
/// delayed from the origin. Returns `None` when no audible clip overlaps the
/// window, which keeps the existing silent black gap. There is no embedded
/// source in a gap, so the graph mixes only `amovie` chains.
pub(crate) fn gap_audio_graph(
    project: &Project,
    position_ms: u64,
    gap_end_ms: u64,
) -> Option<String> {
    if project.master_muted || gap_end_ms <= position_ms {
        return None;
    }
    let mut chains = Vec::new();
    for clip in &project.audio_clips {
        let Some(gain) = effective_clip_gain_with_solo(clip, &project.audio_lanes, false) else {
            continue;
        };
        let clip_start = clip.timeline_start_ms;
        let clip_end = clip.timeline_end_ms();
        let play_start = clip_start.max(position_ms);
        let play_end = clip_end.min(gap_end_ms);
        if play_end <= play_start {
            continue;
        }
        let clip_speed = clip.effective_speed();
        let elapsed_ms = play_start.saturating_sub(clip_start);
        let delay_ms = clip_start.saturating_sub(position_ms);
        let source_seek_ms = clip
            .source_start_ms
            .saturating_add(checked_round(elapsed_ms as f64 * clip_speed))
            .min(clip.source_end_ms.saturating_sub(1));
        let duration_s = (play_end - play_start) as f64 / 1_000.0;

        let mut chain = vec![
            format!(
                "amovie=filename={}:seek_point={:.9}:stream_index={}",
                escape_filter_path(&clip.path),
                source_seek_ms as f64 / 1_000.0,
                clip.stream_index.unwrap_or(0)
            ),
            "asetpts=PTS-STARTPTS".to_owned(),
            "aresample=48000".to_owned(),
            "aformat=channel_layouts=stereo".to_owned(),
        ];
        if let Some(tempo) = speed_filter(clip_speed) {
            chain.push(tempo);
        }
        chain.push(format!("atrim=duration={duration_s:.9}"));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push(clip_volume_filter(
            gain,
            elapsed_ms,
            clip.timeline_duration_ms(),
            clip.fade_in_ms,
            clip.fade_out_ms,
            1.0,
        ));
        if delay_ms > 0 {
            chain.push(format!("adelay={delay_ms}:all=1"));
        }
        let label = format!("nt_live_x{}", chains.len());
        chains.push(format!("{}[{label}]", chain.join(",")));
    }
    if chains.is_empty() {
        return None;
    }
    let master_gain = if project.master_gain.is_finite() && project.master_gain >= 0.0 {
        project.master_gain
    } else {
        0.0
    };
    Some(render_graph(
        &[],
        &chains,
        FadeWindow::default(),
        master_gain,
        0.0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use noisetoggle_clip_studio::project::AudioMode;
    use std::path::PathBuf;

    fn track(id: i64, kind: TrackKind, title: &str) -> Track {
        Track {
            id,
            kind,
            title: Some(title.to_owned()),
            language: None,
            codec: Some("aac".to_owned()),
            codec_description: None,
            selected: false,
            default: false,
            external: false,
            width: None,
            height: None,
            frame_rate: None,
            channels: Some(2),
            sample_rate: Some(48_000),
        }
    }

    fn audio(id: i64, title: &str) -> Track {
        track(id, TrackKind::Audio, title)
    }

    fn video(id: i64) -> Track {
        track(id, TrackKind::Video, "video")
    }

    fn project_with_tracks(tracks: Vec<AudioTrackSettings>) -> Project {
        let mut project = Project::new(PathBuf::from("synthetic.mkv"), 10_000);
        project
            .edit_segment(0, |segment| {
                segment.audio_tracks = tracks;
                Ok(())
            })
            .unwrap();
        project
    }

    fn settings(track_id: u32, gain: f64, pan: f64) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            gain,
            pan,
            ..AudioTrackSettings::default()
        }
    }

    #[test]
    fn real_five_stream_default_mixes_only_the_combined_track_and_solo_isolates_a_stem() {
        use noisetoggle_clip_studio::library::{
            AudioTrack, initial_audio_track_settings_from_sources,
        };
        use std::collections::BTreeMap;

        let names = [
            "All Audio",
            "WardogsClient-Win64-Shipping",
            "Discord",
            "Elgato.WaveLink",
            "Microphone",
        ];
        let sources = names
            .iter()
            .enumerate()
            .map(|(index, name)| AudioTrack {
                index: index as u32,
                name: (*name).to_owned(),
                disposition: if index == 0 {
                    BTreeMap::from([("default".to_owned(), true)])
                } else {
                    BTreeMap::new()
                },
                ..AudioTrack::default()
            })
            .collect::<Vec<_>>();
        let project = project_with_tracks(initial_audio_track_settings_from_sources(&sources));
        let tracks = vec![
            video(1),
            audio(11, "All Audio"),
            audio(12, "WardogsClient-Win64-Shipping"),
            audio(13, "Discord"),
            audio(14, "Elgato.WaveLink"),
            audio(15, "Microphone"),
        ];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("[aid11]"));
        assert!(graph.contains("anull[nt_live_mix]"));
        for id in [12, 13, 14, 15] {
            assert!(!graph.contains(&format!("[aid{id}]")));
        }

        let solo = mix_graph(&project, 0, &tracks, Some(13)).unwrap();
        assert!(solo.contains("[aid13]"));
        assert!(!solo.contains("[aid11]"));
        for id in [12, 14, 15] {
            assert!(!solo.contains(&format!("[aid{id}]")));
        }
    }

    fn five_stream_project() -> Project {
        let mut project = project_with_tracks(Vec::new());
        // Mirrors the import default: the combined stream alone is enabled and
        // the separate stems are available but excluded.
        let names = [
            "All Audio",
            "WardogsClient-Win64-Shipping",
            "Discord",
            "Elgato.WaveLink",
            "Microphone",
        ];
        project
            .edit_segment(0, |segment| {
                segment.audio_tracks = names
                    .iter()
                    .enumerate()
                    .map(|(track_id, name)| AudioTrackSettings {
                        track_id: track_id as u32,
                        name: (*name).to_owned(),
                        enabled: track_id == 0,
                        ..AudioTrackSettings::default()
                    })
                    .collect();
                Ok(())
            })
            .unwrap();
        project
    }

    fn wardogs_tracks() -> Vec<Track> {
        vec![
            video(1),
            audio(1, "All Audio"),
            audio(2, "WardogsClient-Win64-Shipping"),
            audio(3, "Discord"),
            audio(4, "Elgato.WaveLink"),
            audio(5, "Microphone"),
        ]
    }

    #[test]
    fn combined_mode_ignores_every_stem_control() {
        let project = five_stream_project();
        let tracks = wardogs_tracks();
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("[aid1]"));
        for id in [2, 3, 4, 5] {
            assert!(!graph.contains(&format!("[aid{id}]")));
        }

        // Mutating, muting or unmuting stems cannot leak into Combined.
        let mut edited = five_stream_project();
        edited
            .edit_segment(0, |segment| {
                for track in &mut segment.audio_tracks {
                    if track.track_id != 0 {
                        track.enabled = true;
                        track.gain = 0.25;
                    }
                }
                segment.audio_tracks[2].muted = true;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            mix_graph(&edited, 0, &tracks, None),
            mix_graph(&project, 0, &tracks, None)
        );
    }

    #[test]
    fn individual_mode_uses_only_stems_and_never_the_combined_stream() {
        let mut project = five_stream_project();
        project
            .edit_segment(0, |segment| {
                segment.audio_mode = Some(AudioMode::Individual);
                for track in &mut segment.audio_tracks {
                    track.enabled = true;
                }
                Ok(())
            })
            .unwrap();
        let tracks = wardogs_tracks();

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(
            !graph.contains("[aid1]"),
            "combined stream must be bypassed"
        );
        for id in [2, 3, 4, 5] {
            assert!(graph.contains(&format!("[aid{id}]")));
        }
        assert!(graph.contains("amix=inputs=4:duration=longest"));

        // Muting Discord removes just that contribution.
        project
            .edit_segment(0, |segment| {
                segment.audio_tracks[2].muted = true;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(!graph.contains("[aid3]"));
        for id in [2, 4, 5] {
            assert!(graph.contains(&format!("[aid{id}]")));
        }

        // Removing the microphone excludes it as well.
        project
            .edit_segment(0, |segment| {
                segment.audio_tracks[4].enabled = false;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(!graph.contains("[aid5]"));
        assert!(graph.contains("[aid2]") && graph.contains("[aid4]"));

        // A -6 dB game level reaches only that stem's volume filter.
        project
            .edit_segment(0, |segment| {
                segment.audio_tracks[1].gain = 0.501_187;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(
            graph
                .contains("[aid2]aresample=48000,aformat=channel_layouts=stereo,volume=0.50118700")
        );
    }

    #[test]
    fn explicit_individual_without_stems_stays_silent_rather_than_falling_back_to_the_mix() {
        let mut project = five_stream_project();
        project
            .edit_segment(0, |segment| {
                segment.audio_mode = Some(AudioMode::Individual);
                Ok(())
            })
            .unwrap();
        // Import default: every stem disabled. Individual must not sneak the
        // combined stream back in; the fallback keeps the graph reachable but silent.
        let graph = mix_graph(&project, 0, &wardogs_tracks(), None).unwrap();
        assert!(!graph.contains("[aid2]"));
        assert!(graph.contains("volume=0.00000000"));
        assert!(graph.contains("[ao]"));
    }

    #[test]
    fn uses_source_ordinals_and_always_reaches_the_audio_sink() {
        let project = project_with_tracks(vec![settings(0, 0.5, -0.25), settings(1, 1.25, 0.5)]);
        let mut external = audio(55, "External");
        external.external = true;
        let tracks = vec![
            video(40),
            external,
            audio(20, "Game"),
            audio(7, "Microphone"),
        ];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();

        assert!(graph.contains("[aid20]"));
        assert!(graph.contains("[aid7]"));
        assert!(!graph.contains("[aid40]"));
        assert!(!graph.contains("[aid55]"));
        assert!(graph.contains("[aid20]aresample="));
        assert!(graph.contains("[nt_live_a0]"));
        assert!(graph.contains("volume=0.50000000"));
        assert!(graph.contains("pan=stereo|c0=1.00000000*c0|c1=0.75000000*c1"));
        assert!(graph.contains("volume=1.25000000"));
        assert!(graph.contains("pan=stereo|c0=0.50000000*c0|c1=1.00000000*c1"));
        assert!(graph.contains("amix=inputs=2:duration=longest"));
        assert!(graph.ends_with("alimiter=limit=0.95:level=false:latency=1[ao]"));
        assert_eq!(graph.matches("[nt_live_mix]").count(), 2);
    }

    #[test]
    fn neutral_single_track_uses_native_passthrough() {
        let project = project_with_tracks(Vec::new());
        assert!(mix_graph(&project, 0, &[video(1), audio(5, "Game")], None).is_none());

        let mut renamed = settings(0, 1.0, 0.0);
        renamed.name = "Game audio".to_owned();
        let project = project_with_tracks(vec![renamed]);
        assert!(mix_graph(&project, 0, &[video(1), audio(5, "Game")], None).is_none());
    }

    #[test]
    fn new_import_default_routes_only_the_default_source_to_the_mpv_sink() {
        use noisetoggle_clip_studio::library::{
            AudioTrack, initial_audio_track_settings_from_sources,
        };
        use std::collections::BTreeMap;

        let sources = vec![
            AudioTrack {
                index: 0,
                name: "Audio 1".to_owned(),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                name: "Audio 2".to_owned(),
                disposition: BTreeMap::from([("default".to_owned(), true)]),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 2,
                name: "Audio 3".to_owned(),
                ..AudioTrack::default()
            },
        ];
        let project = project_with_tracks(initial_audio_track_settings_from_sources(&sources));
        let tracks = vec![
            audio(3, "Audio 1"),
            audio(8, "Audio 2"),
            audio(11, "Audio 3"),
        ];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();

        assert!(!graph.contains("[aid3]"));
        assert!(graph.contains("[aid8]"));
        assert!(!graph.contains("[aid11]"));
        assert!(graph.contains("[aid8]aresample=48000,aformat=channel_layouts=stereo"));
        assert!(graph.ends_with("alimiter=limit=0.95:level=false:latency=1[ao]"));
    }

    #[test]
    fn gain_pan_master_and_solo_keep_a_single_track_graph_audible() {
        let gain = project_with_tracks(vec![settings(0, 0.5, 0.0)]);
        let graph = mix_graph(&gain, 0, &[audio(5, "Game")], None).unwrap();
        assert!(graph.contains("[aid5]"));
        assert!(graph.contains("volume=0.50000000"));

        let pan = project_with_tracks(vec![settings(0, 1.0, 0.25)]);
        let graph = mix_graph(&pan, 0, &[audio(5, "Game")], None).unwrap();
        assert!(graph.contains("pan=stereo|c0=0.75000000*c0|c1=1.00000000*c1"));

        let neutral = project_with_tracks(Vec::new());
        assert!(mix_graph(&neutral, 0, &[audio(5, "Game")], Some(5)).is_some());

        let mut master = project_with_tracks(Vec::new());
        master.set_master_gain(0.8).unwrap();
        let graph = mix_graph(&master, 0, &[audio(5, "Game")], None).unwrap();
        assert!(graph.contains("[nt_live_mix]volume=0.80000000"));
    }

    #[test]
    fn mute_disable_or_fade_keeps_the_single_track_graph() {
        let mut muted = settings(0, 1.0, 0.0);
        muted.muted = true;
        let project = project_with_tracks(vec![muted]);
        let graph = mix_graph(&project, 0, &[audio(5, "Game")], None).unwrap();
        assert!(graph.contains("volume=0.00000000"));

        let mut disabled = settings(0, 1.0, 0.0);
        disabled.enabled = false;
        let project = project_with_tracks(vec![disabled]);
        assert!(mix_graph(&project, 0, &[audio(5, "Game")], None).is_some());

        let mut master = project_with_tracks(Vec::new());
        master.set_master_muted(true);
        assert!(mix_graph(&master, 0, &[audio(5, "Game")], None).is_some());

        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .edit_segment(0, |segment| {
                segment.audio_fade_in_ms = 250;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&project, 0, &[audio(5, "Game")], None).unwrap();
        assert!(graph.contains("(t+0.000000000-0.000000000)/0.250000000"));
        assert!(graph.contains(":eval=frame"));

        let multi = project_with_tracks(Vec::new());
        assert!(mix_graph(&multi, 0, &[audio(5, "Game"), audio(6, "Microphone")], None,).is_some());
    }

    #[test]
    fn fades_use_seek_clock_offset_and_speed_adjusted_duration() {
        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .edit_segment(0, |segment| {
                segment.start_ms = 2_000;
                segment.end_ms = 10_000;
                segment.source_duration_ms = 10_000;
                segment.speed = 2.0;
                segment.audio_fade_in_ms = 500;
                segment.audio_fade_out_ms = 750;
                Ok(())
            })
            .unwrap();

        let graph = mix_graph(&project, 0, &[audio(3, "Game")], None).unwrap();

        assert!(graph.contains("(t+2.000000000-2.000000000)/1.000000000"));
        assert!(graph.contains("(10.000000000-t-2.000000000)/1.500000000"));
        assert!(graph.contains("if(isnan(t),"));
        assert!(!graph.contains("afade="));

        let resumed = mix_graph_at(&project, 0, &[audio(3, "Game")], None, 3_000).unwrap();
        assert!(resumed.contains("(t+3.000000000-2.000000000)/1.000000000"));
        assert!(resumed.contains("(10.000000000-t-3.000000000)/1.500000000"));
    }

    #[test]
    fn master_mute_keeps_only_the_first_source_track_at_zero_gain() {
        let mut project = project_with_tracks(vec![settings(0, 0.8, 0.0), settings(1, 1.2, 0.0)]);
        project.set_master_muted(true);
        let tracks = vec![audio(11, "Game"), audio(12, "Microphone")];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();

        assert!(graph.contains("[aid11]"));
        assert!(!graph.contains("[aid12]"));
        assert!(graph.contains("volume=0.00000000,pan="));
        assert!(graph.contains("alimiter=limit=0.95:level=false:latency=1[ao]"));
    }

    #[test]
    fn all_muted_tracks_still_produce_a_valid_silent_graph() {
        let mut first = settings(0, 0.6, 0.0);
        first.muted = true;
        let mut second = settings(1, 0.9, 0.0);
        second.enabled = false;
        let project = project_with_tracks(vec![first, second]);

        let graph = mix_graph(
            &project,
            0,
            &[audio(21, "Game"), audio(22, "Microphone")],
            None,
        )
        .unwrap();

        assert!(graph.contains("[aid21]"));
        assert!(!graph.contains("[aid22]"));
        assert!(graph.contains("volume=0.00000000"));
        assert!(graph.contains("[nt_live_mix]"));
        assert!(graph.contains("[ao]"));
    }

    #[test]
    fn audition_selects_one_mpv_track_and_keeps_source_ordinal_settings() {
        let mut solo = settings(1, 0.7, -1.0);
        solo.muted = true;
        solo.enabled = false;
        let project = project_with_tracks(vec![settings(0, 0.2, 0.0), solo]);
        let graph = mix_graph(
            &project,
            0,
            &[audio(31, "Game"), audio(44, "Microphone")],
            Some(44),
        )
        .unwrap();

        assert!(!graph.contains("[aid31]"));
        assert!(graph.contains("[aid44]"));
        assert!(graph.contains("volume=0.70000000"));
        assert!(graph.contains("c1=0.00000000*c1"));
        assert!(graph.contains("[nt_live_mix]volume=1.00000000"));
    }

    #[test]
    fn unavailable_audition_falls_back_to_the_normal_audible_mix() {
        let project = project_with_tracks(vec![settings(0, 0.25, 0.0), settings(1, 0.75, 0.0)]);
        let graph = mix_graph(
            &project,
            0,
            &[audio(31, "Game"), audio(44, "Microphone")],
            Some(999),
        )
        .unwrap();

        assert!(graph.contains("[aid31]"));
        assert!(graph.contains("[aid44]"));
        assert!(graph.contains("amix=inputs=2:duration=longest"));
        assert!(graph.contains("volume=0.25000000"));
        assert!(graph.contains("volume=0.75000000"));
    }

    #[test]
    fn missing_or_invalid_sources_return_none() {
        let project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        assert!(mix_graph(&project, 0, &[], None).is_none());
        assert!(mix_graph(&project, 0, &[video(2)], None).is_none());
        assert!(mix_graph(&project, 1, &[audio(3, "Game")], None).is_none());
    }

    #[test]
    fn removed_sources_are_silent_and_combined_never_falls_back_to_stems() {
        // Individual mode: removing one stem excludes just that stream.
        let mut individual = five_stream_project();
        individual
            .edit_segment(0, |segment| {
                segment.audio_mode = Some(AudioMode::Individual);
                for track in &mut segment.audio_tracks {
                    track.enabled = true;
                }
                segment.audio_tracks[4].removed = true;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&individual, 0, &wardogs_tracks(), None).unwrap();
        assert!(!graph.contains("[aid5]"), "removed mic must be silent");
        for id in [2, 3, 4] {
            assert!(graph.contains(&format!("[aid{id}]")));
        }

        // Combined mode: removing the mix stream doesn't leak its stems.
        let mut combined = five_stream_project();
        combined
            .edit_segment(0, |segment| {
                segment.audio_tracks[0].removed = true;
                Ok(())
            })
            .unwrap();
        let graph = mix_graph(&combined, 0, &wardogs_tracks(), None).unwrap();
        for id in [2, 3, 4, 5] {
            assert!(!graph.contains(&format!("[aid{id}]")));
        }
        assert!(graph.contains("volume=0.00000000"));
        assert!(graph.contains("[ao]"));
    }

    #[test]
    fn removed_single_neutral_track_is_not_passed_through() {
        let mut removed = settings(0, 1.0, 0.0);
        removed.removed = true;
        let project = project_with_tracks(vec![removed]);
        let graph = mix_graph(&project, 0, &[audio(5, "Game")], None)
            .expect("removed audio must keep a silent graph, not native passthrough");
        assert!(graph.contains("[aid5]"));
        assert!(graph.contains("volume=0.00000000"));
    }

    #[test]
    fn lane_solo_silences_embedded_audio_and_non_soloed_clips() {
        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .add_audio_clip(PathBuf::from("C:/clips/beep.wav"), None, 1_000, 0, None)
            .unwrap();
        project.audio_lanes[0].solo = true;
        let tracks = [audio(5, "Game")];

        // The soloed lane's clip sounds; the embedded source stays silent.
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("amovie="));
        assert!(!graph.contains("[aid5]"));
        assert!(graph.contains("[nt_live_x0]anull[nt_live_mix]"));

        // Muting the clip leaves nothing soloed audible: the graph is silent.
        project.audio_clips[0].muted = true;
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(!graph.contains("amovie="));
        assert!(graph.contains("volume=0.00000000"));
    }

    #[test]
    fn external_clip_is_placed_at_its_timeline_offset() {
        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .add_audio_clip(PathBuf::from("C:/clips/beep.wav"), None, 1_000, 2_500, None)
            .unwrap();
        let tracks = [audio(5, "Game")];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        // Drive colon escaped at the option level and again at the graph level.
        assert!(
            graph.contains(
                r"amovie=filename=C\\:/clips/beep.wav:seek_point=0.000000000:stream_index=0"
            ),
            "{graph}"
        );
        assert!(graph.contains("atrim=duration=1.000000000"));
        assert!(graph.contains("adelay=2500:all=1"));
        assert!(graph.contains("amix=inputs=2:duration=longest"));

        // Seeking into the middle of the clip skips its elapsed part.
        let resumed = mix_graph_at(&project, 0, &tracks, None, 3_000).unwrap();
        assert!(resumed.contains("seek_point=0.500000000"));
        assert!(resumed.contains("atrim=duration=0.500000000"));
        assert!(!resumed.contains("adelay="));
    }

    #[test]
    fn external_clip_escapes_music_filenames_for_both_filter_levels() {
        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .add_audio_clip(
                PathBuf::from(r"C:/clips/Song [Remix], Artist's.wav"),
                None,
                1_000,
                0,
                None,
            )
            .unwrap();
        let graph = mix_graph(&project, 0, &[audio(5, "Game")], None).unwrap();
        // `[`, `]`, `,` and `'` and the drive colon are escaped, and the value
        // is unquoted so a literal apostrophe cannot terminate a quote.
        assert!(
            graph.contains(r"C\\:/clips/Song \[Remix\]\, Artist\\\'s.wav"),
            "{graph}"
        );
        assert!(!graph.contains("filename='"), "{graph}");
    }

    fn companion_settings(
        track_id: u32,
        path: &str,
        offset_ms: i64,
        duration_ms: u64,
    ) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            name: "Microphone".to_owned(),
            companion: Some(CompanionAudio {
                path: PathBuf::from(path),
                offset_ms,
                duration_ms,
                ..CompanionAudio::default()
            }),
            ..AudioTrackSettings::default()
        }
    }

    #[test]
    fn companion_mic_holds_silence_for_a_positive_offset() {
        let mut mic = companion_settings(1000, "C:/clips/mic.m4a", 250, 10_000);
        mic.gain = 0.5;
        mic.pan = -1.0;
        let project = project_with_tracks(vec![settings(0, 1.0, 0.0), mic]);
        let graph = mix_graph(&project, 0, &[audio(5, "Game")], None).unwrap();

        // The file starts 250 ms after the video: silence, then its samples.
        assert!(
            graph.contains(
                r"amovie=filename=C\\:/clips/mic.m4a:seek_point=0.000000000:stream_index=0"
            ),
            "{graph}"
        );
        assert!(graph.contains("atrim=duration=9.750000000"), "{graph}");
        assert!(graph.contains("adelay=250:all=1"), "{graph}");
        assert!(graph.contains("volume=0.50000000"), "{graph}");
        assert!(
            graph.contains("pan=stereo|c0=1.00000000*c0|c1=0.00000000*c1"),
            "{graph}"
        );
        // Embedded audio plus the microphone are mixed, never only one.
        assert!(graph.contains("[aid5]"), "{graph}");
        assert!(graph.contains("[nt_live_x0]"), "{graph}");
    }

    #[test]
    fn companion_mic_uses_the_current_source_position_after_a_seek() {
        // Negative offset: the file starts 500 ms before the video, so its
        // first played sample at source zero is 0.5 s into the file.
        let project = project_with_tracks(vec![
            settings(0, 1.0, 0.0),
            companion_settings(1000, "C:/clips/mic.m4a", -500, 20_000),
        ]);
        let tracks = [audio(5, "Game")];
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("seek_point=0.500000000"), "{graph}");
        assert!(!graph.contains("adelay="), "{graph}");

        let resumed = mix_graph_at(&project, 0, &tracks, None, 3_000).unwrap();
        assert!(resumed.contains("seek_point=3.500000000"), "{resumed}");
        assert!(resumed.contains("atrim=duration=7.000000000"), "{resumed}");
    }

    #[test]
    fn companion_mic_is_silent_when_muted_or_a_lane_is_soloed() {
        let mut project = project_with_tracks(vec![
            settings(0, 1.0, 0.0),
            companion_settings(1000, "C:/clips/mic.m4a", 0, 10_000),
        ]);
        let tracks = [audio(5, "Game")];
        assert!(
            mix_graph(&project, 0, &tracks, None)
                .unwrap()
                .contains("amovie=")
        );

        project.segments[0].audio_tracks[1].muted = true;
        assert!(
            !mix_graph(&project, 0, &tracks, None)
                .unwrap()
                .contains("amovie=")
        );

        project.segments[0].audio_tracks[1].muted = false;
        project
            .audio_lanes
            .push(noisetoggle_clip_studio::project::AudioLane {
                id: 1,
                solo: true,
                ..noisetoggle_clip_studio::project::AudioLane::default()
            });
        assert!(
            !mix_graph(&project, 0, &tracks, None)
                .unwrap()
                .contains("amovie=")
        );
    }

    #[test]
    fn auditioning_an_embedded_source_silences_the_companion_mic() {
        let project = project_with_tracks(vec![
            settings(0, 1.0, 0.0),
            companion_settings(1000, "C:/clips/mic.m4a", 0, 10_000),
        ]);
        let tracks = [audio(5, "Game")];
        let graph = mix_graph(&project, 0, &tracks, Some(5)).unwrap();
        assert!(graph.contains("[aid5]"), "{graph}");
        assert!(!graph.contains("amovie="), "{graph}");
    }

    #[test]
    fn a_companion_only_segment_still_produces_a_mix_graph() {
        let project = project_with_tracks(vec![companion_settings(
            1000,
            "C:/clips/mic.m4a",
            0,
            10_000,
        )]);
        let graph = mix_graph(&project, 0, &[video(1)], None)
            .expect("companion audio must not depend on an embedded stream");
        assert!(graph.contains("amovie="), "{graph}");
        assert!(!graph.contains("[aid"), "{graph}");
        assert!(graph.contains("[ao]"), "{graph}");
        // mpv applies the segment speed to the whole graph: no extra tempo.
        assert!(!graph.contains("atempo="), "{graph}");
    }

    #[test]
    fn companion_replaces_an_embedded_microphone_in_preview() {
        let mut game = settings(0, 1.0, 0.0);
        game.name = "Game".to_owned();
        let mut embedded_mic = settings(1, 1.0, 0.0);
        embedded_mic.name = "Microphone".to_owned();
        let mut project = project_with_tracks(vec![
            game,
            embedded_mic,
            companion_settings(1000, "C:/clips/mic.m4a", 0, 10_000),
        ]);
        let tracks = [audio(5, "Game"), audio(6, "Microphone")];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("[aid5]"), "{graph}");
        assert!(!graph.contains("[aid6]"), "{graph}");
        assert!(graph.contains("amovie="), "{graph}");

        project.segments[0].audio_tracks[2].muted = true;
        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("[aid6]"), "{graph}");
        assert!(!graph.contains("amovie="), "{graph}");
    }

    #[test]
    fn soloing_the_companion_row_isolates_the_microphone() {
        let project = project_with_tracks(vec![
            settings(0, 1.0, 0.0),
            companion_settings(1000, "C:/clips/mic.m4a", 0, 10_000),
        ]);
        let tracks = [audio(5, "Game")];
        let graph = mix_graph_at_with_segment_solo(&project, 0, &tracks, None, Some(1000), 0)
            .expect("a soloed companion must still build a graph");
        assert!(graph.contains("amovie="), "{graph}");
        assert!(!graph.contains("[aid5]"), "{graph}");

        // Soloing an embedded row silences the companion; the caller passes the
        // mpv track id through the established audition argument.
        let graph = mix_graph_at_with_segment_solo(&project, 0, &tracks, Some(5), None, 0).unwrap();
        assert!(!graph.contains("amovie="), "{graph}");
        assert!(graph.contains("[aid5]"), "{graph}");

        // A removed soloed companion stays silent instead of leaking desktop
        // audio through a fallback.
        let mut removed = project.clone();
        removed.segments[0].audio_tracks[1].removed = true;
        let graph = mix_graph_at_with_segment_solo(&removed, 0, &tracks, None, Some(1000), 0)
            .expect("removed companion solo keeps a silent graph");
        assert!(!graph.contains("amovie="), "{graph}");
        assert!(graph.contains("volume=0.00000000"), "{graph}");
    }

    #[test]
    fn external_clip_applies_speed_fades_and_lane_gain() {
        let mut project = project_with_tracks(vec![settings(0, 1.0, 0.0)]);
        project
            .add_audio_clip(PathBuf::from("C:/clips/beep.wav"), None, 2_000, 0, None)
            .unwrap();
        project.audio_clips[0].speed = 2.0;
        project.audio_clips[0].fade_in_ms = 200;
        project.audio_clips[0].fade_out_ms = 200;
        project.audio_clips[0].gain = 0.5;
        project.audio_lanes[0].gain = 0.5;
        let tracks = [audio(5, "Game")];

        let graph = mix_graph(&project, 0, &tracks, None).unwrap();
        assert!(graph.contains("atempo=2.00000000"));
        assert!(graph.contains("atrim=duration=1.000000000"));
        // Clip gain 0.5 x lane gain 0.5 folded into the eval=frame envelope.
        assert!(graph.contains("if(isnan(t),0.25000000,"));
        // Fades are evaluated against graph time at the seek origin.
        assert!(graph.contains("/0.200000000"));
        assert!(graph.contains(":eval=frame"));
    }

    #[test]
    fn video_only_segment_still_mixes_external_clips() {
        let mut project = project_with_tracks(Vec::new());
        project
            .add_audio_clip(PathBuf::from("C:/clips/beep.wav"), None, 1_000, 0, None)
            .unwrap();
        let graph = mix_graph(&project, 0, &[video(1)], None)
            .expect("external audio must not depend on an embedded stream");
        assert!(graph.contains("amovie="));
        assert!(!graph.contains("[aid"));
        assert!(graph.contains("[ao]"));
    }

    #[test]
    fn gap_audio_graph_is_none_when_no_clip_overlaps_the_gap() {
        let mut project = project_with_tracks(Vec::new());
        project
            .add_audio_clip(PathBuf::from("C:/clips/early.wav"), None, 1_000, 0, None)
            .unwrap();
        // The clip ends at 1 s; the gap starts at 5 s.
        assert!(gap_audio_graph(&project, 5_000, 6_000).is_none());
        // A zero-length or inverted window stays silent too.
        assert!(gap_audio_graph(&project, 6_000, 6_000).is_none());
    }

    #[test]
    fn gap_audio_graph_plays_only_clips_that_reach_into_the_gap() {
        let mut project = project_with_tracks(Vec::new());
        // Spans the gap origin at 5 s: seek 1 s in, play the remaining 1 s.
        project
            .add_audio_clip(PathBuf::from("C:/clips/span.wav"), None, 2_000, 4_000, None)
            .unwrap();
        // Starts inside the gap: delayed 500 ms, plays 0.5 s.
        project
            .add_audio_clip(PathBuf::from("C:/clips/late.wav"), None, 500, 5_500, None)
            .unwrap();

        let graph = gap_audio_graph(&project, 5_000, 6_000).expect("clips overlap the gap");
        assert!(
            graph.contains(r"amovie=filename=C\\:/clips/span.wav:seek_point=1.000000000"),
            "{graph}"
        );
        assert!(graph.contains("atrim=duration=1.000000000"), "{graph}");
        assert!(
            graph.contains(r"amovie=filename=C\\:/clips/late.wav:seek_point=0.000000000"),
            "{graph}"
        );
        assert!(graph.contains("atrim=duration=0.500000000"), "{graph}");
        assert!(graph.contains("adelay=500:all=1"), "{graph}");
        assert!(graph.contains("amix=inputs=2:duration=longest"), "{graph}");
        assert!(
            !graph.contains("[aid"),
            "a gap has no embedded source: {graph}"
        );
        assert!(graph.contains("[ao]"));
    }

    #[test]
    fn gap_audio_graph_respects_mute_and_solo() {
        let mut project = project_with_tracks(Vec::new());
        project
            .add_audio_clip(PathBuf::from("C:/clips/beep.wav"), None, 2_000, 5_000, None)
            .unwrap();
        assert!(gap_audio_graph(&project, 5_000, 6_000).is_some());

        project.audio_clips[0].muted = true;
        assert!(gap_audio_graph(&project, 5_000, 6_000).is_none());

        project.audio_clips[0].muted = false;
        project.audio_lanes[0].muted = true;
        assert!(gap_audio_graph(&project, 5_000, 6_000).is_none());

        project.audio_lanes[0].muted = false;
        project.master_muted = true;
        assert!(gap_audio_graph(&project, 5_000, 6_000).is_none());
    }

    // ---------------------------------------------------------------------
    // Headless preview measurement against a real recording.
    //
    // Runs the exact `lavfi-complex` graph value the app sends to mpv through
    // the pinned mpv build with `--ao=pcm`, then compares the decoded result
    // with each source stream decoded alone by ffmpeg. Ignored by default so
    // normal test runs never depend on external media.
    // ---------------------------------------------------------------------

    const MEASURE_BLOCK: usize = 960; // 20 ms at 48 kHz

    #[derive(Clone, Copy)]
    enum Expected<'a> {
        AllAudio,
        Components(&'a [u32]),
        Silence,
    }

    struct Scenario<'a> {
        id: &'a str,
        mode: Option<AudioMode>,
        enabled: &'a [u32],
        muted: &'a [u32],
        gains: &'a [(u32, f64)],
        expected: Expected<'a>,
    }

    fn env_path(name: &str) -> Option<PathBuf> {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    }

    fn read_wav_mono(path: &std::path::Path) -> anyhow::Result<Vec<f32>> {
        use anyhow::{Context, bail};
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        if bytes.len() < 12 || &bytes[0..4] != b"RIFF" {
            bail!("{} is not a RIFF WAV", path.display());
        }
        let mut pos = 12usize;
        let mut channels = 1usize;
        let mut bits = 32u16;
        let mut format = 3u16;
        let mut data: &[u8] = &[];
        while pos + 8 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let body = &bytes[pos + 8..(pos + 8 + size).min(bytes.len())];
            match &bytes[pos..pos + 4] {
                b"fmt " => {
                    if body.len() >= 16 {
                        format = u16::from_le_bytes([body[0], body[1]]);
                        channels = (u16::from_le_bytes([body[2], body[3]]) as usize).max(1);
                        bits = u16::from_le_bytes([body[14], body[15]]);
                        if format == 0xFFFE && body.len() >= 26 {
                            format = u16::from_le_bytes([body[24], body[25]]);
                        }
                    }
                }
                b"data" => {
                    data = body;
                    break;
                }
                _ => {}
            }
            pos += 8 + size + (size & 1);
        }
        if data.is_empty() {
            bail!("{} has no data chunk", path.display());
        }
        Ok(match (format, bits) {
            (3, 32) => data
                .chunks_exact(4 * channels)
                .map(|frame| {
                    (0..channels)
                        .map(|c| f32::from_le_bytes(frame[c * 4..c * 4 + 4].try_into().unwrap()))
                        .sum::<f32>()
                        / channels as f32
                })
                .collect(),
            (1, 16) => data
                .chunks_exact(2 * channels)
                .map(|frame| {
                    (0..channels)
                        .map(|c| {
                            f32::from(i16::from_le_bytes(
                                frame[c * 2..c * 2 + 2].try_into().unwrap(),
                            )) / 32768.0
                        })
                        .sum::<f32>()
                        / channels as f32
                })
                .collect(),
            other => bail!("{} uses unsupported WAV format {other:?}", path.display()),
        })
    }

    fn f32le_mono(bytes: &[u8], channels: usize) -> Vec<f32> {
        bytes
            .chunks_exact(4 * channels)
            .map(|frame| {
                (0..channels)
                    .map(|c| f32::from_le_bytes(frame[c * 4..c * 4 + 4].try_into().unwrap()))
                    .sum::<f32>()
                    / channels as f32
            })
            .collect()
    }

    fn decode_reference(
        ffmpeg: &std::path::Path,
        file: &std::path::Path,
        ordinal: u32,
        start: &str,
        seconds: &str,
    ) -> anyhow::Result<Vec<f32>> {
        use anyhow::{Context, bail};
        let output = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-nostdin", "-ss", start, "-t", seconds, "-i"])
            .arg(file)
            .args([
                "-map",
                &format!("0:a:{ordinal}"),
                "-ac",
                "2",
                "-ar",
                "48000",
                "-f",
                "f32le",
                "-",
            ])
            .output()
            .with_context(|| format!("decode audio stream {ordinal}"))?;
        if !output.status.success() {
            bail!(
                "ffmpeg stream {ordinal} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(f32le_mono(&output.stdout, 2))
    }

    fn rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mean_square = samples
            .iter()
            .map(|sample| f64::from(*sample) * f64::from(*sample))
            .sum::<f64>()
            / samples.len() as f64;
        mean_square.sqrt()
    }

    fn rms_db(samples: &[f32]) -> f64 {
        20.0 * (rms(samples) + 1e-12).log10()
    }

    fn envelope(samples: &[f32]) -> Vec<f32> {
        samples
            .chunks(MEASURE_BLOCK)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| {
                (chunk
                    .iter()
                    .map(|sample| f64::from(*sample) * f64::from(*sample))
                    .sum::<f64>()
                    / chunk.len() as f64)
                    .sqrt() as f32
            })
            .collect()
    }

    fn standardized(values: &[f32]) -> Vec<f64> {
        let n = values.len().max(1) as f64;
        let mean = values.iter().map(|v| f64::from(*v)).sum::<f64>() / n;
        let variance = values
            .iter()
            .map(|v| (f64::from(*v) - mean).powi(2))
            .sum::<f64>()
            / n;
        let std = variance.sqrt().max(1e-12);
        values
            .iter()
            .map(|v| (f64::from(*v) - mean) / std)
            .collect()
    }

    fn pearson(a: &[f64], b: &[f64]) -> f64 {
        let n = a.len().min(b.len());
        if n < 2 {
            return 0.0;
        }
        let mean_a = a[..n].iter().sum::<f64>() / n as f64;
        let mean_b = b[..n].iter().sum::<f64>() / n as f64;
        let mut cov = 0.0;
        let mut var_a = 0.0;
        let mut var_b = 0.0;
        for i in 0..n {
            let da = a[i] - mean_a;
            let db = b[i] - mean_b;
            cov += da * db;
            var_a += da * da;
            var_b += db * db;
        }
        if var_a <= 1e-15 || var_b <= 1e-15 {
            return 0.0;
        }
        cov / (var_a.sqrt() * var_b.sqrt())
    }

    /// Best envelope correlation over +/- 1 s, plus the lag in 20 ms blocks.
    fn best_envelope_corr(a: &[f32], b: &[f32], max_lag: isize) -> (f64, isize) {
        let ea = standardized(&envelope(a));
        let eb = standardized(&envelope(b));
        let mut best: (f64, isize) = (0.0, 0);
        for lag in -max_lag..=max_lag {
            let (start_a, start_b) = if lag >= 0 {
                (lag as usize, 0usize)
            } else {
                (0usize, (-lag) as usize)
            };
            let len = ea
                .len()
                .saturating_sub(start_a)
                .min(eb.len().saturating_sub(start_b));
            if len < 10 {
                continue;
            }
            let corr = pearson(&ea[start_a..start_a + len], &eb[start_b..start_b + len]);
            if corr.abs() > best.0.abs() {
                best = (corr, lag);
            }
        }
        best
    }

    /// Sample correlation after shifting by the envelope best lag.
    fn aligned_sample_corr(a: &[f32], b: &[f32], lag_blocks: isize) -> f64 {
        let shift = lag_blocks * MEASURE_BLOCK as isize;
        let (start_a, start_b) = if shift >= 0 {
            (shift as usize, 0usize)
        } else {
            (0usize, (-shift) as usize)
        };
        let len = a
            .len()
            .saturating_sub(start_a)
            .min(b.len().saturating_sub(start_b));
        if len < MEASURE_BLOCK * 5 {
            return 0.0;
        }
        let sa: Vec<f64> = a[start_a..start_a + len]
            .iter()
            .map(|v| f64::from(*v))
            .collect();
        let sb: Vec<f64> = b[start_b..start_b + len]
            .iter()
            .map(|v| f64::from(*v))
            .collect();
        pearson(&sa, &sb)
    }

    fn scaled_sum(
        references: &std::collections::BTreeMap<u32, Vec<f32>>,
        ids: &[u32],
        gains: &[(u32, f64)],
    ) -> Vec<f32> {
        let length = ids
            .iter()
            .filter_map(|id| references.get(id).map(Vec::len))
            .min()
            .unwrap_or(0);
        let mut sum = vec![0.0f32; length];
        for id in ids {
            let Some(reference) = references.get(id) else {
                continue;
            };
            let gain = gains
                .iter()
                .find(|(track, _)| track == id)
                .map_or(1.0, |(_, gain)| *gain) as f32;
            for (slot, sample) in sum.iter_mut().zip(&reference[..length]) {
                *slot += sample * gain;
            }
        }
        sum
    }

    /// Correlates "reference scenario minus this scenario" with the source the
    /// control was supposed to remove. A quiet stem still yields a clean
    /// residual, so this proves the control acted even when the stem sits far
    /// below the mix level.
    fn residual_metrics(
        outputs: &std::collections::BTreeMap<String, Vec<f32>>,
        base: &str,
        current: &[f32],
        references: &std::collections::BTreeMap<u32, Vec<f32>>,
        removed: &[u32],
        gains: &[(u32, f64)],
    ) -> (f64, f64) {
        let Some(reference) = outputs.get(base) else {
            return (0.0, 0.0);
        };
        let length = reference.len().min(current.len());
        let residual: Vec<f32> = (0..length)
            .map(|index| reference[index] - current[index])
            .collect();
        let expected = scaled_sum(references, removed, gains);
        let (corr, lag) = best_envelope_corr(&residual, &expected, 50);
        (corr, aligned_sample_corr(&residual, &expected, lag))
    }

    fn write_preview_metrics(evidence: &std::path::Path, rows: &[String]) -> anyhow::Result<()> {
        let header = "scenario,rms_db,rms_ratio_vs_combined,corr_all_audio,corr_expected,expected_sample_corr,corr_game,corr_discord,corr_wave,corr_mic,residual_corr,residual_sample_corr";
        std::fs::write(
            evidence.join("preview-metrics.csv"),
            format!("{header}\n{}\n", rows.join("\n")),
        )?;
        Ok(())
    }

    #[test]
    #[ignore = "set NOISETOGGLE_REAL_AUDIO_FILE, NOISETOGGLE_MPV, NOISETOGGLE_FFMPEG, NOISETOGGLE_FFPROBE and NOISETOGGLE_AUDIO2_EVIDENCE"]
    fn real_recording_preview_audio2_measurement() {
        let (Some(file), Some(mpv), Some(ffmpeg), Some(ffprobe), Some(evidence)) = (
            env_path("NOISETOGGLE_REAL_AUDIO_FILE"),
            env_path("NOISETOGGLE_MPV"),
            env_path("NOISETOGGLE_FFMPEG"),
            env_path("NOISETOGGLE_FFPROBE"),
            env_path("NOISETOGGLE_AUDIO2_EVIDENCE"),
        ) else {
            eprintln!("Skipped audio2 preview measurement: one or more env paths are unset");
            return;
        };
        run_preview_audio2_measurement(&file, &mpv, &ffmpeg, &ffprobe, &evidence)
            .expect("preview audio2 measurement");
    }

    fn run_preview_audio2_measurement(
        file: &std::path::Path,
        mpv: &std::path::Path,
        ffmpeg: &std::path::Path,
        ffprobe: &std::path::Path,
        evidence: &std::path::Path,
    ) -> anyhow::Result<()> {
        use noisetoggle_clip_studio::library::{initial_audio_track_settings_from_sources, probe};
        use std::collections::BTreeMap;
        use std::process::Command;

        std::fs::create_dir_all(evidence)?;
        let info = probe(ffprobe, file)?;
        anyhow::ensure!(
            info.audio_tracks.len() >= 5,
            "expected at least five audio streams, found {}",
            info.audio_tracks.len()
        );
        let base_settings = initial_audio_track_settings_from_sources(&info.audio_tracks);
        let start_secs = std::env::var("NOISETOGGLE_AUDIO2_START")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60);
        let start = start_secs.to_string();
        let start_ms = start_secs * 1_000;

        let mut references: BTreeMap<u32, Vec<f32>> = BTreeMap::new();
        for ordinal in 0..info.audio_tracks.len() as u32 {
            references.insert(
                ordinal,
                decode_reference(ffmpeg, file, ordinal, &start, "10")?,
            );
        }
        let all_audio = references.get(&0).cloned().unwrap_or_default();

        let scenarios = [
            Scenario {
                id: "combined_default",
                mode: None,
                enabled: &[0],
                muted: &[],
                gains: &[],
                expected: Expected::AllAudio,
            },
            Scenario {
                id: "combined_stem_controls_ignored",
                mode: Some(AudioMode::Combined),
                enabled: &[0, 1, 2, 3],
                muted: &[2],
                gains: &[(1, 0.25)],
                expected: Expected::AllAudio,
            },
            Scenario {
                id: "individual_default",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[],
                gains: &[],
                expected: Expected::Components(&[1, 2, 3, 4]),
            },
            Scenario {
                id: "individual_discord_muted",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[2],
                gains: &[],
                expected: Expected::Components(&[1, 3, 4]),
            },
            Scenario {
                id: "individual_mic_removed",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3],
                muted: &[],
                gains: &[],
                expected: Expected::Components(&[1, 2, 3]),
            },
            Scenario {
                id: "individual_game_mic_only",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 4],
                muted: &[],
                gains: &[],
                expected: Expected::Components(&[1, 4]),
            },
            Scenario {
                id: "individual_discord_minus6db",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[],
                gains: &[(2, 0.501_187)],
                expected: Expected::Components(&[1, 2, 3, 4]),
            },
            Scenario {
                id: "combined_all_audio_muted",
                mode: Some(AudioMode::Combined),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[0],
                gains: &[],
                expected: Expected::Silence,
            },
        ];

        let tracks: Vec<Track> = info
            .audio_tracks
            .iter()
            .enumerate()
            .map(|(ordinal, source)| audio(ordinal as i64 + 1, &source.name))
            .collect();

        let mut rows = Vec::new();
        let mut graph_lines = Vec::new();
        let mut outputs: BTreeMap<String, Vec<f32>> = BTreeMap::new();
        let mut baseline_rms = 0.0f64;
        for scenario in &scenarios {
            let mut project = Project::new(file.to_path_buf(), info.duration_ms);
            project
                .edit_segment(0, |segment| {
                    segment.start_ms = start_ms;
                    segment.end_ms = start_ms + 10_000;
                    segment.source_duration_ms = info.duration_ms;
                    segment.audio_tracks = base_settings.clone();
                    segment.audio_mode = scenario.mode;
                    for track in &mut segment.audio_tracks {
                        track.enabled = scenario.enabled.contains(&track.track_id);
                        track.muted = scenario.muted.contains(&track.track_id);
                        if let Some((_, gain)) =
                            scenario.gains.iter().find(|(id, _)| *id == track.track_id)
                        {
                            track.gain = *gain;
                        }
                    }
                    Ok(())
                })
                .unwrap();
            let graph = mix_graph_at(&project, 0, &tracks, None, start_ms)
                .expect("multi-stream preview graph");
            let wav = evidence.join(format!("preview-{}.wav", scenario.id));
            let _ = std::fs::remove_file(&wav);
            let status = Command::new(mpv)
                .args([
                    "--no-config",
                    "--load-scripts=no",
                    "--no-osc",
                    "--osd-level=0",
                    "--no-input-default-bindings",
                    "--input-vo-keyboard=no",
                    "--no-input-terminal",
                    "--terminal=no",
                    "--msg-level=all=error",
                    "--keep-open=no",
                    "--force-window=no",
                    "--no-video",
                    "--audio-client-name=NoiseToggle audio2 measurement",
                    "--save-position-on-quit=no",
                    "--sub-auto=no",
                    "--sid=no",
                    "--audio-file-auto=no",
                    "--volume=100",
                    "--volume-max=100",
                    "--ao=pcm",
                    "--length=10",
                ])
                .arg(format!("--start={start}"))
                .arg(format!("--ao-pcm-file={}", wav.display()))
                .arg(format!("--lavfi-complex={graph}"))
                .arg(file)
                .status()?;
            anyhow::ensure!(status.success(), "mpv failed for {}", scenario.id);
            let output = read_wav_mono(&wav)?;
            outputs.insert(scenario.id.to_owned(), output.clone());
            let expected = match scenario.expected {
                Expected::AllAudio => all_audio.clone(),
                Expected::Components(ids) => scaled_sum(&references, ids, scenario.gains),
                Expected::Silence => vec![0.0; output.len()],
            };
            let (corr_expected, lag) = best_envelope_corr(&output, &expected, 50);
            let expected_sample_corr = if matches!(scenario.expected, Expected::Silence) {
                0.0
            } else {
                aligned_sample_corr(&output, &expected, lag)
            };
            let (corr_all, _) = best_envelope_corr(&output, &all_audio, 50);
            let source_corr = |ordinal: u32| {
                references.get(&ordinal).map_or(0.0, |reference| {
                    best_envelope_corr(&output, reference, 50).0
                })
            };
            let output_rms = rms(&output);
            if scenario.id == "combined_default" {
                baseline_rms = output_rms;
            }
            let ratio = if baseline_rms > 0.0 {
                output_rms / baseline_rms
            } else {
                0.0
            };
            let (residual_corr, residual_sample_corr) = match scenario.id {
                "individual_discord_muted" => residual_metrics(
                    &outputs,
                    "individual_default",
                    &output,
                    &references,
                    &[2],
                    &[],
                ),
                "individual_mic_removed" => residual_metrics(
                    &outputs,
                    "individual_default",
                    &output,
                    &references,
                    &[4],
                    &[],
                ),
                "individual_game_mic_only" => residual_metrics(
                    &outputs,
                    "individual_default",
                    &output,
                    &references,
                    &[2, 3],
                    &[],
                ),
                "individual_discord_minus6db" => residual_metrics(
                    &outputs,
                    "individual_default",
                    &output,
                    &references,
                    &[2],
                    &[(2, 0.501_187)],
                ),
                _ => (0.0, 0.0),
            };
            graph_lines.push(format!("{}\t{graph}", scenario.id));
            rows.push(format!(
                "{},{:.3},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
                scenario.id,
                rms_db(&output),
                ratio,
                corr_all,
                corr_expected,
                expected_sample_corr,
                source_corr(1),
                source_corr(2),
                source_corr(3),
                source_corr(4),
                residual_corr,
                residual_sample_corr,
            ));
            eprintln!(
                "{:<34} rms {:>8.2} dB  expected corr {:+.3} (sample {:+.3})  all {:+.3}  game {:+.3} discord {:+.3} wave {:+.3} mic {:+.3}  residual {:+.3} (sample {:+.3})",
                scenario.id,
                rms_db(&output),
                corr_expected,
                expected_sample_corr,
                corr_all,
                source_corr(1),
                source_corr(2),
                source_corr(3),
                source_corr(4),
                residual_corr,
                residual_sample_corr,
            );
        }
        write_preview_metrics(evidence, &rows)?;
        std::fs::write(evidence.join("preview-graphs.txt"), graph_lines.join("\n"))?;
        std::fs::write(
            evidence.join("preview-scenarios.txt"),
            format!(
                "file={}\nstart={}s\nlength=10s\naudio_streams={}\n",
                file.display(),
                start_secs,
                info.audio_tracks.len()
            ),
        )?;
        Ok(())
    }
}
