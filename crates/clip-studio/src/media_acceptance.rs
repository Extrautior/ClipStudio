use crate::export::{
    CancellationToken, CutAccuracy, CutMode, ExportMediaMode, ExportPreset, ExportSettings, export,
};
use crate::hardware::{Backend, Codec, Quality, SelectedEncoder, encoder_arguments};
use crate::library::{initial_audio_track_settings_from_sources, probe};
use crate::project::{AudioTrackSettings, BlurRegion, Project, TextAlignment, TextOverlay};
use anyhow::{Context, Result, ensure};
use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Media {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    fixtures: PathBuf,
}

impl Media {
    fn open() -> Result<Self> {
        let value = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .with_context(|| format!("Set {name} to the generated QA media path"))
        };
        Ok(Self {
            ffmpeg: value("NOISETOGGLE_FFMPEG")?,
            ffprobe: value("NOISETOGGLE_FFPROBE")?,
            fixtures: value("NOISETOGGLE_CLIP_STUDIO_FIXTURES")?,
        })
    }

    fn audio(&self, path: &Path, timestamp: &str) -> Result<Vec<f64>> {
        let output = Command::new(&self.ffmpeg)
            .args(["-v", "error", "-nostdin", "-ss", timestamp, "-i"])
            .arg(path)
            .args(["-t", "0.25", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"])
            .output()?;
        ensure!(
            output.status.success(),
            "Decode exported PCM: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| f64::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0)
            .collect())
    }

    fn frame(&self, path: &Path, timestamp: &str) -> Result<Vec<u8>> {
        let output = Command::new(&self.ffmpeg)
            .args(["-v", "error", "-nostdin", "-ss", timestamp, "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()?;
        ensure!(
            output.status.success() && !output.stdout.is_empty(),
            "Decode exported frame: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn encoder(&self, backend: Backend) -> SelectedEncoder {
        SelectedEncoder {
            ffmpeg: self.ffmpeg.clone(),
            encoder: backend.encoder_name(Codec::H264).to_owned(),
            backend,
            codec: Codec::H264,
            quality: Quality::Balanced,
            gpu: None,
            arguments: encoder_arguments(backend, Codec::H264, Quality::Balanced, None),
            hardware_verified: backend != Backend::Software,
            used_software_fallback: false,
            notice: None,
        }
    }
}

fn power_at(samples: &[f64], frequency: f64) -> f64 {
    let (cosine, sine) =
        samples
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(cosine, sine), (index, sample)| {
                let phase = TAU * frequency * index as f64 / 48000.0;
                (cosine + sample * phase.cos(), sine + sample * phase.sin())
            });
    cosine.hypot(sine) / samples.len() as f64
}

fn added_magenta_pixels(control: &[u8], rendered: &[u8]) -> usize {
    const WIDTH: usize = 1280;
    assert_eq!(control.len(), rendered.len());
    control
        .as_chunks::<3>()
        .0
        .iter()
        .zip(rendered.as_chunks::<3>().0.iter())
        .enumerate()
        .filter(|(index, (before, after))| {
            let x = index % WIDTH;
            let y = index / WIDTH;
            if x >= 560 || !(65..280).contains(&y) {
                return false;
            }
            let present = after[0] > 180 && after[1] < 90 && after[2] > 150;
            let absent = before[0] <= 150 || before[1] >= 125 || before[2] <= 120;
            present && absent
        })
        .count()
}

#[test]
#[ignore = "requires the generated FFmpeg fixtures and their pinned media tools"]
fn edited_render_preserves_sources_and_matches_timeline_audio_and_title() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let dual = media.fixtures.join("dual_audio_720p.mkv");
    let portrait = media.fixtures.join("portrait_h264_aac.mp4");
    let dual_original = std::fs::read(&dual)?;
    let portrait_original = std::fs::read(&portrait)?;
    let dual_info = probe(&media.ffprobe, &dual)?;
    let portrait_info = probe(&media.ffprobe, &portrait)?;

    let mut project = Project::new(dual.clone(), dual_info.duration_ms);
    project.edit_segment(0, |segment| {
        segment.start_ms = 250;
        segment.end_ms = 2_250;
        Ok(())
    })?;
    project.split_at_timeline_ms(1_000)?;
    project.split_at_timeline_ms(1_500)?;
    project.delete_segment(1)?;
    let append = project.append_segment(portrait.clone(), portrait_info.duration_ms)?;
    project.edit_segment(append, |segment| {
        segment.start_ms = 250;
        segment.end_ms = 750;
        Ok(())
    })?;
    project.set_audio_tracks(
        0,
        vec![
            AudioTrackSettings {
                track_id: 0,
                ..Default::default()
            },
            AudioTrackSettings {
                track_id: 1,
                gain: 0.5,
                ..Default::default()
            },
        ],
    )?;
    project.set_audio_tracks(
        1,
        vec![
            AudioTrackSettings::default(),
            AudioTrackSettings {
                track_id: 1,
                muted: true,
                ..Default::default()
            },
        ],
    )?;
    assert_eq!(project.duration_ms(), 2_000);

    let mut settings = ExportSettings {
        destination: temp.path().join("control.mp4"),
        preset: ExportPreset::P720p30,
        encoder: Some(media.encoder(Backend::Software)),
        cut_mode: CutMode::Reencode,
        ..Default::default()
    };
    let cancel = CancellationToken::default();
    let control = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &cancel,
        |_| {},
    )?;
    let mut overlay = TextOverlay::new("QA", 200, 900);
    overlay.font_size = 176;
    overlay.x = 0.1;
    overlay.y = 0.23;
    overlay.alignment = TextAlignment::Left;
    overlay.color = [255, 32, 225, 255];
    project.add_text_overlay(overlay)?;
    let mut caption = TextOverlay::new("Finale – 50%\nמרוץ", 200, 900);
    caption.y = 0.85;
    project.add_text_overlay(caption)?;
    project.add_blur_region(BlurRegion {
        start_ms: 200,
        end_ms: 900,
        x: 0.28,
        y: 0.44,
        width: 0.12,
        height: 0.30,
        strength: 32.0,
        ..Default::default()
    })?;
    settings.destination = temp.path().join("edited.mp4");
    let edited = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &cancel,
        |_| {},
    )?;

    assert_eq!(edited.media_mode, ExportMediaMode::Reencoded);
    assert_eq!(edited.accuracy, CutAccuracy::FrameAccurate);
    assert_eq!(
        (edited.validation.width, edited.validation.height),
        (1280, 720)
    );
    assert!((edited.validation.fps - 30.0).abs() < 0.02);
    assert!(edited.validation.duration_ms.abs_diff(2_000) <= 70);
    assert_eq!(edited.validation.audio_streams, 1);
    assert!(edited.validation.decoded_cleanly);
    assert_eq!(dual_original, std::fs::read(dual)?);
    assert_eq!(portrait_original, std::fs::read(portrait)?);

    let control_during = media.frame(&control.output_path, "0.500")?;
    let edited_during = media.frame(&edited.output_path, "0.500")?;
    let control_after = media.frame(&control.output_path, "1.300")?;
    let edited_after = media.frame(&edited.output_path, "1.300")?;
    let during = added_magenta_pixels(&control_during, &edited_during);
    let after = added_magenta_pixels(&control_after, &edited_after);
    assert!(
        during > 150,
        "Expected title-colored pixels near the requested position: {during}"
    );
    assert!(
        during > after.saturating_mul(4),
        "Expected title pixels to disappear before the later frame: {during}/{after}"
    );

    let changed_blur_pixels = |control: &[u8], rendered: &[u8]| {
        (340..500)
            .flat_map(|y| (400..451).map(move |x| (y * 1280 + x) * 3))
            .filter(|&offset| {
                (0..3).any(|channel| {
                    control[offset + channel].abs_diff(rendered[offset + channel]) > 20
                })
            })
            .count()
    };
    let blur_during = changed_blur_pixels(&control_during, &edited_during);
    let blur_after = changed_blur_pixels(&control_after, &edited_after);
    assert!(
        blur_during > 400 && blur_during > blur_after.saturating_mul(4),
        "Expected timed blur in the designated region: {blur_during}/{blur_after}"
    );

    let audio = media.audio(&edited.output_path, "0.150")?;
    assert!(audio.len() >= 11_500);
    let game = power_at(&audio, 220.0);
    let microphone = power_at(&audio, 880.0);
    assert!(game > 0.005 && microphone > 0.002);
    assert!((0.25..0.75).contains(&(microphone / game)));
    assert!(audio.iter().all(|sample| sample.abs() < 0.999));
    let section = media.audio(&edited.output_path, "1.100")?;
    let section_game = power_at(&section, 220.0);
    let section_microphone = power_at(&section, 880.0);
    assert!(section_game > 0.005 && section_microphone < section_game * 0.05);
    eprintln!(
        "720p30, {} ms, title pixels {during}/{after}, blur pixels {blur_during}/{blur_after}, audio ratios {:.3}/{:.3}",
        edited.validation.duration_ms,
        microphone / game,
        section_microphone / section_game
    );
    Ok(())
}

