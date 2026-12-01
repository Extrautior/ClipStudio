//! Minimal per-user registry access with an injectable key path.
//!
//! Production callers pass the real `HKCU\Software\Microsoft\Windows\...`
//! paths. Tests pass a unique `HKCU\Software\NoiseToggleInstallerTests\<id>\...`
//! prefix so the live uninstall/App Paths keys are never touched.

use std::mem::size_of;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW,
    RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{PCWSTR, Result};

struct KeyGuard(HKEY);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_bytes(value: &str) -> Vec<u8> {
    wide(value)
        .iter()
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

fn open_read(key_path: &str) -> Result<Option<KeyGuard>> {
    let path = wide(key_path);
    let mut raw = HKEY::default();
    let result = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            None,
            KEY_READ,
            &mut raw,
        )
    };
    match result {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        code => {
            code.ok()?;
            Ok(Some(KeyGuard(raw)))
        }
    }
}

fn open_write(key_path: &str) -> Result<KeyGuard> {
    let path = wide(key_path);
    let mut raw = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut raw,
            None,
        )
    }
    .ok()?;
    Ok(KeyGuard(raw))
}

fn query_raw(key: HKEY, name: &str) -> Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
    let name_wide = wide(name);
    let name_ptr = if name.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(name_wide.as_ptr())
    };
    let mut length = 0_u32;
    let mut kind = REG_SZ;
    let result = unsafe {
        RegQueryValueExW(
            key,
            name_ptr,
            None,
            Some(&mut kind),
            None,
            Some(&mut length),
        )
    };
    match result {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
        code => code.ok()?,
    }
    let mut data = vec![0_u8; length as usize];
    unsafe {
        RegQueryValueExW(
            key,
            name_ptr,
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr()),
            Some(&mut length),
        )
    }
    .ok()?;
    data.truncate(length as usize);
    Ok(Some((kind, data)))
}

fn set_raw(key: HKEY, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> Result<()> {
    let name_wide = wide(name);
    let name_ptr = if name.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(name_wide.as_ptr())
    };
    unsafe { RegSetValueExW(key, name_ptr, None, kind, Some(data)).ok() }
}

pub fn key_exists(key_path: &str) -> bool {
    matches!(open_read(key_path), Ok(Some(_)))
}

pub fn read_string(key_path: &str, name: &str) -> Result<Option<String>> {
    let Some(key) = open_read(key_path)? else {
        return Ok(None);
    };
    let Some((kind, data)) = query_raw(key.0, name)? else {
        return Ok(None);
    };
    if kind != REG_SZ && kind != windows::Win32::System::Registry::REG_EXPAND_SZ {
        return Ok(None);
    }
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    Ok(Some(String::from_utf16_lossy(&units[..end])))
}

pub fn read_dword(key_path: &str, name: &str) -> Result<Option<u32>> {
    let Some(key) = open_read(key_path)? else {
        return Ok(None);
    };
    let Some((kind, data)) = query_raw(key.0, name)? else {
        return Ok(None);
    };
    if kind != REG_DWORD || data.len() < size_of::<u32>() {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes([
        data[0], data[1], data[2], data[3],
    ])))
}

pub fn write_string(key_path: &str, name: &str, value: &str) -> Result<()> {
    let key = open_write(key_path)?;
    set_raw(key.0, name, REG_SZ, &wide_bytes(value))
}

pub fn write_dword(key_path: &str, name: &str, value: u32) -> Result<()> {
    let key = open_write(key_path)?;
    set_raw(key.0, name, REG_DWORD, &value.to_le_bytes())
}

pub fn delete_value(key_path: &str, name: &str) -> Result<()> {
    let path = wide(key_path);
    let mut raw = HKEY::default();
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            None,
            KEY_WRITE,
            &mut raw,
        )
    };
    match opened {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(()),
        code => code.ok()?,
    }
    let key = KeyGuard(raw);
    let name_wide = wide(name);
    let name_ptr = if name.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(name_wide.as_ptr())
    };
    match unsafe { RegDeleteValueW(key.0, name_ptr) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        code => code.ok(),
    }
}

/// Delete a key and all of its subkeys (used for test-prefix cleanup and for
/// rolling back a key hierarchy that did not exist before setup).
pub fn delete_key_tree(key_path: &str) -> Result<()> {
    delete_tree_raw(key_path)
}

fn delete_tree_raw(key_path: &str) -> Result<()> {
    let path = wide(key_path);
    let mut raw = HKEY::default();
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            None,
            KEY_ALL_ACCESS,
            &mut raw,
        )
    };
    match opened {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(()),
        code => code.ok()?,
    }
    let key = KeyGuard(raw);

    for name in subkey_names(key.0)? {
        delete_tree_raw(&format!("{key_path}\\{name}"))?;
    }
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR::from_raw(path.as_ptr())) }.ok()
}

