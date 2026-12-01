//! Win32 helpers the Clip Studio installer needs. The Clip Studio repository
//! has no shared platform crate, so these are kept deliberately small and
//! duplicated from the NoiseToggle platform helpers where necessary.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use windows::Win32::Foundation::{
    CloseHandle, E_POINTER, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, HWND,
    LPARAM, SetLastError, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    IPersistFile,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    WM_CLOSE,
};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR, Result};

pub struct ComApartment {
    _private: (),
}

impl ComApartment {
    pub fn initialize(model: COINIT) -> Result<Self> {
        unsafe { CoInitializeEx(None, model).ok()? };
        Ok(Self { _private: () })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn local_app_data_guid() -> GUID {
    // FOLDERID_LocalAppData
    GUID::from_u128(0xF1B32785_6FBA_4FCF_9D55_7B8E7F157091)
}

struct OwnedPath(PWSTR);

impl Drop for OwnedPath {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0 as *const _)) };
        }
    }
}

fn known_folder(guid: &GUID) -> io::Result<PathBuf> {
    let owned = OwnedPath(
        unsafe { SHGetKnownFolderPath(guid, KF_FLAG_DEFAULT, None) }
            .map_err(|error| io::Error::other(error.message().to_string()))?,
    );
    if owned.0.is_null() {
        return Err(io::Error::other(E_POINTER.message().to_string()));
    }
    let wide = unsafe {
        let mut len = 0usize;
        while *owned.0.0.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(owned.0.0, len)
    };
    Ok(PathBuf::from(OsString::from_wide(wide)))
}

pub fn local_app_data() -> io::Result<PathBuf> {
    known_folder(&local_app_data_guid())
}

pub fn programs() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_Programs)
}

fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn write_shortcut(link_path: &Path, target: &Path, working: &Path) -> io::Result<()> {
    let target_w = wide(target.as_os_str());
    let working_w = wide(working.as_os_str());
    let link_w = wide(link_path.as_os_str());

    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(os_error)?;
        let persist: IPersistFile = windows::core::Interface::cast(&link).map_err(os_error)?;
        link.SetPath(PCWSTR::from_raw(target_w.as_ptr()))
            .map_err(os_error)?;
        link.SetWorkingDirectory(PCWSTR::from_raw(working_w.as_ptr()))
            .map_err(os_error)?;
        link.SetIconLocation(PCWSTR::from_raw(target_w.as_ptr()), 0)
            .map_err(os_error)?;
        persist
            .Save(PCWSTR::from_raw(link_w.as_ptr()), true)
            .map_err(os_error)?;
    }
    Ok(())
}

fn os_error(error: windows::core::Error) -> io::Error {
    io::Error::other(error.message().to_string())
}

/// A single-instance setup mutex. `acquire` returns `Ok(None)` when another
/// setup process already owns the mutex.
pub struct SetupMutex(HANDLE);

impl SetupMutex {
    pub fn acquire(name: &str) -> io::Result<Option<Self>> {
        let name = name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        unsafe { SetLastError(ERROR_SUCCESS) };
        let handle = unsafe { CreateMutexW(None, true, PCWSTR::from_raw(name.as_ptr())) }
            .map_err(os_error)?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}

impl Drop for SetupMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
}

fn process_image_path(pid: u32) -> Option<PathBuf> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    result.ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(
        &buffer[..length as usize],
    )))
}

fn comparable(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn list_processes() -> io::Result<Vec<ProcessEntry>> {
    use std::mem::size_of;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| io::Error::other(error.message().to_string()))?;
    let mut entries = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let name = name.strip_suffix(".exe").unwrap_or(&name).to_owned();
            entries.push(ProcessEntry {
                pid: entry.th32ProcessID,
                name,
            });
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Ok(entries)
}

struct WindowSearch {
    pid: u32,
    window: Option<HWND>,
}