#[test]
#[ignore = "requires the dual-audio FFmpeg fixture and its pinned media tools"]
fn new_import_exports_only_the_disposition_default_source() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("dual_audio_720p.mkv");
    let original = std::fs::read(&source)?;
    let info = probe(&media.ffprobe, &source)?;
    assert_eq!(info.audio_tracks.len(), 2);

    let settings = initial_audio_track_settings_from_sources(&info.audio_tracks);
    assert_eq!(
        settings
            .iter()
            .map(|track| track.enabled)
            .collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(settings[0].name, "Game");
    assert_eq!(settings[1].name, "Microphone");

    let mut project = Project::new(source.clone(), info.duration_ms);
    project.set_audio_tracks(0, settings)?;
    let export_settings = ExportSettings {
        destination: temp.path().join("default-source.mp4"),
        preset: ExportPreset::P720p30,
        encoder: Some(media.encoder(Backend::Software)),
        cut_mode: CutMode::Reencode,
        ..Default::default()
    };
    let outcome = export(
        &project,
        &export_settings,
        &media.ffmpeg,
        &media.ffprobe,
        &CancellationToken::default(),
        |_| {},
    )?;

    assert_eq!(outcome.validation.audio_streams, 1);
    assert_eq!(original, std::fs::read(source)?);
    let samples = media.audio(&outcome.output_path, "0.150")?;
    let game = power_at(&samples, 220.0);
    let microphone = power_at(&samples, 880.0);
    assert!(game > 0.005);
    assert!(microphone < game * 0.05);
    assert!(samples.iter().all(|sample| sample.abs() < 0.999));
    Ok(())
}

