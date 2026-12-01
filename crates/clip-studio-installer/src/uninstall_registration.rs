//! Apps & Features and App Paths registration for NoiseToggle Clip Studio.
//!
//! The uninstall command stops only the exact installed executable, removes
//! only the Clip Studio installation directory, its shortcut, its uninstall key
//! and its App Paths key. It never references NoiseToggle's files, keys or the
//! `%LOCALAPPDATA%\NoiseToggle\ClipStudio` user-data directory.

use std::path::Path;

use windows::core::Result;

use crate::registry;

pub const DISPLAY_NAME: &str = "NoiseToggle Clip Studio";
pub const PUBLISHER: &str = "Extrautior";
pub const APP_EXE: &str = "NoiseToggleClipStudio.exe";
pub const URL_INFO_ABOUT: &str = "https://github.com/Extrautior/ClipStudio";

pub const UNINSTALL_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\NoiseToggleClipStudio";
pub const APP_PATHS_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\App Paths\NoiseToggleClipStudio.exe";

pub const UNINSTALL_VALUE_NAMES: [&str; 11] = [
    "DisplayName",
    "DisplayVersion",
    "Publisher",
    "InstallLocation",
    "DisplayIcon",
    "UninstallString",
    "QuietUninstallString",
    "EstimatedSize",
    "URLInfoAbout",
    "NoModify",
    "NoRepair",
];
pub const APP_PATHS_VALUE_NAMES: [&str; 2] = ["", "Path"];

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(ALPHABET[(first >> 2) as usize] as char);
        encoded.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            encoded.push('=');
        }
        if chunk.len() > 2 {
            encoded.push(ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
    }
    encoded
}

/// Encode a path as UTF-16LE base64 so the generated command stays ASCII while
/// PowerShell 5.1 receives the exact Unicode path via `-LiteralPath`.
pub fn powershell_string(value: &str) -> String {
    let bytes: Vec<u8> = value
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64_encode(&bytes)
}

