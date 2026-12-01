//! Shared ASS serialization for mpv preview and FFmpeg export.
//!
//! mpv renders compact ASS event lines through `osd-overlay`, while FFmpeg's
//! libass-backed `subtitles` filter consumes a complete ASS document. Keeping
//! the event text, style overrides and escaping in one place makes the live
//! preview and rendered file use the same font metrics and glyph fallback.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, ensure};

use crate::project::{TextAlignment, TextOverlay};

const BACKGROUND_OUTLINE_WIDTH: f64 = 8.0;
type FontFamilyCache = BTreeMap<(String, bool, bool), String>;
static FONT_FAMILIES: OnceLock<Mutex<FontFamilyCache>> = OnceLock::new();

/// Resolves the installed face using the export fallback rules.
pub fn resolved_font_file(overlay: &TextOverlay) -> Result<PathBuf> {
    crate::fonts::resolve_font_file(&overlay.font_family, overlay.bold, overlay.italic)
}

/// Returns the family name recorded in the resolved face.
///
/// Asking libass for the resolved family, instead of an unavailable family from
/// a persisted project, keeps preview and export on the same fallback face.
pub fn resolved_font_family(overlay: &TextOverlay) -> Result<String> {
    let key = (overlay.font_family.clone(), overlay.bold, overlay.italic);
    let cache = FONT_FAMILIES.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(family) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(family);
    }
    let path = resolved_font_file(overlay)?;
    let data = fs::read(&path).with_context(|| format!("Read resolved font {}", path.display()))?;
    let face = ttf_parser::Face::parse(&data, 0)
        .with_context(|| format!("Parse resolved font {}", path.display()))?;
    let mut typographic = None;
    let mut legacy = None;
    for name in face.names() {
        let Some(value) = name.to_string() else {
            continue;
        };
        match name.name_id {
            16 if typographic.is_none() => typographic = Some(value),
            1 if legacy.is_none() => legacy = Some(value),
            _ => {}
        }
    }
    let family = typographic
        .or(legacy)
        .context("Resolved font has no family name")?;
    validate_field(&family)?;
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(key, family.clone());
    Ok(family)
}

/// Resolves the installed-font catalog and these overlays' font faces ahead of
/// time.
///
/// The registry/font-directory scan and the font file parse take hundreds of
/// milliseconds on a cold start. Doing that lazily inside the live preview
/// froze the UI the moment a text overlay first became visible during
/// playback, so the app warms it on a worker thread when it opens a project.
pub fn warm_fonts(overlays: &[TextOverlay]) {
    crate::fonts::warm_installed_catalog();
    for overlay in overlays {
        let _ = resolved_font_family(overlay);
    }
}

/// Produces mpv `osd-overlay` ASS events without timing or dialogue prefixes.
///
/// A background is emitted as a wider, background-colored outline beneath the
/// requested outline. mpv's compact `ass-events` path has no style section, so
/// it cannot provide an independent rectangular background box. This follows
/// the editor's documented behavior that the background expands the outline.
pub fn events(overlay: &TextOverlay, width: u32, height: u32) -> Result<Vec<String>> {
    let family = resolved_font_family(overlay)?;
    events_with_family(overlay, &family, width, height)
}

/// Serializes a complete ASS document for the pinned FFmpeg libass filter.
///
/// Empty overlays and overlays wholly beyond the rendered timeline are omitted.
/// An overlay crossing the timeline end is clipped at that boundary.
/// For CFR output, event boundaries are placed between adjacent output frames,
/// preserving the exact set of visible frames despite ASS centiseconds. For VFR
/// output, boundaries use the nearest centisecond and can shift by at most 5 ms.
pub fn script(
    overlays: &[TextOverlay],
    timeline_duration_ms: u64,
    width: u32,
    height: u32,
    cfr_fps: Option<f64>,
) -> Result<Option<String>> {
    ensure!(
        width > 0 && height > 0,
        "ASS canvas dimensions must be positive"
    );
    let mut events = Vec::new();
    let mut style_family = None;
    for overlay in overlays {
        ensure!(
            overlay.start_ms < overlay.end_ms,
            "text overlay {} has an empty or reversed time range",
            overlay.id
        );
        if overlay.text.is_empty() || overlay.start_ms >= timeline_duration_ms {
            continue;
        }
        let exact_end_ms = overlay.end_ms.min(timeline_duration_ms);
        if exact_end_ms <= overlay.start_ms {
            continue;
        }
        let Some((start_ms, end_ms)) = quantize_range(overlay.start_ms, exact_end_ms, cfr_fps)
        else {
            continue;
        };
        let family = resolved_font_family(overlay)?;
        let bodies = events_with_family(overlay, &family, width, height)?;
        style_family.get_or_insert(family);
        events.extend(bodies.into_iter().map(|body| {
            format!(
                "Dialogue: 0,{},{},NoiseToggle,,0,0,0,,{body}",
                format_time(start_ms),
                format_time(end_ms),
            )
        }));
    }
    let Some(style_family) = style_family else {
        return Ok(None);
    };
    Ok(Some(format!(
        "[Script Info]\n\
         ScriptType: v4.00+\n\
         PlayResX: {width}\n\
         PlayResY: {height}\n\
         WrapStyle: 2\n\
         ScaledBorderAndShadow: yes\n\
         \n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: NoiseToggle,{style_family},48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1\n\
         \n\
         [Events]\n\
         Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         {}\n",
        events.join("\n")
    )))
}