unsafe extern "system" fn find_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = unsafe { &mut *(lparam.0 as *mut WindowSearch) };
    if search.window.is_some() {
        return BOOL(1);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == search.pid
            && IsWindowVisible(hwnd).as_bool()
            && GetWindow(hwnd, GW_OWNER).is_err()
        {
            search.window = Some(hwnd);
        }
    }
    BOOL(1)
}

fn request_close(pid: u32) -> bool {
    let mut search = WindowSearch { pid, window: None };
    unsafe {
        let _ = EnumWindows(
            Some(find_window),
            LPARAM(&mut search as *mut WindowSearch as isize),
        );
        if let Some(window) = search
            .window
            .filter(|window| IsWindowEnabled(*window).as_bool())
        {
            let _ = PostMessageW(
                Some(window),
                WM_CLOSE,
                Default::default(),
                Default::default(),
            );
            return true;
        }
    }
    false
}

pub fn wait_for_exit(pid: u32, timeout_ms: u32) -> io::Result<bool> {
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid process id",
        ));
    }
    let handle = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => handle,
        // ERROR_INVALID_PARAMETER means the process already exited.
        Err(error) if error.code().0 & 0xffff == 87 => return Ok(true),
        Err(error) => return Err(os_error(error)),
    };
    let result = match unsafe { WaitForSingleObject(handle, timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("unexpected process wait result")),
    };
    let _ = unsafe { CloseHandle(handle) };
    result
}

/// Stop only the process whose executable path is exactly `exe`. Sends
/// `WM_CLOSE` and waits up to 30 s; refuses to terminate a process with
/// unsaved work.
pub fn stop_exact_process(exe: &Path) -> io::Result<()> {
    let expected = comparable(exe);
    let matching: Vec<u32> = list_processes()?
        .into_iter()
        .filter(|process| process.name.eq_ignore_ascii_case("NoiseToggleClipStudio"))
        .filter(|process| {
            process_image_path(process.pid)
                .map(|path| comparable(&path) == expected)
                .unwrap_or(false)
        })
        .map(|process| process.pid)
        .collect();

    for pid in &matching {
        let _ = request_close(*pid);
    }
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    for pid in &matching {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
        if !wait_for_exit(*pid, timeout_ms)? {
            return Err(io::Error::other(
                "NoiseToggle Clip Studio is still running. Exit it, or cancel active exports and uploads, then run setup again.",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    #[test]
    fn known_folders_are_absolute() {
        let _com = ComApartment::initialize(COINIT_APARTMENTTHREADED).unwrap();
        assert!(local_app_data().unwrap().is_absolute());
        assert!(programs().unwrap().is_absolute());
    }

    #[test]
    fn shortcut_round_trips_into_a_disposable_directory() {
        use std::fs;
        use windows::Win32::System::Com::{IPersistFile, STGM_READ};

        let _com = ComApartment::initialize(COINIT_APARTMENTTHREADED).unwrap();
        let directory = std::env::temp_dir().join(format!(
            "clip-studio-shortcut-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("NoiseToggleClipStudio.exe");
        fs::write(&target, b"fixture").unwrap();
        let shortcut = directory.join("NoiseToggle Clip Studio.lnk");
        write_shortcut(&shortcut, &target, &directory).unwrap();
        assert!(shortcut.is_file());

        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            let persist: IPersistFile = windows::core::Interface::cast(&link).unwrap();
            let path = wide(shortcut.as_os_str());
            persist
                .Load(PCWSTR::from_raw(path.as_ptr()), STGM_READ)
                .unwrap();
            let mut buffer = [0u16; 4096];
            link.GetPath(&mut buffer, std::ptr::null_mut(), 0).unwrap();
            let end = buffer.iter().position(|unit| *unit == 0).unwrap();
            // The shell may expand an 8.3 short TEMP path (e.g. RUNNER~1 on CI),
            // so compare canonical paths rather than raw strings.
            assert_eq!(
                fs::canonicalize(PathBuf::from(String::from_utf16_lossy(&buffer[..end]))).unwrap(),
                fs::canonicalize(&target).unwrap()
            );
        }

        let _ = fs::remove_dir_all(directory);
    }
}
