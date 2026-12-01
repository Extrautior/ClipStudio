use anyhow::{Context, Result, bail};
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, DeleteObject, RGN_DIFF, RGN_ERROR, SetWindowRgn,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DestroyWindow, FindWindowW, GetClientRect,
    GetWindowThreadProcessId, HWND_TOP, SW_HIDE, SW_RESTORE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WINDOW_EX_STYLE, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_DISABLED,
};
use windows::core::{PCWSTR, w};

pub const TITLE: &str = "NoiseToggle Clip Studio";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchRequest {
    OpenLatest,
    ConfirmQuickShare,
}

impl LaunchRequest {
    fn path(self, root: &Path) -> std::path::PathBuf {
        root.join(match self {
            Self::OpenLatest => "open-latest.request",
            Self::ConfirmQuickShare => "confirm-quick-share.request",
        })
    }
}

pub fn submit_launch_request(root: &Path, request: LaunchRequest) -> Result<()> {
    std::fs::write(request.path(root), b"1").context("Notify the open Clip Studio window")
}

pub fn take_launch_requests(root: &Path) -> Vec<LaunchRequest> {
    use std::time::Duration;

    [LaunchRequest::OpenLatest, LaunchRequest::ConfirmQuickShare]
        .into_iter()
        .filter(|request| {
            let path = request.path(root);
            let recent = path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < Duration::from_secs(60));
            std::fs::remove_file(path).is_ok() && recent
        })
        .collect()
}

