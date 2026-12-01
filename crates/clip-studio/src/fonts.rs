//! Installed-font discovery shared by the text editor, live preview and export.
//!
//! Windows exposes family names through the font's `name` table. File names are
//! not reliable family names (`segoeui.ttf` is `Segoe UI`), and per-user fonts
//! live in a different directory from system fonts. Parsing the tables keeps the
//! family names used by ASS and the font file used by FFmpeg drawtext in sync.
//! Font collections expose only face 0 because drawtext has no collection-index
//! option and always opens the first face of a `.ttc` or `.otc` file.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Result, anyhow};

const FONT_EXTENSIONS: [&str; 4] = ["ttf", "otf", "ttc", "otc"];
const DEFAULT_FAMILIES: [&str; 7] = [
    "Segoe UI",
    "Arial",
    "Tahoma",
    "Microsoft Sans Serif",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
];

static INSTALLED_CATALOG: OnceLock<FontCatalog> = OnceLock::new();

/// Returns the installed font families in deterministic display order.
///
/// The result contains actual family names from the font name table, including
/// both machine-wide and per-user Windows installations. It is safe to call from
/// a worker thread because the catalog is built once and then shared.
pub fn installed_font_families() -> Vec<String> {
    installed_catalog().families()
}

/// Resolves a family and style to an installed font file suitable for
/// FFmpeg drawtext.
///
/// An unknown family falls back to a deterministic default family (Segoe UI,
/// then Arial, and so on). A missing style falls back within the selected
/// family. Font collections are represented by face 0, the face drawtext opens.
/// A family that exists only at a later collection face is omitted and follows
/// the missing-family fallback instead of exporting a different face.
/// The result is an error only when no usable font files are installed.
pub fn resolve_font_file(family: &str, bold: bool, italic: bool) -> Result<PathBuf> {
    installed_catalog()
        .resolve(family, bold, italic)
        .ok_or_else(|| {
            anyhow!(
                "No installed font files are available to resolve {}",
                if family.trim().is_empty() {
                    "the requested text style"
                } else {
                    family.trim()
                }
            )
        })
}

fn installed_catalog() -> &'static FontCatalog {
    INSTALLED_CATALOG.get_or_init(load_installed_catalog)
}

/// Builds the installed-font catalog now instead of on the first text render.
///
/// The catalog scans the registry and the font directories, which is too slow
/// to run on the UI thread the moment a text overlay becomes visible.
pub fn warm_installed_catalog() {
    let _ = installed_catalog();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FontScope {
    PerUser,
    System,
}

#[derive(Debug, Clone)]
struct FontEntry {
    family: String,
    family_key: String,
    alias_keys: Vec<String>,
    stem_key: String,
    path: PathBuf,
    bold: bool,
    italic: bool,
    scope: FontScope,
}

impl FontEntry {
    fn matches_key(&self, key: &str) -> bool {
        self.family_key == key
            || self.stem_key == key
            || self.alias_keys.iter().any(|alias| alias == key)
    }

    fn style_rank(&self, wanted_bold: bool, wanted_italic: bool) -> u8 {
        match (wanted_bold, wanted_italic) {
            (true, true) => match (self.bold, self.italic) {
                (true, true) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) => 3,
            },
            (true, false) => match (self.bold, self.italic) {
                (true, false) => 0,
                (false, false) => 1,
                (true, true) => 2,
                (false, true) => 3,
            },
            (false, true) => match (self.bold, self.italic) {
                (false, true) => 0,
                (false, false) => 1,
                (true, true) => 2,
                (true, false) => 3,
            },
            (false, false) => match (self.bold, self.italic) {
                (false, false) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (true, true) => 3,
            },
        }
    }
}

#[derive(Debug, Default)]
struct FontCatalog {
    entries: Vec<FontEntry>,
}