/// Build the uninstall PowerShell command. `quiet` adds `-WindowStyle Hidden`
/// for `QuietUninstallString`.
pub fn uninstall_command(
    install_dir: &str,
    shortcut: &str,
    uninstall_key: &str,
    app_paths_key: &str,
    quiet: bool,
) -> String {
    let window_style = if quiet { " -WindowStyle Hidden" } else { "" };
    format!(
        "powershell.exe -NoProfile -NonInteractive{window_style} -ExecutionPolicy Bypass -Command \"$ErrorActionPreference = 'Stop'; \
         $d = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{dir}')); \
         $s = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{shortcut}')); \
         $r = 'HKCU:\\' + [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{uninstall}')); \
         $ap = 'HKCU:\\' + [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{app_paths}')); \
         $target = [IO.Path]::GetFullPath([IO.Path]::Combine($d, 'NoiseToggleClipStudio.exe')); \
         Get-CimInstance Win32_Process -Filter 'Name=''NoiseToggleClipStudio.exe''' | ForEach-Object {{ \
           if ($_.ExecutablePath) {{ \
             $actual = [IO.Path]::GetFullPath([string]$_.ExecutablePath); \
             if ([string]::Equals($target, $actual, [StringComparison]::OrdinalIgnoreCase)) {{ \
               Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue \
             }} \
           }} \
         }}; \
         Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath $s -Force -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath $r -Recurse -Force -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath $ap -Recurse -Force -ErrorAction SilentlyContinue\"",
        dir = powershell_string(install_dir),
        shortcut = powershell_string(shortcut),
        uninstall = powershell_string(uninstall_key),
        app_paths = powershell_string(app_paths_key),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn write_uninstall_entry(
    uninstall_key: &str,
    app_paths_key: &str,
    install_dir: &Path,
    shortcut: &Path,
    version: &str,
    estimated_size_kib: u32,
) -> Result<()> {
    let install_dir_text = install_dir.display().to_string();
    let exe_path = install_dir.join(APP_EXE).display().to_string();
    let shortcut_text = shortcut.to_string_lossy();
    let uninstall = uninstall_command(
        &install_dir_text,
        &shortcut_text,
        uninstall_key,
        app_paths_key,
        false,
    );
    let quiet = uninstall_command(
        &install_dir_text,
        &shortcut_text,
        uninstall_key,
        app_paths_key,
        true,
    );

    registry::write_string(uninstall_key, "DisplayName", DISPLAY_NAME)?;
    registry::write_string(uninstall_key, "DisplayVersion", version)?;
    registry::write_string(uninstall_key, "Publisher", PUBLISHER)?;
    registry::write_string(uninstall_key, "InstallLocation", &install_dir_text)?;
    registry::write_string(uninstall_key, "DisplayIcon", &exe_path)?;
    registry::write_string(uninstall_key, "UninstallString", &uninstall)?;
    registry::write_string(uninstall_key, "QuietUninstallString", &quiet)?;
    registry::write_dword(uninstall_key, "EstimatedSize", estimated_size_kib)?;
    registry::write_string(uninstall_key, "URLInfoAbout", URL_INFO_ABOUT)?;
    registry::write_dword(uninstall_key, "NoModify", 1)?;
    registry::write_dword(uninstall_key, "NoRepair", 1)?;

    registry::write_string(app_paths_key, "", &exe_path)?;
    registry::write_string(app_paths_key, "Path", &install_dir_text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_base64(value: &str) -> Vec<u8> {
        fn digit(byte: u8) -> u8 {
            match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("invalid base64 digit"),
            }
        }
        let bytes = value.as_bytes();
        assert_eq!(bytes.len() % 4, 0);
        let mut decoded = Vec::with_capacity(bytes.len() / 4 * 3);
        for chunk in bytes.as_chunks::<4>().0 {
            decoded.push((digit(chunk[0]) << 2) | (digit(chunk[1]) >> 4));
            if chunk[2] != b'=' {
                decoded.push((digit(chunk[1]) << 4) | (digit(chunk[2]) >> 2));
            }
            if chunk[3] != b'=' {
                decoded.push((digit(chunk[2]) << 6) | digit(chunk[3]));
            }
        }
        decoded
    }

    fn decode_powershell_string(value: &str) -> String {
        let bytes = decode_base64(value);
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units).expect("decoded PowerShell path is UTF-16")
    }

    #[test]
    fn uninstall_command_targets_only_clip_studio() {
        let install_dir = r"C:\Users\O'Brien\AppData\Local\Programs\NoiseToggle Clip Studio";
        let shortcut = r"C:\Users\O’Brien\Programs\NoiseToggle Clip Studio.lnk";
        let command = uninstall_command(
            install_dir,
            shortcut,
            UNINSTALL_SUBKEY,
            APP_PATHS_SUBKEY,
            true,
        );

        assert!(command.contains("Get-CimInstance Win32_Process"));
        assert!(command.contains("'Name=''NoiseToggleClipStudio.exe'''"));
        assert!(command.contains("Stop-Process -Id $_.ProcessId"));
        assert!(!command.contains("Stop-Process -Name"));
        assert!(command.contains("-WindowStyle Hidden"));
        assert!(command.contains("Remove-Item -LiteralPath $d -Recurse -Force"));
        assert!(command.contains("Remove-Item -LiteralPath $s"));
        assert!(command.contains("Remove-Item -LiteralPath $r"));
        assert!(command.contains("Remove-Item -LiteralPath $ap"));
        assert!(
            command.contains(r"$r = 'HKCU:\' + "),
            "the uninstall key must be removed through the registry provider"
        );
        assert!(
            command.contains(r"$ap = 'HKCU:\' + "),
            "the App Paths key must be removed through the registry provider"
        );
        // Never touch NoiseToggle's executable, keys or the ClipStudio data dir.
        assert!(!command.contains("NoiseToggle.exe"));
        assert!(!command.contains("Uninstall\\\\NoiseToggle'"));
        assert!(!command.contains("ClipStudio'"));

        let encoded = command
            .split("FromBase64String('")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .expect("install directory is base64 encoded");
        assert_eq!(decode_powershell_string(encoded), install_dir);
        assert_eq!(powershell_string(install_dir), encoded);
    }

    #[test]
    fn non_quiet_command_has_no_hidden_window_style() {
        let command = uninstall_command("/d", "/s", "/r", "/ap", false);
        assert!(!command.contains("-WindowStyle Hidden"));
    }

    #[cfg(windows)]
    #[test]
    fn generated_uninstall_script_parses_with_windows_powershell() {
        use std::process::Command;

        let command = uninstall_command(
            r"C:\Users\O'Brien\AppData\Local\Programs\NoiseToggle Clip Studio",
            r"C:\Users\O’Brien\Programs\NoiseToggle Clip Studio.lnk",
            UNINSTALL_SUBKEY,
            APP_PATHS_SUBKEY,
            true,
        );
        let script = command
            .split_once("-Command \"")
            .and_then(|(_, rest)| rest.strip_suffix('"'))
            .expect("generated command has one PowerShell script argument");
        let encoded_script = powershell_string(script);
        let parser = format!(
            "$source = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{encoded_script}')); $tokens = $null; $errors = $null; [System.Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$errors) | Out-Null; if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ [Console]::Error.WriteLine($_.Message) }}; exit 1 }}"
        );
        let status = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &parser,
            ])
            .status()
            .expect("run Windows PowerShell parser");
        assert!(status.success(), "generated uninstall script must parse");
    }
}
