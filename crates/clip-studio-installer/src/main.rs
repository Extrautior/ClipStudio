#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clip_studio_installer::{cli, platform, setup};
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{PCWSTR, w};

    const PAYLOAD: &[u8] = include_bytes!(env!(
        "CLIP_STUDIO_INSTALLER_PAYLOAD",
        "Build ClipStudioSetup with scripts/Build-Release.ps1 to embed the app payload."
    ));

    fn show(message: &str) {
        let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                w!("NoiseToggle Clip Studio Setup"),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    let options = match cli::parse(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return std::process::ExitCode::from(cli::EXIT_INVALID_ARGUMENTS as u8);
        }
    };

    let _com = match platform::ComApartment::initialize(COINIT_APARTMENTTHREADED) {
        Ok(com) => com,
        Err(error) => {
            show(&error.to_string());
            return std::process::ExitCode::FAILURE;
        }
    };
    let paths = match setup::Paths::production() {
        Ok(paths) => paths,
        Err(error) => {
            show(&error.to_string());
            return std::process::ExitCode::FAILURE;
        }
    };

    let code = setup::run(PAYLOAD, &options, &paths, setup::package_version());
    std::process::ExitCode::from(code as u8)
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("NoiseToggle Clip Studio Setup requires Windows.");
    std::process::ExitCode::FAILURE
}