impl FontCatalog {
    fn families(&self) -> Vec<String> {
        let mut families = BTreeMap::<String, String>::new();
        for entry in &self.entries {
            if entry.family_key.is_empty() {
                continue;
            }
            families
                .entry(entry.family_key.clone())
                .and_modify(|existing| {
                    if display_order(&entry.family, existing) == Ordering::Less {
                        *existing = entry.family.clone();
                    }
                })
                .or_insert_with(|| entry.family.clone());
        }
        let mut names = families.into_values().collect::<Vec<_>>();
        names.sort_by(|left, right| display_order(left, right));
        names
    }

    fn resolve(&self, family: &str, bold: bool, italic: bool) -> Option<PathBuf> {
        let requested_key = normalize_key(family);
        if !requested_key.is_empty() {
            if let Some(path) = self.best_for_key(&requested_key, bold, italic) {
                return Some(path);
            }
            for alias in legacy_aliases(&requested_key) {
                if let Some(path) = self.best_for_key(&normalize_key(alias), bold, italic) {
                    return Some(path);
                }
            }
        }

        for family in DEFAULT_FAMILIES {
            if let Some(path) = self.best_for_key(&normalize_key(family), bold, italic) {
                return Some(path);
            }
        }

        self.best_entry(|_| true, bold, italic)
    }

    fn best_for_key(&self, key: &str, bold: bool, italic: bool) -> Option<PathBuf> {
        self.best_entry(|entry| entry.matches_key(key), bold, italic)
    }

    fn best_entry(
        &self,
        predicate: impl Fn(&FontEntry) -> bool,
        bold: bool,
        italic: bool,
    ) -> Option<PathBuf> {
        self.entries
            .iter()
            .filter(|entry| predicate(entry))
            .min_by(|left, right| compare_entries(left, right, bold, italic))
            .map(|entry| entry.path.clone())
    }
}

fn compare_entries(left: &FontEntry, right: &FontEntry, bold: bool, italic: bool) -> Ordering {
    left.style_rank(bold, italic)
        .cmp(&right.style_rank(bold, italic))
        .then_with(|| left.scope.cmp(&right.scope))
        .then_with(|| path_sort_key(&left.path).cmp(&path_sort_key(&right.path)))
        .then_with(|| left.family_key.cmp(&right.family_key))
}

fn display_order(left: &str, right: &str) -> Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

fn load_installed_catalog() -> FontCatalog {
    let directories = installed_font_directories();
    let registered = registry_font_files(&directories);
    build_catalog(&directories, &registered)
}

fn build_catalog(
    directories: &[(PathBuf, FontScope)],
    registered: &[(PathBuf, FontScope)],
) -> FontCatalog {
    let mut files = BTreeMap::<String, (PathBuf, FontScope)>::new();
    for (directory, scope) in directories {
        collect_directory(directory, *scope, &mut files);
    }
    for (path, scope) in registered {
        insert_font_file(&mut files, path.clone(), *scope);
    }

    let mut entries = Vec::new();
    for (_, (path, scope)) in files {
        entries.extend(parse_font_file(&path, scope));
    }
    FontCatalog { entries }
}

fn collect_directory(
    directory: &Path,
    scope: FontScope,
    files: &mut BTreeMap<String, (PathBuf, FontScope)>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut paths = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| is_font_file(path))
        .collect::<Vec<_>>();
    paths.sort_by_key(|path| path_sort_key(path));
    for path in paths {
        insert_font_file(files, path, scope);
    }
}

fn insert_font_file(
    files: &mut BTreeMap<String, (PathBuf, FontScope)>,
    path: PathBuf,
    scope: FontScope,
) {
    if !is_font_file(&path) {
        return;
    }
    files
        .entry(path_sort_key(&path))
        .and_modify(|(_, existing_scope)| {
            if scope < *existing_scope {
                *existing_scope = scope;
            }
        })
        .or_insert((path, scope));
}

