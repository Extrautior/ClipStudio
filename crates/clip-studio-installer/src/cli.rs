//! Command-line parsing for `ClipStudioSetup`.

use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Options {
    pub silent: bool,
    pub update: bool,
    pub wait_pid: Option<u32>,
    pub relaunch: bool,
    pub import_legacy: Option<PathBuf>,
}

/// Exit code used for malformed command lines.
pub const EXIT_INVALID_ARGUMENTS: i32 = 2;

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--silent") => options.silent = true,
            Some("--update") => options.update = true,
            Some("--relaunch") => options.relaunch = true,
            Some("--wait-pid") => {
                let value = args
                    .next()
                    .ok_or_else(|| "Supply a process id after --wait-pid".to_owned())?;
                let text = value
                    .to_str()
                    .ok_or_else(|| "--wait-pid requires an ASCII process id".to_owned())?;
                options.wait_pid = Some(
                    text.parse()
                        .map_err(|_| format!("Invalid process id after --wait-pid: {text}"))?,
                );
            }
            Some("--import-legacy") => {
                let value = args
                    .next()
                    .ok_or_else(|| "Supply a directory after --import-legacy".to_owned())?;
                options.import_legacy = Some(PathBuf::from(value));
            }
            Some("--help") | Some("-h") | Some("/?") => {
                return Err(help_text());
            }
            Some(other) => return Err(format!("Unknown Clip Studio setup argument: {other}")),
            None => return Err("Setup arguments must be valid Unicode".to_owned()),
        }
    }
    Ok(options)
}

pub fn help_text() -> String {
    "NoiseToggle Clip Studio Setup\n\n\
     Usage: ClipStudioSetup [--silent] [--update] [--wait-pid <pid>] [--relaunch]\n\
     \x20                     [--import-legacy <dir>]\n\n\
     --silent               Install without prompting (unattended).\n\
     --update               Update only; an equal installed version is a no-op.\n\
     --wait-pid <pid>       Wait up to 60 s for the given process to exit first.\n\
     --relaunch             Start Clip Studio after a successful install.\n\
     --import-legacy <dir>  Import pinned media\\{ffmpeg,ffprobe,mpv}.exe from an\n\
     \x20                     older combined install without re-downloading them."
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_every_documented_mode() {
        let options = parse(args(&[
            "--silent",
            "--update",
            "--wait-pid",
            "42",
            "--relaunch",
            "--import-legacy",
            r"C:\NoiseToggle",
        ]))
        .unwrap();
        assert!(options.silent);
        assert!(options.update);
        assert_eq!(options.wait_pid, Some(42));
        assert!(options.relaunch);
        assert_eq!(
            options.import_legacy,
            Some(PathBuf::from(r"C:\NoiseToggle"))
        );
    }

    #[test]
    fn rejects_unknown_and_incomplete_arguments() {
        assert!(parse(args(&["--bogus"])).is_err());
        assert!(parse(args(&["--wait-pid"])).is_err());
        assert!(parse(args(&["--wait-pid", "not-a-pid"])).is_err());
        assert!(parse(args(&["--import-legacy"])).is_err());
        let help = parse(args(&["--help"])).unwrap_err();
        assert!(help.contains("Usage"));
    }
}