pub fn claim_instance(root: &Path) -> Result<Option<File>> {
    std::fs::create_dir_all(root)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("instance.lock"))
        .context("Open the Clip Studio instance lock")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => {
            bring_forward();
            Ok(None)
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn bring_forward() {
    for _ in 0..25 {
        if let Ok(window) = unsafe { FindWindowW(PCWSTR::null(), w!("NoiseToggle Clip Studio")) } {
            let mut pid = 0;
            unsafe {
                GetWindowThreadProcessId(window, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                let _ = ShowWindowAsync(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

pub struct VideoHost {
    parent: HWND,
    window: HWND,
    layout: Option<(i32, i32, i32, i32)>,
    menu_cutout: Option<(i32, i32, i32, i32, i32, i32)>,
}

impl VideoHost {
    pub fn create(parent: &impl HasWindowHandle) -> Result<Self> {
        let RawWindowHandle::Win32(handle) = parent.window_handle()?.as_raw() else {
            bail!("Clip Studio preview requires a Win32 window");
        };
        let parent = HWND(handle.hwnd.get() as *mut _);
        let window = unsafe {
            let module = GetModuleHandleW(PCWSTR::null())?;
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                Some(module.into()),
                None,
            )
        }
        .context("Create the native video preview surface")?;
        Ok(Self {
            parent,
            window,
            layout: None,
            menu_cutout: None,
        })
    }

    pub fn handle(&self) -> isize {
        self.window.0 as isize
    }

    pub fn place(&mut self, bounds: egui::Rect, pixels_per_point: f32) -> Result<()> {
        let mut client = RECT::default();
        unsafe {
            GetClientRect(self.parent, &mut client)?;
        }
        let x = (bounds.min.x * pixels_per_point).round() as i32;
        let y = (bounds.min.y * pixels_per_point).round() as i32;
        let right = ((bounds.max.x * pixels_per_point).round() as i32).min(client.right);
        let bottom = ((bounds.max.y * pixels_per_point).round() as i32).min(client.bottom);
        if right <= x || bottom <= y {
            self.hide();
            return Ok(());
        }

        let layout = (x, y, right - x, bottom - y);
        if self.layout != Some(layout) {
            unsafe {
                SetWindowPos(
                    self.window,
                    Some(HWND_TOP),
                    layout.0,
                    layout.1,
                    layout.2,
                    layout.3,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )?;
            }
            self.layout = Some(layout);
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.layout.take().is_some() {
            unsafe {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
        }
    }

    /// Leave the player visible around an egui context menu. A native child
    /// window would otherwise paint over the menu, which shares the parent.
    pub fn set_menu_cutout(&mut self, menu: Option<egui::Rect>, pixels_per_point: f32) -> bool {
        let Some((x, y, width, height)) = self.layout else {
            return true;
        };
        let cutout = menu.and_then(|rect| {
            let left = ((rect.left() * pixels_per_point).floor() as i32 - x).clamp(0, width);
            let top = ((rect.top() * pixels_per_point).floor() as i32 - y).clamp(0, height);
            let right = ((rect.right() * pixels_per_point).ceil() as i32 - x).clamp(0, width);
            let bottom = ((rect.bottom() * pixels_per_point).ceil() as i32 - y).clamp(0, height);
            (left < right && top < bottom).then_some((left, top, right, bottom, width, height))
        });
        if cutout == self.menu_cutout {
            return true;
        }
        let success = unsafe {
            if let Some((left, top, right, bottom, width, height)) = cutout {
                let visible = CreateRectRgn(0, 0, width, height);
                let covered = CreateRectRgn(left, top, right, bottom);
                let combined = !visible.is_invalid()
                    && !covered.is_invalid()
                    && CombineRgn(Some(visible), Some(visible), Some(covered), RGN_DIFF)
                        != RGN_ERROR;
                let success = combined && SetWindowRgn(self.window, Some(visible), true) != 0;
                if !covered.is_invalid() {
                    let _ = DeleteObject(covered.into());
                }
                if !success && !visible.is_invalid() {
                    let _ = DeleteObject(visible.into());
                }
                success
            } else {
                SetWindowRgn(self.window, None, true) != 0
            }
        };
        if success {
            self.menu_cutout = cutout;
        }
        success
    }
}

impl Drop for VideoHost {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HotkeyPreferences {
    pub open: String,
    pub latest: String,
    pub quick_share: String,
    pub recording_directories: Vec<std::path::PathBuf>,
    pub monitor_while_closed: bool,
    pub notify_recordings: bool,
}

impl HotkeyPreferences {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join("hotkey-preferences.json");
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Read Clip Studio shortcuts"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("Read Clip Studio shortcuts"),
        }
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        use std::io::Write;

        let mut temporary = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(temporary.as_file_mut(), self)?;
        temporary.flush()?;
        temporary.as_file_mut().sync_all()?;
        temporary.persist(root.join("hotkey-preferences.json"))?;

        if let Some(default_root) = std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|path| path.join("NoiseToggle").join("ClipStudio"))
            .and_then(|path| path.canonicalize().ok())
            && root.canonicalize().ok().as_ref() == Some(&default_root)
        {
            signal_hotkey_preferences_change();
        }
        Ok(())
    }
}

fn signal_hotkey_preferences_change() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};

    let name = w!("Local\\NoiseToggle.ClipStudio.HotkeyPreferencesChanged");
    unsafe {
        if let Ok(event) = CreateEventW(None, false, false, name) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}

pub fn fullscreen_game_active() -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
    };

    let state = w!("Local\\NoiseToggle.ClipStudio.GameRuleActive");
    if let Ok(event) = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, state) } {
        let active = unsafe { WaitForSingleObject(event, 0) == WAIT_OBJECT_0 };
        unsafe {
            let _ = CloseHandle(event);
        }
        if active {
            return true;
        }
    }
    use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};

    matches!(unsafe { SHQueryUserNotificationState() }, Ok(state) if state == QUNS_RUNNING_D3D_FULL_SCREEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_requests_are_consumed_once_and_quick_share_requires_confirmation() -> Result<()> {
        let root = tempfile::tempdir()?;
        submit_launch_request(root.path(), LaunchRequest::ConfirmQuickShare)?;
        submit_launch_request(root.path(), LaunchRequest::OpenLatest)?;
        assert_eq!(
            take_launch_requests(root.path()),
            vec![LaunchRequest::OpenLatest, LaunchRequest::ConfirmQuickShare]
        );
        assert!(take_launch_requests(root.path()).is_empty());
        Ok(())
    }
}