fn events_with_family(
    overlay: &TextOverlay,
    family: &str,
    width: u32,
    height: u32,
) -> Result<Vec<String>> {
    ensure!(
        width > 0 && height > 0,
        "ASS canvas dimensions must be positive"
    );
    validate_field(family)?;
    let x = (overlay.x * f64::from(width)).round() as i64;
    let y = (overlay.y * f64::from(height)).round() as i64;
    let anchor = match overlay.alignment {
        TextAlignment::Left => 4,
        TextAlignment::Center => 5,
        TextAlignment::Right => 6,
    };
    let shadow_x = (overlay.shadow_offset[0] * f64::from(width)).round() as i64;
    let shadow_y = (overlay.shadow_offset[1] * f64::from(height)).round() as i64;
    let bold = u8::from(overlay.bold);
    let italic = u8::from(overlay.italic);
    let base = format!(
        "\\an{anchor}\\pos({x},{y})\\fn{family}\\fs{}\\b{bold}\\i{italic}",
        overlay.font_size,
    );
    let mut events = Vec::with_capacity(2);
    if overlay.background_color[3] > 0 {
        let outline = overlay.outline_width.round().max(BACKGROUND_OUTLINE_WIDTH) as u32;
        let mut tags = format!("{base}\\bord{outline}\\shad0");
        tags.push_str(&color_channel(overlay.background_color, overlay.opacity, 1));
        tags.push_str(&color_channel(overlay.background_color, overlay.opacity, 3));
        events.push(format!("{{{tags}}}{}", escape_text(&overlay.text)));
    }

    let outline = if overlay.outline_width > 0.0 {
        overlay.outline_width.round().max(1.0) as u32
    } else {
        0
    };
    let mut tags = format!("{base}\\bord{outline}\\shad0");
    tags.push_str(&color_channel(overlay.color, overlay.opacity, 1));
    tags.push_str(&color_channel(overlay.outline_color, overlay.opacity, 3));
    tags.push_str(&color_channel(overlay.shadow_color, overlay.opacity, 4));
    if overlay.shadow_color[3] > 0 && overlay.shadow_offset != [0.0, 0.0] {
        tags.push_str(&format!("\\xshad{shadow_x}\\yshad{shadow_y}"));
    }
    events.push(format!("{{{tags}}}{}", escape_text(&overlay.text)));
    Ok(events)
}

fn validate_field(value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "ASS font family is empty");
    ensure!(
        !value.contains([',', '\r', '\n']),
        "ASS font family contains a field delimiter"
    );
    Ok(())
}

