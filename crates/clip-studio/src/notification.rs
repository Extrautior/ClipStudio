#![cfg(windows)]

//! Lightweight Windows shell notifications for the Clip Studio window.
//!
//! The adapter owns one notification-area icon for the lifetime of the caller.
//! It uses the executable's embedded icon and reports Shell failures directly;
//! it does not require a shortcut, registry entry, or packaged toast identity.

use core::mem::size_of;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_NOSOUND, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{HICON, IsWindow, LoadIconW};
use windows::core::{BOOL, PCWSTR};

const NOTIFICATION_ID: u32 = 0x4E54_4353; // "NTCS"
const ICON_RESOURCE_ID: usize = 1;
const TITLE_LIMIT: usize = 63;
const BODY_LIMIT: usize = 250;
const BALLOON_TIMEOUT_MS: u32 = 5_000;

/// A user-facing Clip Studio event suitable for a shell notification.
///
/// Keeping this independent of egui lets the application controller decide
/// when an event is newsworthy while the GUI supplies only the window handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellNotification<'a> {
    ShareCompleted {
        title: &'a str,
        url: Option<&'a str>,
    },
    RecordingDiscovered {
        title: &'a str,
    },
}

impl ShellNotification<'_> {
    fn payload(self) -> (&'static str, String) {
        match self {
            Self::ShareCompleted { title, url } => {
                let title = visible_text(title, "recording");
                let mut body = format!("Share complete: {title}");
                if let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) {
                    body.push('\n');
                    body.push_str(url);
                }
                ("Share completed", body)
            }
            Self::RecordingDiscovered { title } => (
                "New recording",
                format!("Discovered: {}", visible_text(title, "recording")),
            ),
        }
    }
}

fn visible_text<'a>(text: &'a str, fallback: &'a str) -> &'a str {
    let text = text.trim();
    if text.is_empty() { fallback } else { text }
}

fn truncate_utf16(text: &str, limit: usize) -> Vec<u16> {
    let mut units: Vec<u16> = text.encode_utf16().take(limit).collect();
    if text.encode_utf16().count() > limit {
        units.extend("...".encode_utf16());
    }
    units
}

fn copy_text(destination: &mut [u16], text: &str, limit: usize) {
    let units = truncate_utf16(text, limit);
    let count = units.len().min(destination.len().saturating_sub(1));
    destination[..count].copy_from_slice(&units[..count]);
}

fn check(result: BOOL) -> windows::core::Result<()> {
    if result.as_bool() {
        Ok(())
    } else {
        Err(windows::core::Error::from_win32())
    }
}

/// Owns the shell notification icon associated with an existing app window.
///
/// Construct it on the window's GUI thread, keep the HWND alive for the
/// adapter's lifetime, and retain the adapter for as long as notifications are
/// wanted. Dropping it removes the notification-area icon.
pub struct ShellNotifier {
    hwnd: HWND,
    icon: HICON,
    present: bool,
}

impl ShellNotifier {
    /// Registers a notification-area icon using the branded icon embedded in
    /// `NoiseToggleClipStudio.exe`.
    pub fn new(hwnd: HWND) -> windows::core::Result<Self> {
        let module = unsafe { GetModuleHandleW(None)? };
        let icon =
            unsafe { LoadIconW(Some(module.into()), PCWSTR(ICON_RESOURCE_ID as *const u16))? };
        let mut notifier = Self {
            hwnd,
            icon,
            present: false,
        };
        notifier.add()?;
        Ok(notifier)
    }

    /// Displays one balloon notification. Shell rejection is returned as a
    /// `windows::core::Error` so the controller can decide how to surface it.
    pub fn notify(&mut self, notification: ShellNotification<'_>) -> windows::core::Result<()> {
        let (title, body) = notification.payload();
        let mut data = self.base();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_USER | NIIF_NOSOUND;
        data.Anonymous.uTimeout = BALLOON_TIMEOUT_MS;
        data.hBalloonIcon = self.icon;
        copy_text(&mut data.szInfoTitle, title, TITLE_LIMIT);
        copy_text(&mut data.szInfo, &body, BODY_LIMIT);
        check(unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) })
    }

    /// Removes the notification-area icon. Repeated calls succeed without
    /// submitting another delete request.
    pub fn remove(&mut self) -> windows::core::Result<()> {
        if !self.present {
            return Ok(());
        }
        if !unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            self.present = false;
            return Ok(());
        }

        let data = self.base();
        check(unsafe { Shell_NotifyIconW(NIM_DELETE, &data) })?;
        self.present = false;
        Ok(())
    }

    fn add(&mut self) -> windows::core::Result<()> {
        let mut data = self.base();
        data.uFlags = NIF_ICON | NIF_TIP;
        data.hIcon = self.icon;
        copy_text(&mut data.szTip, "NoiseToggle Clip Studio", 127);
        check(unsafe { Shell_NotifyIconW(NIM_ADD, &data) })?;
        self.present = true;
        Ok(())
    }

    fn base(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: NOTIFICATION_ID,
            ..Default::default()
        }
    }
}

impl Drop for ShellNotifier {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_are_specific_and_trim_blank_titles() {
        assert_eq!(
            ShellNotification::ShareCompleted {
                title: " Boss fight ",
                url: Some("https://example.test/share/1"),
            }
            .payload(),
            (
                "Share completed",
                "Share complete: Boss fight\nhttps://example.test/share/1".to_owned(),
            )
        );
        assert_eq!(
            ShellNotification::ShareCompleted {
                title: "  ",
                url: Some("  "),
            }
            .payload(),
            ("Share completed", "Share complete: recording".to_owned())
        );
        assert_eq!(
            ShellNotification::RecordingDiscovered {
                title: " New clip "
            }
            .payload(),
            ("New recording", "Discovered: New clip".to_owned())
        );
    }

    #[test]
    fn shell_fields_are_bounded_and_null_terminated() {
        let mut field = [0u16; 64];
        copy_text(&mut field, &"x".repeat(100), TITLE_LIMIT);
        assert_eq!(field[62], 'x' as u16);
        assert_eq!(field[63], 0);
    }

    #[test]
    fn body_truncation_keeps_ellipsis_inside_the_shell_buffer() {
        let units = truncate_utf16(&"b".repeat(251), BODY_LIMIT);
        assert_eq!(units.len(), BODY_LIMIT + 3);
        assert_eq!(&units[BODY_LIMIT..], &['.' as u16; 3]);
        assert!(units.len() < 256);
    }
}