fn subkey_names(key: HKEY) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut index = 0_u32;
    loop {
        let mut buffer = [0_u16; 512];
        let mut length = buffer.len() as u32;
        let result = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(windows::core::PWSTR(buffer.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        match result {
            ERROR_NO_MORE_ITEMS => break,
            code => code.ok()?,
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
        index += 1;
    }
    Ok(names)
}

#[derive(Clone, Debug)]
struct StoredValue {
    kind: REG_VALUE_TYPE,
    data: Vec<u8>,
}

/// Captures the values this installer writes so a failed post-install
/// verification can restore the previous registry state exactly.
pub struct Snapshot {
    key_path: String,
    existed: bool,
    values: Vec<(String, Option<StoredValue>)>,
}

impl Snapshot {
    pub fn capture(key_path: &str, names: &[&str]) -> Result<Self> {
        let key = open_read(key_path)?;
        let existed = key.is_some();
        let mut values = Vec::with_capacity(names.len());
        for name in names {
            let stored = match &key {
                Some(key) => query_raw(key.0, name)?.map(|(kind, data)| StoredValue { kind, data }),
                None => None,
            };
            values.push(((*name).to_owned(), stored));
        }
        Ok(Self {
            key_path: key_path.to_owned(),
            existed,
            values,
        })
    }

    pub fn restore(&self) -> Result<()> {
        if !self.existed {
            return delete_key_tree(&self.key_path);
        }
        let key = open_write(&self.key_path)?;
        for (name, value) in &self.values {
            match value {
                Some(value) => set_raw(key.0, name, value.kind, &value.data)?,
                None => {
                    let name_wide = wide(name);
                    let name_ptr = if name.is_empty() {
                        PCWSTR::null()
                    } else {
                        PCWSTR::from_raw(name_wide.as_ptr())
                    };
                    let code = unsafe { RegDeleteValueW(key.0, name_ptr) };
                    if code != ERROR_FILE_NOT_FOUND {
                        code.ok()?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    pub struct TestKey(pub String);

    impl TestKey {
        pub fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            Self(format!(
                "Software\\NoiseToggleInstallerTests\\{label}-{}-{nonce}-{id}",
                std::process::id()
            ))
        }
    }

    impl Drop for TestKey {
        fn drop(&mut self) {
            let _ = delete_key_tree(&self.0);
        }
    }

    #[test]
    fn writes_reads_and_deletes_under_a_test_prefix() {
        let key = TestKey::new("registry");
        let uninstall = format!("{}\\Uninstall\\NoiseToggleClipStudio", key.0);
        assert!(!key_exists(&uninstall));
        assert_eq!(read_string(&uninstall, "DisplayVersion").unwrap(), None);

        write_string(&uninstall, "DisplayVersion", "1.2.3").unwrap();
        write_string(&uninstall, "DisplayName", "NoiseToggle Clip Studio").unwrap();
        write_dword(&uninstall, "NoModify", 1).unwrap();
        write_string(&uninstall, "", "default value").unwrap();

        assert!(key_exists(&uninstall));
        assert_eq!(
            read_string(&uninstall, "DisplayVersion").unwrap(),
            Some("1.2.3".to_owned())
        );
        assert_eq!(read_dword(&uninstall, "NoModify").unwrap(), Some(1));
        assert_eq!(
            read_string(&uninstall, "").unwrap(),
            Some("default value".to_owned())
        );

        delete_value(&uninstall, "DisplayName").unwrap();
        assert_eq!(read_string(&uninstall, "DisplayName").unwrap(), None);
    }

    #[test]
    fn snapshot_restores_previous_values_and_removes_new_keys() {
        let key = TestKey::new("snapshot");
        let uninstall = format!("{}\\Uninstall\\NoiseToggleClipStudio", key.0);

        let fresh = Snapshot::capture(&uninstall, &["DisplayVersion", "NoModify"]).unwrap();
        write_string(&uninstall, "DisplayVersion", "2.0.0").unwrap();
        write_dword(&uninstall, "NoModify", 1).unwrap();
        fresh.restore().unwrap();
        assert!(!key_exists(&uninstall));

        write_string(&uninstall, "DisplayVersion", "1.0.0").unwrap();
        let existing = Snapshot::capture(&uninstall, &["DisplayVersion", "NoModify"]).unwrap();
        write_string(&uninstall, "DisplayVersion", "9.9.9").unwrap();
        write_dword(&uninstall, "NoModify", 1).unwrap();
        existing.restore().unwrap();
        assert_eq!(
            read_string(&uninstall, "DisplayVersion").unwrap(),
            Some("1.0.0".to_owned())
        );
        assert_eq!(read_dword(&uninstall, "NoModify").unwrap(), None);
    }

    #[test]
    fn deletes_a_key_hierarchy() {
        let key = TestKey::new("tree");
        let nested = format!("{}\\a\\b\\c", key.0);
        write_string(&nested, "x", "y").unwrap();
        assert!(key_exists(&nested));
        delete_key_tree(&key.0).unwrap();
        assert!(!key_exists(&key.0));
    }
}