fn escape_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                escaped.push_str("\\N");
            }
            '\n' => escaped.push_str("\\N"),
            '\\' => escaped.push_str("\\\\"),
            '{' => escaped.push_str("\\{"),
            '}' => escaped.push_str("\\}"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn color_channel(rgba: [u8; 4], opacity: f64, channel: u8) -> String {
    let alpha = (f64::from(rgba[3]) * opacity).round().clamp(0.0, 255.0) as u8;
    format!(
        "\\{channel}c&H{:02X}{:02X}{:02X}&\\{channel}a&H{:02X}&",
        rgba[2],
        rgba[1],
        rgba[0],
        255_u8.saturating_sub(alpha),
    )
}

fn quantize_range(start_ms: u64, end_ms: u64, cfr_fps: Option<f64>) -> Option<(u64, u64)> {
    let Some(fps) = cfr_fps.filter(|fps| fps.is_finite() && *fps > 0.0) else {
        let start = round_milliseconds(start_ms);
        let end = round_milliseconds(end_ms).max(start.saturating_add(1));
        return Some((start, end));
    };
    let epsilon = 0.000_000_1;
    let first_frame = ((start_ms as f64 / 1_000.0 * fps) - epsilon)
        .ceil()
        .max(0.0) as u64;
    let last_frame = ((end_ms as f64 / 1_000.0 * fps) - epsilon).ceil().max(0.0) as u64;
    if last_frame <= first_frame {
        return None;
    }
    let start = if first_frame == 0 {
        0
    } else {
        (((first_frame as f64 - 0.5) / fps) * 1_000.0).round() as u64
    };
    let end = (((last_frame as f64 - 0.5) / fps) * 1_000.0).round() as u64;
    Some((start, end.max(start.saturating_add(1))))
}

fn round_milliseconds(milliseconds: u64) -> u64 {
    milliseconds.saturating_add(5) / 10 * 10
}

fn format_time(milliseconds: u64) -> String {
    let centiseconds = round_milliseconds(milliseconds) / 10;
    let hours = centiseconds / 360_000;
    let minutes = centiseconds / 6_000 % 60;
    let seconds = centiseconds / 100 % 60;
    let fraction = centiseconds % 100;
    format!("{hours}:{minutes:02}:{seconds:02}.{fraction:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay() -> TextOverlay {
        TextOverlay {
            id: 1,
            text: r"Hello {literal}\path
Next"
                .to_owned(),
            start_ms: 100,
            end_ms: 1_234,
            font_family: "Segoe UI".to_owned(),
            font_size: 48,
            x: 0.5,
            y: 0.5,
            background_color: [10, 20, 30, 255],
            outline_width: 2.0,
            ..TextOverlay::default()
        }
    }

    #[test]
    fn event_serialization_is_deterministic_and_escapes_user_text() -> Result<()> {
        let events = events_with_family(&overlay(), "Segoe UI", 1280, 720)?;
        assert_eq!(events.len(), 2);
        let event = &events[1];
        assert!(event.contains("\\an5\\pos(640,360)\\fnSegoe UI\\fs48\\b0\\i0\\bord2"));
        assert!(events[0].contains("\\bord8"));
        assert!(events[0].contains("\\3c&H1E140A&\\3a&H00&"));
        assert!(event.ends_with("Hello \\{literal\\}\\\\path\\NNext"));
        assert!(!event.contains('\n'));
        Ok(())
    }

    #[test]
    fn script_clips_events_and_preserves_half_open_boundaries() -> Result<()> {
        let script = script(&[overlay()], 1_000, 1280, 720, None)?.unwrap();
        assert!(script.contains("PlayResX: 1280\nPlayResY: 720"));
        assert!(script.contains("Dialogue: 0,0:00:00.10,0:00:01.00,NoiseToggle"));
        assert!(!script.contains("0:00:01.24"));
        assert_eq!(script.matches("Dialogue:").count(), 2);
        Ok(())
    }

    #[test]
    fn empty_and_out_of_timeline_overlays_do_not_create_documents() -> Result<()> {
        let mut outside = overlay();
        outside.start_ms = 2_000;
        outside.end_ms = 2_100;
        assert!(script(&[outside], 1_000, 1280, 720, None)?.is_none());
        let mut empty = overlay();
        empty.text.clear();
        assert!(script(&[empty], 1_000, 1280, 720, None)?.is_none());
        Ok(())
    }

    #[test]
    fn cfr_boundaries_keep_the_same_output_frame() -> Result<()> {
        let mut boundary = overlay();
        boundary.start_ms = 17;
        boundary.end_ms = 50;
        let document = script(&[boundary], 1_000, 1280, 720, Some(60.0))?.unwrap();
        assert!(document.contains("Dialogue: 0,0:00:00.03,0:00:00.04"));

        let mut same_frame = overlay();
        same_frame.start_ms = 1;
        same_frame.end_ms = 2;
        assert!(
            script(&[same_frame], 1_000, 1280, 720, Some(60.0))?.is_none(),
            "a range shorter than one output frame has no visible frame"
        );
        Ok(())
    }
}
