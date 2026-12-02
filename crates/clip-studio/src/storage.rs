use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One row of the `drafts` table, before it is parsed into a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredDraft {
    pub recording_id: String,
    /// The serialized project JSON.
    pub data: String,
    /// Unix time in seconds when the draft was written.
    pub updated_at: i64,
}

pub struct Storage {
    db: Connection,
    root: PathBuf,
    /// Bumped on every draft write in this process. The Projects view uses it
    /// to invalidate its cached summaries without polling the database.
    drafts_generation: Cell<u64>,
}

impl Storage {
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root).context("Create the Clip Studio data directory")?;
        let db = Connection::open(root.join("studio.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS preferences (
                 name TEXT PRIMARY KEY,
                 data TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS drafts (
                 recording_id TEXT PRIMARY KEY,
                 data TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );",
        )?;
        Ok(Self {
            db,
            root: root.to_path_buf(),
            drafts_generation: Cell::new(0),
        })
    }

    /// The application data directory this storage belongs to.
    pub fn data_dir(&self) -> &Path {
        &self.root
    }

    /// Changes whenever this process writes or deletes a draft. Useful as a
    /// cache key for draft-derived data.
    pub fn drafts_generation(&self) -> u64 {
        self.drafts_generation.get()
    }

    pub fn load_preferences<T: DeserializeOwned + Default>(&self) -> Result<T> {
        self.db
            .query_row(
                "SELECT data FROM preferences WHERE name = 'studio'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map_or_else(
                || Ok(T::default()),
                |json| serde_json::from_str(&json).context("Read Clip Studio settings"),
            )
    }

    pub fn save_preferences(&self, preferences: &impl Serialize) -> Result<()> {
        self.db.execute(
            "INSERT INTO preferences (name, data) VALUES ('studio', ?1)
             ON CONFLICT(name) DO UPDATE SET data = excluded.data",
            [serde_json::to_string(preferences)?],
        )?;
        Ok(())
    }

    pub fn load_draft<T: DeserializeOwned>(&self, recording_id: &str) -> Result<Option<T>> {
        self.db
            .query_row(
                "SELECT data FROM drafts WHERE recording_id = ?1",
                [recording_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|json| serde_json::from_str(&json).context("Read Clip Studio draft"))
            .transpose()
    }

    pub fn save_draft(&self, recording_id: &str, draft: &impl Serialize) -> Result<()> {
        ensure!(!recording_id.is_empty(), "A draft needs a recording ID");
        self.db.execute(
            "INSERT INTO drafts (recording_id, data, updated_at)
             VALUES (?1, ?2, unixepoch())
             ON CONFLICT(recording_id) DO UPDATE SET
                 data = excluded.data, updated_at = excluded.updated_at",
            params![recording_id, serde_json::to_string(draft)?],
        )?;
        self.drafts_generation.set(self.drafts_generation.get() + 1);
        Ok(())
    }

    /// Every saved draft, newest first. Parsing is left to the caller so a
    /// single corrupt row cannot fail a whole listing.
    pub fn list_drafts(&self) -> Result<Vec<StoredDraft>> {
        let mut statement = self.db.prepare(
            "SELECT recording_id, data, updated_at
             FROM drafts ORDER BY updated_at DESC, recording_id ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(StoredDraft {
                recording_id: row.get(0)?,
                data: row.get(1)?,
                updated_at: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Read saved Clip Studio edits")
    }

    /// Deletes one saved draft. Returns whether a row was actually removed.
    /// Recording files, exports and every other draft are never touched.
    pub fn delete_draft(&self, recording_id: &str) -> Result<bool> {
        let removed = self
            .db
            .execute("DELETE FROM drafts WHERE recording_id = ?1", [recording_id])?;
        if removed > 0 {
            self.drafts_generation.set(self.drafts_generation.get() + 1);
        }
        Ok(removed > 0)
    }

    /// Cheap existence check used by the Library context menu.
    pub fn has_draft(&self, recording_id: &str) -> Result<bool> {
        let found: Option<i64> = self
            .db
            .query_row(
                "SELECT 1 FROM drafts WHERE recording_id = ?1",
                [recording_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    // W1 (library worker) addition: the single agreed cross-worker method.
    /// Rewrites every saved-draft string value equal to `old` (typically
    /// `Segment::path`) to `new`. Unrelated values are left untouched and
    /// corrupt rows are skipped. Returns the number of drafts updated.
    pub fn rewrite_source_path(&self, old: &Path, new: &Path) -> Result<usize> {
        let mut statement = self
            .db
            .prepare("SELECT recording_id, data FROM drafts ORDER BY recording_id")?;
        let drafts = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);

        let replacement = new.to_string_lossy().into_owned();
        let mut updated = 0;
        for (recording_id, data) in drafts {
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&data) else {
                continue;
            };
            if rewrite_path_value(&mut value, old, &replacement) {
                self.db.execute(
                    "UPDATE drafts SET data = ?2, updated_at = unixepoch()
                     WHERE recording_id = ?1",
                    params![recording_id, serde_json::to_string(&value)?],
                )?;
                updated += 1;
            }
        }
        if updated > 0 {
            self.drafts_generation.set(self.drafts_generation.get() + 1);
        }
        Ok(updated)
    }
}

fn rewrite_path_value(value: &mut serde_json::Value, old: &Path, new: &str) -> bool {
    match value {
        serde_json::Value::String(text) => {
            if same_source_path(text, old) {
                *text = new.to_owned();
                true
            } else {
                false
            }
        }
        // Every element must be visited (no short-circuit): all references to
        // the old path are rewritten, not just the first.
        serde_json::Value::Array(items) => items
            .iter_mut()
            .map(|item| rewrite_path_value(item, old, new))
            .fold(false, |changed, rewritten| changed | rewritten),
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .map(|item| rewrite_path_value(item, old, new))
            .fold(false, |changed, rewritten| changed | rewritten),
        _ => false,
    }
}

fn same_source_path(text: &str, path: &Path) -> bool {
    fn clean(value: &str) -> String {
        let value = value
            .strip_prefix("\\\\?\\UNC\\")
            .map(|rest| format!("\\\\{rest}"))
            .or_else(|| value.strip_prefix("\\\\?\\").map(str::to_owned))
            .unwrap_or_else(|| value.to_owned());
        value
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    clean(text) == clean(&path.to_string_lossy())
}

#[derive(Clone, Debug)]
pub struct MediaTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub mpv: PathBuf,
}

impl MediaTools {
    pub fn packaged() -> Result<Self> {
        let executable = std::env::current_exe().context("Find Clip Studio executable")?;
        let directory = executable
            .parent()
            .context("Find Clip Studio installation")?;
        Ok(Self::from_directory(&directory.join("media")))
    }

    pub fn from_directory(directory: &Path) -> Self {
        Self {
            ffmpeg: directory.join("ffmpeg.exe"),
            ffprobe: directory.join("ffprobe.exe"),
            mpv: directory.join("mpv.exe"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_survives_reopen_and_updates_are_per_recording() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let storage = Storage::open(folder.path())?;
        assert_eq!(storage.load_preferences::<Vec<u64>>()?, Vec::<u64>::new());
        storage.save_preferences(&vec![1, 2])?;
        storage.save_draft("a", &"first")?;
        storage.save_draft("b", &"other")?;
        storage.save_draft("a", &"updated")?;
        drop(storage);
        let storage = Storage::open(folder.path())?;
        assert_eq!(storage.load_preferences::<Vec<u64>>()?, vec![1, 2]);
        assert_eq!(
            storage.load_draft::<String>("a")?.as_deref(),
            Some("updated")
        );
        assert_eq!(storage.load_draft::<String>("b")?.as_deref(), Some("other"));
        assert_eq!(storage.load_draft::<String>("c")?, None);
        Ok(())
    }

    #[test]
    fn drafts_can_be_listed_and_deleted_without_touching_other_rows() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let storage = Storage::open(folder.path())?;
        let before = storage.drafts_generation();
        storage.save_draft("a", &"first")?;
        storage.save_draft("b", &"second")?;
        assert!(storage.has_draft("a")?);
        assert!(!storage.has_draft("missing")?);

        let drafts = storage.list_drafts()?;
        assert_eq!(drafts.len(), 2);
        assert!(drafts.iter().any(|draft| draft.recording_id == "a"));
        assert!(drafts.iter().any(|draft| draft.recording_id == "b"));
        assert!(drafts.iter().all(|draft| draft.updated_at > 0));

        assert!(storage.delete_draft("a")?);
        assert!(!storage.delete_draft("a")?);
        assert!(!storage.has_draft("a")?);
        assert_eq!(
            storage.load_draft::<String>("b")?.as_deref(),
            Some("second")
        );
        assert_eq!(storage.list_drafts()?.len(), 1);
        assert!(storage.drafts_generation() > before);
        Ok(())
    }
}