#[test]
#[ignore = "requires generated fixtures and pinned media tools"]
fn rotated_original_crop_exports_the_upright_retained_region() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("portrait_rotated_coded_landscape.mp4");
    let info = probe(&media.ffprobe, &source)?;
    assert_eq!((info.width, info.height), (1920, 1080));
    assert_eq!((info.display_width, info.display_height), (1080, 1920));

    let mut project = Project::new(source, info.duration_ms);
    project.edit_segment(0, |segment| {
        segment.end_ms = 1_000;
        segment.transform.crop.bottom = 0.5;
        Ok(())
    })?;
    let settings = ExportSettings {
        destination: temp.path().join("upright-crop.mp4"),
        preset: ExportPreset::Original,
        encoder: Some(media.encoder(Backend::Software)),
        cut_mode: CutMode::Reencode,
        ..Default::default()
    };
    let result = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &CancellationToken::default(),
        |_| {},
    )?;
    let output = probe(&media.ffprobe, &result.output_path)?;
    assert_eq!((output.width, output.height), (1080, 1920));
    assert_eq!(output.rotation_degrees, 0);
    let frame = media.frame(&result.output_path, "0.300")?;
    let width = output.width as usize * 3;
    let row = |y: usize| &frame[y * width..(y + 1) * width];
    assert!(row(150).iter().all(|&channel| channel < 16));
    assert!(row(960).iter().filter(|&&channel| channel > 32).count() > width / 5);
    assert!(row(1_750).iter().all(|&channel| channel < 16));
    Ok(())
}