fn parse_font_file(path: &Path, scope: FontScope) -> Vec<FontEntry> {
    let Ok(data) = fs::read(path) else {
        return Vec::new();
    };
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "Unnamed font".to_owned());
    let stem_key = normalize_key(&stem);
    // drawtext's `fontfile` option has no face index. Catalog only the face it
    // will actually open so a family name never selects a different collection face.
    let Ok(face) = ttf_parser::Face::parse(&data, 0) else {
        return Vec::new();
    };
    let names = preferred_face_names(&face);
    let legacy_family = names.get(&1).map(String::as_str);
    let typographic_family = names.get(&16).map(String::as_str);
    let family = select_family(legacy_family, typographic_family, &stem);
    let family_key = normalize_key(&family);
    if family_key.is_empty() {
        return Vec::new();
    }

    let mut alias_keys = Vec::new();
    for alias in [legacy_family, typographic_family].into_iter().flatten() {
        let alias_key = normalize_key(alias);
        if !alias_key.is_empty() && alias_key != family_key && !alias_keys.contains(&alias_key) {
            alias_keys.push(alias_key);
        }
    }

    let subfamily = names
        .get(&2)
        .or_else(|| names.get(&17))
        .map(String::as_str)
        .unwrap_or_default();
    vec![FontEntry {
        family,
        family_key,
        alias_keys,
        stem_key,
        path: path.to_path_buf(),
        bold: face.is_bold() || style_mentions_bold(subfamily),
        italic: face.is_italic() || style_mentions_italic(subfamily),
        scope,
    }]
}

fn preferred_face_names(face: &ttf_parser::Face<'_>) -> BTreeMap<u16, String> {
    let mut names = BTreeMap::<u16, ((u8, u16), String)>::new();
    for name in face.names() {
        let Some(value) = name.to_string() else {
            continue;
        };
        let value = value.trim_matches('\0').trim();
        if value.is_empty() {
            continue;
        }
        let rank = name_rank(&name);
        match names.get(&name.name_id) {
            Some((existing_rank, _)) if *existing_rank <= rank => {}
            _ => {
                names.insert(name.name_id, (rank, value.to_owned()));
            }
        }
    }
    names
        .into_iter()
        .map(|(name_id, (_, value))| (name_id, value))
        .collect()
}

fn name_rank(name: &ttf_parser::name::Name<'_>) -> (u8, u16) {
    if !name.is_unicode() {
        return (9, 0);
    }
    if name.platform_id == ttf_parser::PlatformId::Windows {
        match name.language_id {
            0x0409 => (0, 0),
            language_id if language_id & 0x03ff == 0x0009 => (1, language_id),
            0 => (2, 0),
            language_id => (3, language_id),
        }
    } else {
        (4, name.language_id)
    }
}

fn select_family(
    legacy_family: Option<&str>,
    typographic_family: Option<&str>,
    stem: &str,
) -> String {
    match (legacy_family, typographic_family) {
        (Some(legacy), Some(typographic))
            if is_style_suffixed_family(legacy) && !is_style_suffixed_family(typographic) =>
        {
            typographic.trim().to_owned()
        }
        (Some(legacy), _) => legacy.trim().to_owned(),
        (None, Some(typographic)) => typographic.trim().to_owned(),
        (None, None) => humanize_stem(stem),
    }
}

fn is_style_suffixed_family(family: &str) -> bool {
    let lower = family.trim().to_ascii_lowercase();
    const SUFFIXES: [&str; 8] = [
        " regular",
        " bold italic",
        " bold oblique",
        " italic bold",
        " oblique bold",
        " bold",
        " italic",
        " oblique",
    ];
    SUFFIXES.iter().any(|suffix| {
        lower.len() > suffix.len()
            && lower.ends_with(suffix)
            && !lower[..lower.len() - suffix.len()].trim().is_empty()
    })
}

fn style_mentions_bold(style: &str) -> bool {
    style.to_ascii_lowercase().contains("bold")
}

fn style_mentions_italic(style: &str) -> bool {
    let style = style.to_ascii_lowercase();
    style.contains("italic") || style.contains("oblique")
}

