#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod live_audio;
#[cfg(windows)]
mod live_effects;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod window_chrome;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    if std::env::args_os()
        .skip(1)
        .any(|argument| argument == "--version")
    {
        println!("NoiseToggle Clip Studio {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    if let Err(error) = run() {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        use windows::core::{PCWSTR, w};
        let message: Vec<u16> = format!("{error:#}").encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(message.as_ptr()),
                w!("NoiseToggle Clip Studio"),
                MB_OK | MB_ICONERROR,
            );
        }
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(windows)]
fn run() -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    use noisetoggle_clip_studio::media_install::MediaConfiguration;
    use std::path::PathBuf;

    let mut arguments = std::env::args_os().skip(1);
    let mut root = None;
    let mut media = None;
    let mut request = None;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--data-dir") => {
                root = Some(PathBuf::from(
                    arguments.next().context("Supply a data directory")?,
                ))
            }
            Some("--media-dir") => {
                media = Some(PathBuf::from(
                    arguments.next().context("Supply a media directory")?,
                ))
            }
            Some("--latest") => request = Some(native::LaunchRequest::OpenLatest),
            Some("--quick-share") => request = Some(native::LaunchRequest::ConfirmQuickShare),
            _ => bail!("Unknown Clip Studio launch argument"),
        }
    }

    let discover_common_folders = root.is_none();
    let root = root
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|value| PathBuf::from(value).join("NoiseToggle").join("ClipStudio"))
        })
        .context("Locate the Windows local application data directory")?;
    let instance = native::claim_instance(&root)?;
    let latest = instance.is_some() && request == Some(native::LaunchRequest::OpenLatest);
    if let Some(request) = request.filter(|_| !latest) {
        native::submit_launch_request(&root, request)?;
    }
    let Some(_instance) = instance else {
        return Ok(());
    };
    let media = match media {
        Some(directory) => MediaConfiguration::explicit(directory.canonicalize()?),
        None => MediaConfiguration::discover()?,
    };
    let rgba = image::load_from_memory(include_bytes!("../../../assets/noisetoggle-icon.png"))?
        .into_rgba8();
    let icon = eframe::egui::IconData {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1240.0, 800.0])
            .with_min_inner_size([860.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        native::TITLE,
        options,
        Box::new(move |context| {
            app::Studio::open(context, &root, media, latest, discover_common_folders)
                .map(|app| Box::new(app) as Box<dyn eframe::App>)
                .map_err(Into::into)
        }),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("NoiseToggle Clip Studio is a Windows application.");
    std::process::ExitCode::FAILURE
}