#[test]
#[ignore = "requires generated fixtures and pinned media tools"]
fn original_path_and_cancel_do_not_write_outputs() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("landscape_h264_aac.mp4");
    let info = probe(&media.ffprobe, &source)?;
    let mut project = Project::new(source.clone(), info.duration_ms);
    project.set_audio_tracks(
        0,
        info.audio_tracks
            .iter()
            .map(|track| AudioTrackSettings {
                track_id: track.index,
                name: track.name.clone(),
                ..Default::default()
            })
            .collect(),
    )?;
    let mut settings = ExportSettings {
        destination: temp.path().join("should-not-exist.mp4"),
        ..Default::default()
    };
    let cancel = CancellationToken::default();
    let original = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &cancel,
        |_| {},
    )?;
    assert_eq!(original.media_mode, ExportMediaMode::Original);
    assert_eq!(original.output_path.canonicalize()?, source.canonicalize()?);
    assert!(!settings.destination.exists());

    let local_copy = ExportSettings {
        destination: temp.path().join("local.mp4"),
        require_output_file: true,
        ..settings.clone()
    };
    let written = export(
        &project,
        &local_copy,
        &media.ffmpeg,
        &media.ffprobe,
        &cancel,
        |_| {},
    )?;
    assert_eq!(written.output_path, local_copy.destination);
    assert_eq!(written.media_mode, ExportMediaMode::KeyframeStreamCopy);
    assert!(written.output_path.is_file());

    let mkv = media.fixtures.join("dual_audio_720p.mkv");
    let mkv_info = probe(&media.ffprobe, &mkv)?;
    let mkv_export = ExportSettings {
        destination: temp.path().join("remux.mp4"),
        ..settings.clone()
    };
    let remux = export(
        &Project::new(mkv, mkv_info.duration_ms),
        &mkv_export,
        &media.ffmpeg,
        &media.ffprobe,
        &cancel,
        |_| {},
    )?;
    assert_eq!(remux.output_path, mkv_export.destination);
    assert!(remux.output_path.is_file());

    cancel.cancel();
    settings.cut_mode = CutMode::Reencode;
    assert!(
        export(
            &project,
            &settings,
            &media.ffmpeg,
            &media.ffprobe,
            &cancel,
            |_| {}
        )
        .is_err()
    );
    assert!(!settings.destination.exists());

    let untouched = std::fs::read(&source)?;
    settings.destination = source.clone();
    assert!(
        export(
            &project,
            &settings,
            &media.ffmpeg,
            &media.ffprobe,
            &CancellationToken::default(),
            |_| {}
        )
        .is_err()
    );
    assert_eq!(untouched, std::fs::read(source)?);
    Ok(())
}

#[test]
#[ignore = "requires NVENC-capable NVIDIA hardware plus generated fixtures"]
fn nvenc_encodes_high_bitrate_1440p60_after_an_exact_cut() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("high_bitrate_1440p60_h264.mp4");
    let info = probe(&media.ffprobe, &source)?;
    let mut project = Project::new(source, info.duration_ms);
    project.edit_segment(0, |segment| {
        segment.start_ms = 350;
        segment.end_ms = 1_550;
        Ok(())
    })?;
    let settings = ExportSettings {
        destination: temp.path().join("nvenc.mp4"),
        preset: ExportPreset::P1440p60,
        encoder: Some(media.encoder(Backend::Nvenc)),
        cut_mode: CutMode::Reencode,
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let output = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &CancellationToken::default(),
        |_| {},
    )?;
    assert_eq!(output.encoder.as_deref(), Some("h264_nvenc"));
    assert!(output.hardware_encoder && !output.used_software_fallback);
    assert_eq!(
        (output.validation.width, output.validation.height),
        (2560, 1440)
    );
    assert!((output.validation.fps - 60.0).abs() < 0.02);
    assert!(output.validation.duration_ms.abs_diff(1_200) <= 40);
    eprintln!(
        "NVENC 1440p60, {} ms output, {:.3} s export and validation",
        output.validation.duration_ms,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[test]
#[ignore = "requires the generated HDR10 fixture and the pinned media tools"]
fn hdr_to_sdr_export_is_explicitly_tagged_as_bt709() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("hdr10_hevc_10bit.mp4");
    let input = probe(&media.ffprobe, &source)?;
    assert!(input.hdr);
    assert_eq!(input.color.transfer.as_deref(), Some("smpte2084"));
    let mut project = Project::new(source, input.duration_ms);
    project.edit_segment(0, |segment| {
        segment.end_ms = 1_000;
        Ok(())
    })?;
    let settings = ExportSettings {
        destination: temp.path().join("browser-sdr.mp4"),
        encoder: Some(media.encoder(Backend::Software)),
        cut_mode: CutMode::Reencode,
        hdr: crate::export::HdrMode::ToneMapSdr,
        ..Default::default()
    };
    let outcome = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &CancellationToken::default(),
        |_| {},
    )?;
    let output = probe(&media.ffprobe, &outcome.output_path)?;
    assert!(!output.hdr);
    assert_eq!(output.color.transfer.as_deref(), Some("bt709"));
    assert_eq!(output.color.primaries.as_deref(), Some("bt709"));
    assert_eq!(output.color.space.as_deref(), Some("bt709"));
    Ok(())
}