fn humanize_stem(stem: &str) -> String {
    let mut family = String::with_capacity(stem.len());
    for character in stem.chars() {
        if matches!(character, '-' | '_') {
            if !family.ends_with(' ') && !family.is_empty() {
                family.push(' ');
            }
        } else {
            family.push(character);
        }
    }
    let family = family.trim();
    if family.is_empty() {
        "Unnamed font".to_owned()
    } else {
        family.to_owned()
    }
}

fn normalize_key(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn path_sort_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn is_font_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| {
                FONT_EXTENSIONS
                    .iter()
                    .any(|candidate| extension.eq_ignore_ascii_case(candidate))
            })
}

fn legacy_aliases(key: &str) -> &'static [&'static str] {
    match key {
        "sansserif" | "sans" | "system" | "systemui" | "ui" | "default" => &["Segoe UI"],
        "serif" => &["Times New Roman", "Georgia"],
        "monospace" | "mono" | "fixed" | "fixedsys" | "terminal" => {
            &["Consolas", "Courier New", "Lucida Console"]
        }
        "times" | "timesnewroman" => &["Times New Roman", "Times"],
        "courier" | "couriernew" => &["Courier New", "Courier"],
        "comicsans" | "comicsansms" => &["Comic Sans MS"],
        "mssansserif" | "mssans" | "smallfonts" => &["Microsoft Sans Serif"],
        "msserif" => &["Times New Roman"],
        "helvetica" | "helveticaneue" => &["Arial"],
        "geneva" => &["Tahoma", "Arial"],
        "monaco" | "menlo" => &["Consolas"],
        "cursive" | "script" => &["Segoe Script", "Comic Sans MS"],
        "fantasy" => &["Impact", "Segoe UI"],
        _ => &[],
    }
}

fn installed_font_directories() -> Vec<(PathBuf, FontScope)> {
    let mut directories = Vec::new();
    if let Some(system) = system_fonts_directory() {
        directories.push((system, FontScope::System));
    }
    if let Some(user) = user_fonts_directory()
        && !directories
            .iter()
            .any(|(directory, _)| path_sort_key(directory) == path_sort_key(&user))
    {
        directories.push((user, FontScope::PerUser));
    }
    directories
}

#[cfg(windows)]
fn system_fonts_directory() -> Option<PathBuf> {
    let windows_directory = env::var_os("WINDIR")
        .or_else(|| env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts = windows_directory.join("Fonts");
    fonts.is_dir().then_some(fonts)
}

#[cfg(not(windows))]
fn system_fonts_directory() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn user_fonts_directory() -> Option<PathBuf> {
    let local_app_data = env::var_os("LOCALAPPDATA").map(PathBuf::from).or_else(|| {
        env::var_os("USERPROFILE")
            .map(|profile| PathBuf::from(profile).join("AppData").join("Local"))
    })?;
    let fonts = local_app_data
        .join("Microsoft")
        .join("Windows")
        .join("Fonts");
    fonts.is_dir().then_some(fonts)
}

#[cfg(not(windows))]
fn user_fonts_directory() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn registry_font_files(directories: &[(PathBuf, FontScope)]) -> Vec<(PathBuf, FontScope)> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegEnumValueW, RegOpenKeyExW, RegQueryInfoKeyW,
    };
    use windows::core::PCWSTR;

    const FONT_KEY: &str = "Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts";

    struct RegistryKey(HKEY);
    impl Drop for RegistryKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    let system_directory = directories
        .iter()
        .find(|(_, scope)| *scope == FontScope::System)
        .map(|(directory, _)| directory.as_path());
    let user_directory = directories
        .iter()
        .find(|(_, scope)| *scope == FontScope::PerUser)
        .map(|(directory, _)| directory.as_path());
    let mut paths = Vec::new();
    let subkey = wide_null(FONT_KEY);

    for (root, scope) in [
        (HKEY_LOCAL_MACHINE, FontScope::System),
        (HKEY_CURRENT_USER, FontScope::PerUser),
    ] {
        let mut raw_key = HKEY::default();
        let status =
            unsafe { RegOpenKeyExW(root, PCWSTR(subkey.as_ptr()), None, KEY_READ, &mut raw_key) };
        if status != ERROR_SUCCESS {
            continue;
        }
        let key = RegistryKey(raw_key);
        let mut value_count = 0u32;
        let mut longest_name = 0u32;
        let mut longest_data = 0u32;
        let status = unsafe {
            RegQueryInfoKeyW(
                key.0,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&mut value_count),
                Some(&mut longest_name),
                Some(&mut longest_data),
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            continue;
        }

        for index in 0..value_count {
            let mut name_length = longest_name.saturating_add(1);
            let mut data_length = longest_data.saturating_add(2).max(2);
            let mut name_buffer = vec![0u16; name_length as usize + 1];
            let mut data_buffer = vec![0u8; data_length as usize];
            let mut value_type = 0u32;
            let status = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    Some(windows::core::PWSTR(name_buffer.as_mut_ptr())),
                    &mut name_length,
                    None,
                    Some(&mut value_type),
                    Some(data_buffer.as_mut_ptr()),
                    Some(&mut data_length),
                )
            };
            if status != ERROR_SUCCESS || (value_type != REG_SZ.0 && value_type != REG_EXPAND_SZ.0)
            {
                continue;
            }
            let bytes = &data_buffer[..data_length as usize];
            let Some(value) = decode_utf16(bytes) else {
                continue;
            };
            if let Some(path) =
                resolve_registry_font_path(&value, scope, system_directory, user_directory)
            {
                paths.push((path, scope));
            }
        }
    }
    paths
}

