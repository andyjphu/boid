use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::PathBuf,
};

/// Private, atomic records. One server owns a state directory at a time.
pub struct SessionStore {
    directory: Option<PathBuf>,
    _lock: Option<File>,
    archive_receipt_writer: std::sync::Mutex<()>,
    #[cfg(test)]
    memory_archives: std::sync::Mutex<std::collections::BTreeMap<String, (Vec<u8>, Vec<u8>)>>,
    #[cfg(test)]
    memory_receipts: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
}

impl SessionStore {
    #[cfg(test)]
    pub fn memory() -> Self {
        Self {
            directory: None,
            _lock: None,
            archive_receipt_writer: Default::default(),
            #[cfg(test)]
            memory_archives: Default::default(),
            #[cfg(test)]
            memory_receipts: Default::default(),
        }
    }

    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root).context("Cannot create Boid state directory")?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join("sessions.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!("Another Boid server owns this state directory.");
        }
        let directory = root.join("sessions");
        fs::create_dir_all(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            directory: Some(directory),
            _lock: Some(lock),
            archive_receipt_writer: Default::default(),
            #[cfg(test)]
            memory_archives: Default::default(),
            #[cfg(test)]
            memory_receipts: Default::default(),
        })
    }

    pub(crate) fn state_directory(&self) -> Option<PathBuf> {
        self.directory
            .as_ref()
            .map(|directory| directory.parent().unwrap().to_owned())
    }

    pub fn image_directory(&self) -> Option<PathBuf> {
        self.directory
            .as_ref()
            .map(|directory| directory.parent().unwrap().join("images"))
    }

    pub fn load_screens<T: DeserializeOwned + Default>(&self) -> Result<T> {
        let Some(directory) = &self.directory else {
            return Ok(T::default());
        };
        let path = directory.parent().unwrap().join("screens.json");
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("Cannot read screen assignments; original retained"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(error) => Err(error.into()),
        }
    }
    pub fn save_screens<T: Serialize>(&self, screens: &T) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let root = directory.parent().unwrap();
        let mut temporary = tempfile::NamedTempFile::new_in(root)?;
        temporary.write_all(&serde_json::to_vec(screens)?)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(root.join("screens.json"))
            .map_err(|e| e.error)?;
        File::open(root)?.sync_all()?;
        Ok(())
    }

    pub fn load<T: DeserializeOwned>(&self) -> Result<Vec<T>> {
        let Some(directory) = &self.directory else {
            return Ok(vec![]);
        };
        let mut records = Vec::new();
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let record = serde_json::from_slice(&fs::read(&path)?).with_context(|| {
                format!(
                    "Cannot read session record {}; original retained",
                    path.display()
                )
            })?;
            records.push(record);
        }
        Ok(records)
    }

    fn skill_snapshot_path(&self, id: &str) -> Result<PathBuf> {
        if id.len() != 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            bail!("Invalid skill snapshot identity");
        }
        let sessions = self
            .directory
            .as_ref()
            .context("Skill snapshot requires durable storage")?;
        Ok(sessions
            .parent()
            .context("State directory has no parent")?
            .join("skill-snapshots")
            .join(format!("{id}.json")))
    }

    pub fn save_skills(&self, skills: &crate::skills::Skills) -> Result<Option<String>> {
        if self.directory.is_none() {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(skills)?;
        let id = format!("{:x}", Sha256::digest(&bytes));
        let path = self.skill_snapshot_path(&id)?;
        let directory = path.parent().unwrap();
        fs::create_dir_all(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        // Persist the new directory before any session can refer to its contents.
        File::open(directory.parent().unwrap())?.sync_all()?;
        if path.exists() {
            if fs::read(&path)? != bytes {
                bail!("Skill snapshot {id} is corrupt; original retained");
            }
            File::open(directory)?.sync_all()?;
            return Ok(Some(id));
        }
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(&path) {
            Ok(_) => (),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if fs::read(&path)? != bytes {
                    bail!("Skill snapshot {id} is corrupt; original retained");
                }
            }
            Err(error) => return Err(error.error.into()),
        }
        File::open(directory)?.sync_all()?;
        Ok(Some(id))
    }

    pub fn load_skills(&self, id: &str) -> Result<crate::skills::Skills> {
        let path = self.skill_snapshot_path(id)?;
        let bytes = fs::read(&path).with_context(|| {
            format!(
                "Cannot read skill snapshot {}; session retained",
                path.display()
            )
        })?;
        if format!("{:x}", Sha256::digest(&bytes)) != id {
            bail!("Skill snapshot {id} is corrupt; original retained");
        }
        serde_json::from_slice(&bytes).context("Invalid skill snapshot; original retained")
    }

    pub fn backup(&self, id: &str) -> Result<()> {
        self.backup_named(id, "before-v9")
    }
    pub fn backup_before_questions(&self, id: &str) -> Result<()> {
        self.backup_named(id, "before-prompt-user")
    }
    pub fn backup_before_diagnostics_suspension(&self, id: &str) -> Result<()> {
        self.backup_named(id, "before-diagnostics-suspension")
    }
    pub fn backup_before_incremental(&self, id: &str) -> Result<()> {
        self.backup_named(id, "before-incremental")?;
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let source = directory.join(format!("{id}.stream"));
        if source.try_exists()? {
            let backup = directory.join(format!("{id}.before-incremental-stream"));
            if backup.try_exists()? {
                if archive::digest(&backup)? != archive::digest(&source)? {
                    bail!("Incremental stream backup differs; original retained");
                }
            } else {
                let mut file = tempfile::NamedTempFile::new_in(directory)?;
                std::io::copy(&mut File::open(&source)?, &mut file)?;
                file.as_file().sync_all()?;
                file.persist_noclobber(backup).map_err(|e| e.error)?;
                File::open(directory)?.sync_all()?;
            }
        }
        Ok(())
    }
    fn backup_named(&self, id: &str, suffix: &str) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        if uuid::Uuid::parse_str(id).is_err() {
            bail!("Invalid session ID.");
        }
        let source = directory.join(format!("{id}.json"));
        if !source.exists() {
            return Ok(());
        }
        let backup = directory.join(format!("{id}.{suffix}"));
        if backup.exists() {
            if matches!(
                suffix,
                "before-diagnostics-suspension" | "before-incremental"
            ) && archive::digest(&backup)? != archive::digest(&source)?
            {
                bail!(
                    "Diagnostics preservation backup differs; original retained: {}",
                    source.display()
                );
            }
            return Ok(());
        }
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        // Bounded copying: a large legacy diagnostics payload must not create
        // another full-file allocation during recovery.
        std::io::copy(&mut File::open(&source)?, &mut temporary)?;
        if matches!(
            suffix,
            "before-diagnostics-suspension" | "before-incremental"
        ) && archive::digest(temporary.path())? != archive::digest(&source)?
        {
            bail!("Diagnostics preservation verification failed; original retained");
        }
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(&backup).map_err(|e| e.error)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }
    pub fn archive_context<T: Serialize>(&self, id: &str, attempt: u64, record: &T) -> Result<()> {
        self.archive_record(id, "compactions", &attempt.to_string(), record)
    }
    pub fn archive_clear<T: Serialize>(&self, id: &str, command: &str, record: &T) -> Result<()> {
        uuid::Uuid::parse_str(command).context("Invalid clear command ID.")?;
        self.archive_record(id, "clears", command, record)
    }
    fn archive_record<T: Serialize>(
        &self,
        id: &str,
        kind: &str,
        suffix: &str,
        record: &T,
    ) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        if uuid::Uuid::parse_str(id).is_err() {
            bail!("Invalid session ID.");
        }
        let archive = directory.join(kind);
        fs::create_dir_all(&archive)?;
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o700))?;
        File::open(directory)?.sync_all()?;
        let mut temporary = tempfile::NamedTempFile::new_in(&archive)?;
        temporary.write_all(&serde_json::to_vec(record)?)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(archive.join(format!("{id}-{suffix}.json")))
            .map_err(|e| e.error)?;
        File::open(archive)?.sync_all()?;
        Ok(())
    }
    pub fn save<T: Serialize>(&self, id: &str, record: &T) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        if uuid::Uuid::parse_str(id).is_err() {
            bail!("Invalid persisted session ID.");
        }
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        // JSON serialization makes many tiny writes unless buffered, which is
        // costly on cross-VM bind mounts. Keep the same durable commit below.
        let mut bytes = serde_json::to_vec(record)?;
        bytes.push(b'\n');
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(directory.join(format!("{id}.json")))
            .map_err(|e| e.error)
            .context("Cannot commit session record")?;
        File::open(directory)?.sync_all()?;
        // The checkpoint is already durable. Journal cleanup must not turn
        // that committed transition into a reported failure. Recovery skips
        // retained deltas at or below the checkpoint's stream sequence.
        let _ = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(directory.join(format!("{id}.stream")))
            .and_then(|file| file.sync_all());
        Ok(())
    }

    pub fn append<T: Serialize>(&self, id: &str, delta: &T) -> Result<()> {
        self.append_batch(id, std::slice::from_ref(delta))
    }

    pub fn append_batch<T: Serialize>(&self, id: &str, deltas: &[T]) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(directory.join(format!("{id}.stream")))?;
        let mut bytes = Vec::new();
        for delta in deltas {
            serde_json::to_writer(&mut bytes, delta)?;
            bytes.push(b'\n');
        }
        file.write_all(&bytes)?;
        file.sync_data()?;
        Ok(())
    }

    pub fn deltas<T: DeserializeOwned>(&self, id: &str) -> Result<Vec<T>> {
        let Some(directory) = &self.directory else {
            return Ok(vec![]);
        };
        let path = directory.join(format!("{id}.stream"));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let mut deltas = vec![];
        // Only the last incomplete append can be discarded after a crash.
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if line.last() != Some(&b'\n') {
                break;
            }
            deltas.push(serde_json::from_slice(line).with_context(|| {
                format!(
                    "Invalid stream record {}; original retained",
                    path.display()
                )
            })?);
        }
        Ok(deltas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_journal_preserves_complete_records_before_torn_tail() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::open(root.path().into()).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let records = [
            serde_json::json!({"seq":1,"text":"first\n"}),
            serde_json::json!({"seq":2,"text":"🦉"}),
        ];
        store.append_batch(&id, &records).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(root.path().join("sessions").join(format!("{id}.stream")))
            .unwrap();
        f.write_all(b"{\"seq\":3").unwrap();
        f.sync_data().unwrap();
        assert_eq!(store.deltas::<serde_json::Value>(&id).unwrap(), records);
    }

    #[test]
    fn backup_failure_does_not_publish_and_retry_preserves_original() {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::open(root.path().into()).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let source = root.path().join("sessions").join(format!("{id}.json"));
        let backup = source.with_extension("before-v9");
        // A source read failure used to leave an empty, apparently valid backup.
        fs::create_dir(&source).unwrap();
        assert!(store.backup(&id).is_err());
        assert!(!backup.exists());
        fs::remove_dir(&source).unwrap();
        let original = b"{\"version\":2}";
        fs::write(&source, original).unwrap();
        store.backup(&id).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::write(&source, b"{\"version\":3}").unwrap();
        store.backup(&id).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
    }
}

#[path = "session_archive.rs"]
mod archive;

#[path = "session_journal.rs"]
mod journal;

#[path = "session_trace.rs"]
mod trace;