#[test]
#[ignore = "requires generated fixtures and pinned media tools"]
fn aligned_cut_copies_packets_with_keyframe_accuracy_disclosed() -> Result<()> {
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let source = media.fixtures.join("high_bitrate_1440p60_h264.mp4");
    let source_info = probe(&media.ffprobe, &source)?;
    let mut project = Project::new(source, source_info.duration_ms);
    project.edit_segment(0, |segment| {
        segment.end_ms = 2_000;
        Ok(())
    })?;
    let settings = ExportSettings {
        destination: temp.path().join("keyframe.mp4"),
        cut_mode: CutMode::KeyframeCopy,
        ..Default::default()
    };
    let output = export(
        &project,
        &settings,
        &media.ffmpeg,
        &media.ffprobe,
        &CancellationToken::default(),
        |_| {},
    )?;
    assert_eq!(output.media_mode, ExportMediaMode::KeyframeStreamCopy);
    assert_eq!(output.accuracy, CutAccuracy::Keyframe);
    assert!(output.encoder.is_none());
    assert_eq!(
        (output.validation.width, output.validation.height),
        (2560, 1440)
    );
    assert!(output.validation.duration_ms.abs_diff(2_000) <= 40);
    Ok(())
}

#[test]
#[ignore = "benchmarks 1,000 generated recordings with actual FFprobe"]
fn catalog_indexes_and_paginates_a_large_disposable_library() -> Result<()> {
    use crate::library::{Catalog, CatalogOptions, LibraryQuery, RecordingSort};
    use std::time::{Duration, Instant};

    const RECORDINGS: usize = 1_000;
    let media = Media::open()?;
    let temp = tempfile::tempdir()?;
    let recordings = temp.path().join("recordings");
    std::fs::create_dir(&recordings)?;
    let fixture = temp.path().join("fixture.mp4");
    let generated = Command::new(&media.ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=64x64:r=30",
            "-t",
            "0.25",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&fixture)
        .output()?;
    ensure!(
        generated.status.success(),
        "Generate tiny recording: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    for index in 0..RECORDINGS {
        std::fs::copy(&fixture, recordings.join(format!("fixture-{index:04}.mp4")))?;
    }
    // Keep the actual configured quiet period, but let all file writes settle together.
    std::thread::sleep(Duration::from_secs(2));
    let mut options = CatalogOptions::new(&media.ffprobe);
    options.include_common_folders = false;
    options.watch = false;
    let catalog = Catalog::open(temp.path().join("benchmark.sqlite3"), options)?;
    let started = Instant::now();
    catalog.add_folder(&recordings)?;
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let status = catalog.status()?;
        if !status.busy && status.indexed == RECORDINGS {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out with {} indexed, {} errors, {} total: {:?}",
            status.indexed,
            status.errors,
            status.total,
            status.last_error,
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let scan = started.elapsed();
    let query = LibraryQuery {
        sort: RecordingSort::Filename,
        descending: false,
        ..Default::default()
    };
    let page_started = Instant::now();
    let first = catalog.page(query.clone().page(0, 100))?;
    let tenth = catalog.page(query.page(900, 100))?;
    let lookup = page_started.elapsed();
    assert_eq!(first.total, RECORDINGS);
    assert_eq!(tenth.total, RECORDINGS);
    assert!(first.has_more() && !tenth.has_more());
    assert!(first.items[0].path.ends_with("fixture-0000.mp4"));
    assert!(tenth.items[99].path.ends_with("fixture-0999.mp4"));
    eprintln!(
        "Indexed {RECORDINGS} generated recordings in {scan:.2?}; fetched pages 1 and 10 in {lookup:.2?}"
    );
    Ok(())
}
