use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Storage {
    db: Connection,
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
        Ok(Self { db })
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
        Ok(())
    }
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
}
