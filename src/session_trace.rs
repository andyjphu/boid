//! Private, append-only projection of the authoritative session journal.
//! A complete JSON row is the commit boundary; recovery discards only a torn
//! trailing row, retaining its bytes separately for inspection.
use super::*;
use std::io::{Read, Seek, SeekFrom};

impl SessionStore {
    pub(crate) fn trace_path(&self, id: &str) -> Result<Option<PathBuf>> {
        uuid::Uuid::parse_str(id).context("Invalid trace session ID")?;
        Ok(self.directory.as_ref().map(|d| d.join(format!("{id}.trace.jsonl"))))
    }

    pub(crate) fn trace_cursor(&self, id: &str) -> Result<Option<u64>> {
        let Some(path) = self.trace_path(id)? else { return Ok(None) };
        let mut file = match OpenOptions::new().read(true).write(true)
            .custom_flags(libc::O_NOFOLLOW).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let length = file.metadata()?.len();
        if length == 0 { return Ok(None) }
        let mut end = length;
        let mut buffer = [0; 8192];
        // Locate the last complete row without scanning the entire lifetime trace.
        while end > 0 {
            let from = end.saturating_sub(buffer.len() as u64);
            file.seek(SeekFrom::Start(from))?;
            let count = (end - from) as usize;
            file.read_exact(&mut buffer[..count])?;
            if let Some(i) = buffer[..count].iter().rposition(|b| *b == b'\n') {
                let complete = from + i as u64 + 1;
                if complete != length {
                    // Keep torn bytes, not a false completed event.
                    file.seek(SeekFrom::Start(complete))?;
                    let mut tail = Vec::new();
                    file.read_to_end(&mut tail)?;
                    let backup = path.with_extension(format!("torn-{}", uuid::Uuid::new_v4()));
                    let mut retained = OpenOptions::new().write(true).create_new(true)
                        .mode(0o600).open(backup)?;
                    retained.write_all(&tail)?;
                    retained.sync_all()?;
                    File::open(path.parent().unwrap())?.sync_all()?;
                    file.set_len(complete)?;
                    file.sync_all()?;
                }
                // Read the last row by scanning backwards for its opening boundary.
                let mut start = complete - 1;
                while start > 0 {
                    let from = start.saturating_sub(buffer.len() as u64);
                    file.seek(SeekFrom::Start(from))?;
                    let count = (start - from) as usize;
                    file.read_exact(&mut buffer[..count])?;
                    if let Some(i) = buffer[..count].iter().rposition(|b| *b == b'\n') {
                        start = from + i as u64 + 1;
                        break;
                    }
                    start = from;
                }
                file.seek(SeekFrom::Start(start))?;
                let mut row = vec![0; (complete - start) as usize];
                file.read_exact(&mut row)?;
                let value: serde_json::Value = serde_json::from_slice(&row)
                    .context("Invalid complete conversation trace row; original retained")?;
                return Ok(Some(value.get("journal_seq").and_then(|v| v.as_u64())
                    .context("Conversation trace row lacks journal_seq; original retained")?));
            }
            end = from;
        }
        // A crash during the very first row leaves no committed history.
        // Retain the torn bytes, then permit a snapshot from authoritative state.
        file.seek(SeekFrom::Start(0))?;
        let mut torn = Vec::new();
        file.read_to_end(&mut torn)?;
        let backup = path.with_extension(format!("torn-{}", uuid::Uuid::new_v4()));
        let mut retained = OpenOptions::new().write(true).create_new(true)
            .mode(0o600).open(backup)?;
        retained.write_all(&torn)?;
        retained.sync_all()?;
        File::open(path.parent().unwrap())?.sync_all()?;
        file.set_len(0)?;
        file.sync_all()?;
        Ok(None)
    }

    // Provider observations share journal order but do not advance journal_seq.
    // They are auxiliary: a crash before the sidecar append can lose this row.
    pub(crate) fn append_trace_observation(&self, id: &str, seq: u64,
                                            row: &serde_json::Value) -> Result<()> {
        let Some(path) = self.trace_path(id)? else { return Ok(()) };
        if self.trace_cursor(id)? != Some(seq) {
            bail!("Conversation trace is missing a provider-observation boundary at {seq}");
        }
        let mut file = OpenOptions::new().append(true)
            .custom_flags(libc::O_NOFOLLOW).open(path)?;
        serde_json::to_writer(&mut file, row)?;
        file.write_all(b"\n")?;
        Ok(())
    }

    pub(crate) fn flush_trace(&self, id: &str) -> Result<()> {
        if let Some(path) = self.trace_path(id)? {
            OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW)
                .open(path)?.sync_data()?;
        }
        Ok(())
    }

    pub(crate) fn append_trace(&self, id: &str, base: Option<u64>, seq: u64,
                                row: &serde_json::Value) -> Result<()> {
        let Some(path) = self.trace_path(id)? else { return Ok(()) };
        let cursor = self.trace_cursor(id)?;
        if cursor.is_some_and(|last| last >= seq) { return Ok(()) }
        if let Some(base) = base {
            if cursor != Some(base) {
                bail!("Conversation trace sequence gap: previous {cursor:?}, expected {base}; original retained");
            }
        } else if cursor.is_some() {
            bail!("Conversation trace already exists; snapshot cannot overwrite it");
        }
        let existed = path.try_exists()?;
        let mut file = OpenOptions::new().append(true).create(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW).open(&path)?;
        serde_json::to_writer(&mut file, row)?;
        file.write_all(b"\n")?;
        // The authoritative journal is durable; flush this projection before
        // journal rotation/archival, not on every streamed token.
        if !existed { File::open(path.parent().unwrap())?.sync_all()?; }
        Ok(())
    }
}

impl SessionStore {
    pub(crate) fn trace_status_path(&self, id: &str) -> Result<Option<PathBuf>> {
        uuid::Uuid::parse_str(id).context("Invalid trace session ID")?;
        Ok(self.directory.as_ref().map(|d| d.join(format!("{id}.trace-status"))))
    }
    pub(crate) fn mark_trace_status(&self, id: &str, status: &str, seq: u64) -> Result<()> {
        let Some(path) = self.trace_status_path(id)? else { return Ok(()) };
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer(&mut file, &serde_json::json!({
            "schema":"boid.trace-status.v1", "status":status, "at_or_before_journal_seq":seq
        }))?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|e| e.error)?;
        File::open(self.directory.as_ref().unwrap())?.sync_all()?;
        Ok(())
    }
    pub(crate) fn trace_status(&self, id: &str) -> Result<Option<String>> {
        let Some(path) = self.trace_status_path(id)? else { return Ok(None) };
        let content = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let value: serde_json::Value = serde_json::from_slice(&content)?;
        Ok(Some(value.get("status").and_then(|value| value.as_str())
            .context("Invalid conversation trace status")?.into()))
    }
}