#[cfg(not(windows))]
fn registry_font_files(_directories: &[(PathBuf, FontScope)]) -> Vec<(PathBuf, FontScope)> {
    Vec::new()
}

#[cfg(windows)]
fn resolve_registry_font_path(
    value: &str,
    scope: FontScope,
    system_directory: Option<&Path>,
    user_directory: Option<&Path>,
) -> Option<PathBuf> {
    let expanded = expand_environment_variables(value.trim().trim_matches('"'));
    let value = expanded.trim();
    if value.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(value);
    if candidate.is_absolute() {
        return is_font_file(&candidate).then_some(candidate);
    }

    let preferred = if scope == FontScope::PerUser {
        user_directory
    } else {
        system_directory
    };
    let other = if scope == FontScope::PerUser {
        system_directory
    } else {
        user_directory
    };
    for directory in [preferred, other].into_iter().flatten() {
        let path = directory.join(&candidate);
        if is_font_file(&path) {
            return Some(path);
        }
    }
    None
}

#[cfg(windows)]
fn expand_environment_variables(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(start) = remaining.find('%') {
        output.push_str(&remaining[..start]);
        let after_start = &remaining[start + 1..];
        let Some(end) = after_start.find('%') else {
            output.push_str(&remaining[start..]);
            return output;
        };
        let variable = &after_start[..end];
        if !variable.is_empty()
            && let Some(expanded) = env::var_os(variable)
        {
            output.push_str(&expanded.to_string_lossy());
            remaining = &after_start[end + 1..];
            continue;
        }
        output.push('%');
        remaining = after_start;
    }
    output.push_str(remaining);
    output
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn decode_utf16(bytes: &[u8]) -> Option<String> {
    let units = bytes
        .chunks(2)
        .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
        .map(u16::from_le_bytes)
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    if units.is_empty() {
        None
    } else {
        String::from_utf16(&units).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(family: &str, bold: bool, italic: bool, path: &str, scope: FontScope) -> FontEntry {
        let stem = Path::new(path)
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        FontEntry {
            family: family.to_owned(),
            family_key: normalize_key(family),
            alias_keys: Vec::new(),
            stem_key: normalize_key(&stem),
            path: PathBuf::from(path),
            bold,
            italic,
            scope,
        }
    }

    #[test]
    fn exact_style_wins_then_the_nearest_available_style() {
        let catalog = FontCatalog {
            entries: vec![
                entry("Arial", false, false, "regular.ttf", FontScope::System),
                entry("Arial", true, false, "bold.ttf", FontScope::System),
                entry("Arial", false, true, "italic.ttf", FontScope::System),
                entry("Arial", true, true, "bold-italic.ttf", FontScope::System),
            ],
        };

        assert_eq!(
            catalog.resolve("Arial", false, false),
            Some(PathBuf::from("regular.ttf"))
        );
        assert_eq!(
            catalog.resolve("Arial", true, false),
            Some(PathBuf::from("bold.ttf"))
        );
        assert_eq!(
            catalog.resolve("Arial", false, true),
            Some(PathBuf::from("italic.ttf"))
        );
        assert_eq!(
            catalog.resolve("Arial", true, true),
            Some(PathBuf::from("bold-italic.ttf"))
        );

        let no_bold_italic = FontCatalog {
            entries: vec![
                entry("Arial", false, false, "regular.ttf", FontScope::System),
                entry("Arial", true, false, "bold.ttf", FontScope::System),
            ],
        };
        assert_eq!(
            no_bold_italic.resolve("Arial", true, true),
            Some(PathBuf::from("bold.ttf"))
        );

        let regular_only = FontCatalog {
            entries: vec![entry(
                "Arial",
                false,
                false,
                "regular.ttf",
                FontScope::System,
            )],
        };
        assert_eq!(
            regular_only.resolve("Arial", true, true),
            Some(PathBuf::from("regular.ttf"))
        );
    }

    #[test]
    fn per_user_font_wins_within_the_same_family_and_style() {
        let catalog = FontCatalog {
            entries: vec![
                entry(
                    "Custom Sans",
                    false,
                    false,
                    "system/custom.ttf",
                    FontScope::System,
                ),
                entry(
                    "Custom Sans",
                    false,
                    false,
                    "user/custom.ttf",
                    FontScope::PerUser,
                ),
            ],
        };
        assert_eq!(
            catalog.resolve("custom sans", false, false),
            Some(PathBuf::from("user/custom.ttf"))
        );
    }

    #[test]
    fn unknown_family_uses_deterministic_default_and_legacy_aliases() {
        let catalog = FontCatalog {
            entries: vec![
                entry("Arial", false, false, "arial.ttf", FontScope::System),
                entry("Segoe UI", false, false, "segoeui.ttf", FontScope::System),
                entry("Segoe UI", true, false, "segoeuib.ttf", FontScope::System),
                entry("Consolas", false, false, "consola.ttf", FontScope::System),
            ],
        };

        assert_eq!(
            catalog.resolve("Definitely Missing Family", false, false),
            Some(PathBuf::from("segoeui.ttf"))
        );
        assert_eq!(
            catalog.resolve("Definitely Missing Family", true, false),
            Some(PathBuf::from("segoeuib.ttf"))
        );
        assert_eq!(
            catalog.resolve("Helvetica", false, false),
            Some(PathBuf::from("arial.ttf"))
        );
        assert_eq!(
            catalog.resolve("monospace", false, false),
            Some(PathBuf::from("consola.ttf"))
        );
        assert_eq!(
            catalog.resolve("segoeui", false, false),
            Some(PathBuf::from("segoeui.ttf"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_catalog_exposes_family_names_and_styled_files() -> Result<()> {
        let families = installed_font_families();
        if families
            .iter()
            .all(|family| !family.eq_ignore_ascii_case("Segoe UI"))
        {
            eprintln!("Skipped Windows font test: Segoe UI is not installed");
            return Ok(());
        }
        assert!(
            families
                .windows(2)
                .all(|pair| display_order(&pair[0], &pair[1]) != Ordering::Greater)
        );
        assert!(
            families
                .iter()
                .all(|family| !family.eq_ignore_ascii_case("segoeui")),
            "file stems leaked into the family list"
        );

        let regular = resolve_font_file("Segoe UI", false, false)?;
        let bold = resolve_font_file("Segoe UI", true, false)?;
        let italic = resolve_font_file("Segoe UI", false, true)?;
        let bold_italic = resolve_font_file("Segoe UI", true, true)?;
        for path in [&regular, &bold, &italic, &bold_italic] {
            assert!(
                path.is_file(),
                "resolved font is missing: {}",
                path.display()
            );
        }
        assert_ne!(regular, bold);
        assert_ne!(regular, italic);
        assert_ne!(regular, bold_italic);
        assert_eq!(font_face_flags(&bold), Some((true, false)));
        assert_eq!(font_face_flags(&italic), Some((false, true)));
        assert_eq!(font_face_flags(&bold_italic), Some((true, true)));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn collections_only_catalog_face_zero_for_drawtext() -> Result<()> {
        let Some(directory) = system_fonts_directory() else {
            return Ok(());
        };
        let collection = ["cambria.ttc", "msgothic.ttc", "msyh.ttc"]
            .into_iter()
            .map(|name| directory.join(name))
            .find(|path| path.is_file());
        let Some(collection) = collection else {
            eprintln!("Skipped collection test: no font collection is installed");
            return Ok(());
        };
        let data = fs::read(&collection)?;
        if ttf_parser::fonts_in_collection(&data).unwrap_or(1) < 2 {
            eprintln!("Skipped collection test: collection has one face");
            return Ok(());
        }

        let entries = parse_font_file(&collection, FontScope::System);
        assert_eq!(
            entries.len(),
            1,
            "only the face drawtext opens may be cataloged"
        );

        let first_face = ttf_parser::Face::parse(&data, 0)?;
        let first_names = preferred_face_names(&first_face);
        let first_family = select_family(
            first_names.get(&1).map(String::as_str),
            first_names.get(&16).map(String::as_str),
            collection
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default(),
        );
        assert_eq!(entries[0].family, first_family);

        let second_face = ttf_parser::Face::parse(&data, 1)?;
        let second_names = preferred_face_names(&second_face);
        let second_family = select_family(
            second_names.get(&1).map(String::as_str),
            second_names.get(&16).map(String::as_str),
            collection
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default(),
        );
        if normalize_key(&second_family) != normalize_key(&first_family) {
            assert!(
                !entries
                    .iter()
                    .any(|entry| entry.family_key == normalize_key(&second_family)),
                "a nonzero collection face must not be advertised as selectable"
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_legacy_aliases_missing_fallback_and_per_user_scan() -> Result<()> {
        if installed_font_families().is_empty() {
            eprintln!("Skipped Windows alias test: no fonts are installed");
            return Ok(());
        }
        let segoe = resolve_font_file("Segoe UI", false, false)?;
        assert!(segoe.is_file());
        assert_eq!(
            resolve_font_file("Definitely Not An Installed Font", false, false)?,
            segoe
        );
        assert_eq!(
            resolve_font_file("MS Sans Serif", false, false)?,
            resolve_font_file("Microsoft Sans Serif", false, false)?
        );
        assert_eq!(
            resolve_font_file("Helvetica", false, false)?,
            resolve_font_file("Arial", false, false)?
        );

        let Some(system_directory) = system_fonts_directory() else {
            return Ok(());
        };
        let source = system_directory.join("segoeui.ttf");
        if !source.is_file() {
            return Ok(());
        }
        let temporary = tempfile::tempdir()?;
        let user_directory = temporary.path().join("UserFonts");
        fs::create_dir_all(&user_directory)?;
        fs::copy(&source, user_directory.join("segoeui.ttf"))?;
        let catalog = build_catalog(
            &[
                (system_directory, FontScope::System),
                (user_directory.clone(), FontScope::PerUser),
            ],
            &[],
        );
        assert_eq!(
            catalog.resolve("Segoe UI", false, false),
            Some(user_directory.join("segoeui.ttf"))
        );
        Ok(())
    }

    #[cfg(windows)]
    fn font_face_flags(path: &Path) -> Option<(bool, bool)> {
        let data = fs::read(path).ok()?;
        let face = ttf_parser::Face::parse(&data, 0).ok()?;
        Some((face.is_bold(), face.is_italic()))
    }
}
