use crate::runtime::Hub as Catalog;
use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::Response,
    routing::{delete, get},
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;

const REPLAY_BYTES: usize = 512 * 1024;

fn executable(path: &FsPath) -> bool {
    fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn find_on_path(name: &OsStr, path: Option<&OsStr>, server_cwd: &FsPath) -> Option<PathBuf> {
    std::env::split_paths(path.unwrap_or(OsStr::new(""))).find_map(|dir| {
        let candidate = server_cwd.join(dir).join(name);
        executable(&candidate)
            .then(|| fs::canonicalize(candidate).ok())
            .flatten()
    })
}

// None retains portable-pty's existing shell choice when zsh is not installed.
fn terminal_shell(
    explicit: Option<&OsStr>,
    path: Option<&OsStr>,
    server_cwd: &FsPath,
) -> anyhow::Result<Option<PathBuf>> {
    if let Some(shell) = explicit {
        anyhow::ensure!(!shell.is_empty(), "BOID_TERMINAL_SHELL must not be empty.");
        let shell_path = FsPath::new(shell);
        let chosen = if shell_path.components().count() == 1 {
            find_on_path(shell, path, server_cwd)
        } else if shell_path.is_absolute() && executable(shell_path) {
            Some(shell_path.to_path_buf())
        } else {
            None
        };
        return chosen.map(Some).ok_or_else(|| {
            anyhow::anyhow!(
                "BOID_TERMINAL_SHELL must name a login-compatible shell on PATH or an absolute shell path."
            )
        });
    }
    Ok(find_on_path(OsStr::new("zsh"), path, server_cwd))
}

type Error = (StatusCode, String);

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[test]
    fn zsh_default_explicit_override_and_missing_zsh_fallback() {
        let bin = tempfile::tempdir().unwrap();
        let zsh = bin.path().join("zsh");
        let bash = bin.path().join("bash");
        for shell in [&zsh, &bash] {
            fs::write(shell, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(shell, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = bin.path().as_os_str();
        assert_eq!(terminal_shell(None, Some(path), bin.path()).unwrap(), Some(zsh.clone()));
        assert_eq!(
            terminal_shell(Some(OsStr::new("bash")), Some(path), bin.path()).unwrap(),
            Some(bash.clone())
        );
        assert_eq!(
            terminal_shell(Some(bash.as_os_str()), None, bin.path()).unwrap(),
            Some(bash)
        );
        fs::remove_file(zsh).unwrap();
        assert_eq!(terminal_shell(None, Some(path), bin.path()).unwrap(), None);
        assert!(terminal_shell(Some(OsStr::new("zsh")), Some(path), bin.path()).is_err());
        assert!(terminal_shell(Some(OsStr::new("")), Some(path), bin.path()).is_err());
    }

    #[test]
    fn relative_path_resolves_before_terminal_changes_directory() {
        let server = tempfile::tempdir().unwrap();
        let terminal_cwd = tempfile::tempdir().unwrap();
        for (base, contents) in [
            (server.path(), b"server".as_slice()),
            (terminal_cwd.path(), b"terminal".as_slice()),
        ] {
            fs::create_dir(base.join("bin")).unwrap();
            let zsh = base.join("bin/zsh");
            fs::write(&zsh, contents).unwrap();
            fs::set_permissions(&zsh, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let chosen = terminal_shell(None, Some(OsStr::new("bin")), server.path())
            .unwrap()
            .unwrap();
        assert_eq!(chosen, server.path().join("bin/zsh"));
        assert!(chosen.is_absolute());
        assert_eq!(
            terminal_shell(Some(OsStr::new("zsh")), Some(OsStr::new("bin")), server.path())
                .unwrap(),
            Some(chosen.clone())
        );
        assert_ne!(chosen, terminal_cwd.path().join("bin/zsh"));
        assert_eq!(fs::read(chosen).unwrap(), b"server");
    }
}

#[derive(Clone)]
pub struct TerminalHub(Arc<Hub>);

struct Hub {
    cwd: PathBuf,
    closing: AtomicBool,
    next_number: AtomicU64,
    terminals: Mutex<BTreeMap<String, Arc<Terminal>>>,
    state_dir: PathBuf,
    catalog: Catalog,
}

struct Terminal {
    id: String,
    name: Mutex<String>,
    cwd: Mutex<String>,
    cwd_observed: AtomicBool,
    running: AtomicBool,
    output_done: AtomicBool,
    closed: AtomicBool,
    live: Mutex<Option<Arc<LivePty>>>,
    output: Mutex<Output>,
    status: Mutex<String>,
    archived: AtomicBool,
    journal: Mutex<Journal>,
    catalog: Catalog,
    persistence_error: Mutex<Option<String>>,
}

struct LivePty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
}

struct Output {
    history: VecDeque<TerminalEvent>,
    bytes: usize,
    dropped: usize,
    initial_size: PtySize,
    controller: Option<String>,
    tx: broadcast::Sender<TerminalEvent>,
}

#[derive(Clone)]
enum TerminalEvent {
    Data(Vec<u8>),
    Resize(PtySize),
    Control(String),
    Name(String),
}

impl TerminalEvent {
    fn cost(&self) -> usize {
        match self {
            Self::Data(bytes) => bytes.len(),
            _ => 32,
        }
    }

    fn message(self) -> Message {
        match self {
            Self::Data(bytes) => Message::Binary(bytes.into()),
            Self::Resize(size) => Message::Text(
                serde_json::json!({"type":"resize", "cols":size.cols, "rows":size.rows})
                    .to_string()
                    .into(),
            ),
            Self::Control(id) => Message::Text(
                serde_json::json!({"type":"control", "id":id})
                    .to_string()
                    .into(),
            ),
            Self::Name(name) => Message::Text(
                serde_json::json!({"type":"name", "name":name})
                    .to_string()
                    .into(),
            ),
        }
    }
}

fn marker(kind: &str) -> Message {
    Message::Text(serde_json::json!({"type":kind}).to_string().into())
}

impl Output {
    fn publish(&mut self, event: TerminalEvent) {
        self.bytes += event.cost();
        self.history.push_back(event.clone());
        while self.bytes > REPLAY_BYTES {
            let Some(old) = self.history.pop_front() else {
                break;
            };
            self.bytes -= old.cost();
            match old {
                TerminalEvent::Resize(size) => self.initial_size = size,
                TerminalEvent::Data(bytes) => self.dropped += bytes.len(),
                TerminalEvent::Control(_) | TerminalEvent::Name(_) => {}
            }
        }
        let _ = self.tx.send(event);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Summary {
    id: String,
    #[serde(default)]
    name: String,
    cwd: String,
    #[serde(default)]
    cwd_observed: bool,
    running: bool,
    status: String,
    archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistence_error: Option<String>,
}

#[derive(Serialize, Deserialize)]
enum StoredEvent {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}
impl From<&TerminalEvent> for StoredEvent {
    fn from(event: &TerminalEvent) -> Self {
        match event {
            TerminalEvent::Data(data) => Self::Data(data.clone()),
            TerminalEvent::Resize(size) => Self::Resize {
                cols: size.cols,
                rows: size.rows,
            },
            TerminalEvent::Control(_) | TerminalEvent::Name(_) => {
                unreachable!("View control is not session history")
            }
        }
    }
}
impl StoredEvent {
    fn into_event(self) -> TerminalEvent {
        match self {
            Self::Data(data) => TerminalEvent::Data(data),
            Self::Resize { cols, rows } => TerminalEvent::Resize(PtySize {
                cols,
                rows,
                pixel_width: 0,
                pixel_height: 0,
            }),
        }
    }
}
#[derive(Serialize, Deserialize)]
enum Record {
    Format {
        version: u32,
    },
    Meta(Summary),
    Replay {
        cols: u16,
        rows: u16,
        dropped: usize,
    },
    Event(StoredEvent),
}
struct Journal {
    path: PathBuf,
    file: File,
    bytes: u64,
    repair_required: bool,
}
impl Journal {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            bytes,
            repair_required: false,
        })
    }
    fn append(&mut self, record: &Record) -> std::io::Result<()> {
        self.append_with(record, |file, bytes| file.write_all(bytes))
    }

    fn append_with(
        &mut self,
        record: &Record,
        write: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.repair_tail()?;
        let mut bytes = serde_json::to_vec(record)?;
        bytes.push(b'\n');
        if let Err(error) = write(&mut self.file, &bytes) {
            // write_all can fail after writing a prefix. Never let a later
            // record turn that prefix into a malformed complete JSONL line.
            self.repair_required = true;
            return match self.repair_tail() {
                Ok(()) => Err(error),
                Err(rollback) => Err(std::io::Error::new(
                    error.kind(),
                    format!("{error}; incomplete terminal record rollback failed: {rollback}"),
                )),
            };
        }
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    fn repair_tail(&mut self) -> std::io::Result<()> {
        if self.repair_required {
            self.file.set_len(self.bytes)?;
            self.file.sync_data()?;
            self.repair_required = false;
        }
        Ok(())
    }
    fn compact(&mut self, meta: &Summary, output: &Output) -> std::io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        let mut bytes = Vec::new();
        for record in [
            Record::Format { version: 1 },
            Record::Meta(meta.clone()),
            Record::Replay {
                cols: output.initial_size.cols,
                rows: output.initial_size.rows,
                dropped: output.dropped,
            },
        ] {
            serde_json::to_writer(&mut bytes, &record)?;
            bytes.push(b'\n');
        }
        for event in &output.history {
            if matches!(event, TerminalEvent::Control(_) | TerminalEvent::Name(_)) {
                continue;
            }
            serde_json::to_writer(&mut bytes, &Record::Event(StoredEvent::from(event)))?;
            bytes.push(b'\n');
        }
        // Serialize in memory: JSON byte arrays otherwise cause a filesystem
        // write per number/delimiter, which stalls cross-VM bind mounts.
        temporary.write_all(&bytes)?;
        // The live PTY reader also calls compact(). Syncing here stalls PTY
        // output on cross-VM filesystems; explicit checkpoints sync below.
        temporary.persist(&self.path).map_err(|error| error.error)?;
        self.file = OpenOptions::new().append(true).open(&self.path)?;
        self.bytes = self.file.metadata()?.len();
        self.repair_required = false;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    cwd: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Input { data: String },
    Resize { cols: u16, rows: u16 },
    Control,
}

impl TerminalHub {
    pub fn open(cwd: PathBuf, state_dir: PathBuf, catalog: Catalog) -> anyhow::Result<Self> {
        let state_dir = state_dir.join("terminals");
        fs::create_dir_all(&state_dir)?;
        let mut terminals = BTreeMap::new();
        for entry in fs::read_dir(&state_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let terminal = Terminal::restore(path, catalog.clone())?;
            catalog.terminal_upsert(serde_json::to_value(terminal.summary())?);
            terminals.insert(terminal.id.clone(), terminal);
        }
        let next_number = terminals
            .values()
            .filter_map(|t| {
                t.name
                    .lock()
                    .unwrap()
                    .strip_prefix("#")
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .max()
            .unwrap_or(0)
            .max(terminals.len() as u64)
            .saturating_add(1);
        Ok(Self(Arc::new(Hub {
            cwd,
            closing: AtomicBool::new(false),
            next_number: AtomicU64::new(next_number),
            terminals: Mutex::new(terminals),
            state_dir,
            catalog,
        })))
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/api/terminals", get(list).post(create))
            .route("/api/terminals/{id}", delete(close).patch(rename))
            .route("/api/terminals/{id}/ws", get(connect))
            .with_state(self.clone())
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.0.closing.store(true, Ordering::SeqCst);
        let terminals = std::mem::take(&mut *self.0.terminals.lock().unwrap());
        tokio::task::spawn_blocking(move || {
            let mut failure = None;
            for terminal in terminals.into_values() {
                if let Err(error) = terminal.close() {
                    failure = Some(error);
                }
            }
            match failure {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
        .await?
    }

    fn find(&self, id: &str) -> Result<Arc<Terminal>, Error> {
        self.0
            .terminals
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or((StatusCode::NOT_FOUND, "Terminal not found.".into()))
    }
}

impl Terminal {
    fn open(
        id: String,
        name: String,
        cwd: PathBuf,
        size: PtySize,
        path: PathBuf,
        catalog: Catalog,
    ) -> anyhow::Result<Arc<Self>> {
        let pair = native_pty_system().openpty(size)?;
        let explicit = std::env::var_os("BOID_TERMINAL_SHELL");
        let path_env: Option<OsString> = std::env::var_os("PATH");
        let shell = terminal_shell(
            explicit.as_deref(),
            path_env.as_deref(),
            &std::env::current_dir()?,
        )?;
        let mut command = if let Some(program) = shell {
            let mut command = CommandBuilder::new(program.clone());
            command.arg("-l");
            command.env("SHELL", program);
            command
        } else {
            eprintln!("zsh is unavailable on PATH; terminal uses the system default shell.");
            CommandBuilder::new_default_prog()
        };
        command.cwd(&cwd);
        command.env("TERM", "xterm-256color");
        command.env_remove("OPENAI_API_KEY");
        command.env_remove("BOID_TOKEN");
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let mut child = pair.slave.spawn_command(command)?;
        let journal = match Journal::open(path) {
            Ok(journal) => journal,
            Err(error) => {
                if let Some(pid) = child.process_id() {
                    kill_session_groups(pid as i32, pair.master.process_group_leader());
                } else {
                    let _ = child.kill();
                }
                let _ = child.wait();
                return Err(error.into());
            }
        };
        drop(pair.slave);
        let terminal = Arc::new(Self {
            id,
            name: Mutex::new(name),
            cwd: Mutex::new(cwd.to_string_lossy().into_owned()),
            cwd_observed: AtomicBool::new(false),
            running: AtomicBool::new(true),
            output_done: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            live: Mutex::new(Some(Arc::new(LivePty {
                master: Mutex::new(pair.master),
                writer: Mutex::new(writer),
                child: Mutex::new(child),
            }))),
            status: Mutex::new("running".into()),
            archived: AtomicBool::new(false),
            journal: Mutex::new(journal),
            catalog,
            persistence_error: Mutex::new(None),
            output: Mutex::new(Output {
                history: VecDeque::new(),
                bytes: 0,
                dropped: 0,
                initial_size: size,
                controller: None,
                tx: broadcast::channel(64).0,
            }),
        });
        if let Err(error) = terminal.checkpoint() {
            let _ = terminal.close();
            return Err(error);
        }
        let reading = terminal.clone();
        if let Err(error) = std::thread::Builder::new()
            .name(format!("{}-output", terminal.id))
            .stack_size(128 * 1024)
            .spawn(move || reading.read(reader))
        {
            let _ = terminal.close();
            return Err(error.into());
        }
        Ok(terminal)
    }

    fn summary(&self) -> Summary {
        Summary {
            id: self.id.clone(),
            name: self.name.lock().unwrap().clone(),
            cwd: self.cwd.lock().unwrap().clone(),
            cwd_observed: self.cwd_observed.load(Ordering::SeqCst),
            running: self.running.load(Ordering::SeqCst),
            status: self.status.lock().unwrap().clone(),
            archived: self.archived.load(Ordering::SeqCst),
            persistence_error: self.persistence_error.lock().unwrap().clone(),
        }
    }

    // The caller holds the unreaped child handle, so a reused PID cannot be
    // mistaken for this shell. Never infer cwd from terminal bytes or commands.
    fn observe_cwd(&self, pid: Option<u32>) {
        #[cfg(target_os = "linux")]
        let observed = pid.and_then(|pid| fs::read_link(format!("/proc/{pid}/cwd")).ok());
        #[cfg(target_os = "macos")]
        let observed = pid.and_then(macos_cwd);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let observed: Option<PathBuf> = {
            let _ = pid;
            None
        };
        let available = observed.is_some();
        let mut changed = self.cwd_observed.swap(available, Ordering::SeqCst) != available;
        if let Some(path) = observed {
            let path = path.to_string_lossy().into_owned();
            let mut cwd = self.cwd.lock().unwrap();
            if *cwd != path {
                *cwd = path;
                changed = true;
            }
        }
        if changed {
            if let Err(error) = self.checkpoint_metadata() {
                *self.persistence_error.lock().unwrap() = Some(error.to_string());
            }
            self.catalog
                .terminal_upsert(serde_json::to_value(self.summary()).unwrap());
        }
    }

    fn publish(&self, bytes: Vec<u8>) {
        self.publish_event(TerminalEvent::Data(bytes));
    }

    fn read(&self, mut reader: Box<dyn Read + Send>) {
        let mut bytes = [0; 8192];
        let Some(live) = self.live() else {
            return;
        };
        let descriptor = live.master.lock().unwrap().as_raw_fd();
        while !self.closed.load(Ordering::SeqCst) {
            if let Some(fd) = descriptor {
                // Poll lets explicit close release this reader even if a detached
                // child keeps the slave open. The master remains owned by self.
                let mut event = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut event, 1, 100) };
                if ready == 0 {
                    continue;
                }
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
            }
            match reader.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => self.publish(bytes[..count].to_vec()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.publish(format!("\r\n[Terminal read error: {error}]\r\n").into_bytes());
                    break;
                }
            }
        }
        self.output_done.store(true, Ordering::SeqCst);
    }

    fn attach(
        &self,
    ) -> (
        Vec<TerminalEvent>,
        broadcast::Receiver<TerminalEvent>,
        String,
    ) {
        let output = self.output.lock().unwrap();
        let mut replay = vec![TerminalEvent::Resize(output.initial_size)];
        if output.dropped > 0 {
            replay.push(TerminalEvent::Data(format!(
                "\r\n[Earlier terminal output omitted: {} bytes. Replaying the retained tail.]\r\n", output.dropped
            ).into_bytes()));
        }
        for event in &output.history {
            match (replay.last_mut(), event) {
                (Some(TerminalEvent::Data(buffer)), TerminalEvent::Data(bytes)) => {
                    buffer.extend(bytes)
                }
                _ => replay.push(event.clone()),
            }
        }
        (
            replay,
            output.tx.subscribe(),
            output.controller.clone().unwrap_or_default(),
        )
    }

    fn release_control(&self, client_id: &str) {
        let mut output = self.output.lock().unwrap();
        if output.controller.as_deref() == Some(client_id) {
            output.controller = None;
            let _ = output.tx.send(TerminalEvent::Control(String::new()));
        }
    }

    fn live(&self) -> Option<Arc<LivePty>> {
        self.live.lock().unwrap().clone()
    }

    fn close(&self) -> anyhow::Result<()> {
        let was_running = self.running.load(Ordering::SeqCst);
        if let Some(live) = self.live() {
            let mut child = live.child.lock().unwrap();
            if self.running.load(Ordering::SeqCst) {
                if let Some(pid) = child.process_id() {
                    if !shell_exited(pid)? {
                        self.observe_cwd(Some(pid));
                    }
                    let foreground = live.master.lock().unwrap().process_group_leader();
                    kill_session_groups(pid as i32, foreground);
                } else {
                    child.kill()?;
                }
                child.wait()?;
                // Publish this while the child lock is held: a waiting monitor
                // must not inspect the PID after wait has released its identity.
                self.running.store(false, Ordering::SeqCst);
            }
        }
        self.running.store(false, Ordering::SeqCst);
        self.closed.store(true, Ordering::SeqCst);
        self.live.lock().unwrap().take();
        if was_running {
            *self.status.lock().unwrap() = "ended".into();
        }
        self.checkpoint()?;
        self.catalog
            .terminal_upsert(serde_json::to_value(self.summary())?);
        Ok(())
    }

    fn checkpoint_metadata(&self) -> anyhow::Result<()> {
        // Metadata does not rewrite replay or hold the PTY output lock. Read the
        // current summary under the journal lock so concurrent updates cannot
        // append an older summary after a newer checkpoint.
        let mut journal = self.journal.lock().unwrap();
        journal.append(&Record::Meta(self.summary()))?;
        journal.file.sync_data()?;
        Ok(())
    }

    fn checkpoint(&self) -> anyhow::Result<()> {
        let output = self.output.lock().unwrap();
        let mut journal = self.journal.lock().unwrap();
        journal.compact(&self.summary(), &output)?;
        journal.file.sync_data()?;
        Ok(())
    }

    fn publish_event(&self, event: TerminalEvent) {
        let mut output = self.output.lock().unwrap();
        let result = {
            let mut journal = self.journal.lock().unwrap();
            let saved = journal.append(&Record::Event(StoredEvent::from(&event)));
            output.publish(event);
            saved.and_then(|_| {
                if journal.bytes > REPLAY_BYTES as u64 * 4 {
                    journal.compact(&self.summary(), &output)?;
                }
                Ok(())
            })
        };
        drop(output);
        if let Err(error) = result {
            *self.persistence_error.lock().unwrap() = Some(error.to_string());
            self.catalog
                .terminal_upsert(serde_json::to_value(self.summary()).unwrap());
        }
    }

    fn restore(path: PathBuf, catalog: Catalog) -> anyhow::Result<Arc<Self>> {
        let mut meta = None;
        let mut version = None;
        let mut output = Output {
            history: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            initial_size: PtySize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            controller: None,
            tx: broadcast::channel(64).0,
        };
        let mut reader = BufReader::new(File::open(&path)?);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                break;
            } // An interrupted append is not a complete record.
            match serde_json::from_slice::<Record>(&line)? {
                Record::Format { version: found } => version = Some(found),
                Record::Meta(summary) => meta = Some(summary),
                Record::Replay {
                    cols,
                    rows,
                    dropped,
                } => {
                    output.initial_size = PtySize {
                        cols,
                        rows,
                        pixel_width: 0,
                        pixel_height: 0,
                    };
                    output.dropped = dropped;
                }
                Record::Event(event) => output.publish(event.into_event()),
            }
        }
        if version != Some(1) {
            anyhow::bail!(
                "Unsupported terminal record version {:?}: {}",
                version,
                path.display()
            );
        }
        let mut meta = meta.ok_or_else(|| {
            anyhow::anyhow!("Terminal record has no metadata: {}", path.display())
        })?;
        if meta.running {
            meta.status = "interrupted".into();
        }
        let terminal = Arc::new(Self {
            name: Mutex::new(if meta.name.is_empty() {
                format!("Terminal {}", meta.id.trim_start_matches("term-"))
            } else {
                meta.name
            }),
            id: meta.id,
            cwd: Mutex::new(meta.cwd),
            cwd_observed: AtomicBool::new(meta.cwd_observed),
            running: AtomicBool::new(false),
            output_done: AtomicBool::new(true),
            closed: AtomicBool::new(true),
            live: Mutex::new(None),
            output: Mutex::new(output),
            status: Mutex::new(meta.status),
            archived: AtomicBool::new(meta.archived),
            journal: Mutex::new(Journal::open(path)?),
            catalog,
            persistence_error: Mutex::new(meta.persistence_error),
        });
        terminal.checkpoint()?;
        Ok(terminal)
    }
}

#[cfg(target_os = "macos")]
fn macos_cwd(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    // The typed buffer and exact returned size match the native libproc ABI.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .into_iter()
        .flatten()
        .map(|byte| byte as u8)
        .take_while(|byte| *byte != 0)
        .collect();
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(path)))
}

// Observe exit without reaping the session leader. Its PID pins the session
// identity until all ordinary job groups have received their termination signal.
fn shell_exited(pid: u32) -> std::io::Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_pids() -> Vec<i32> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; count as usize + 64];
    loop {
        let count = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if count <= 0 {
            return Vec::new();
        }
        if (count as usize) < pids.len() {
            pids.truncate(count as usize);
            return pids;
        }
        pids.resize(pids.len() * 2, 0);
    }
}

// portable-pty creates a new Unix session for this child. Keep its unreaped
// handle locked while identifying groups. Deliberately detached sessions are
// outside this ordinary terminal-job ownership boundary.
fn kill_session_groups(pid: i32, foreground: Option<i32>) {
    let mut groups = BTreeSet::new();
    if let Some(group) = foreground.filter(|group| *group > 1 && *group != pid) {
        groups.insert(group);
    }
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some((_, fields)) = stat.rsplit_once(") ") else {
                continue;
            };
            let fields: Vec<_> = fields.split_whitespace().take(4).collect();
            if fields.len() == 4 && fields[3].parse::<i32>() == Ok(pid) {
                if let Ok(group) = fields[2].parse::<i32>() {
                    if group > 1 && group != pid {
                        groups.insert(group);
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    let mut members = BTreeMap::new();
    #[cfg(target_os = "macos")]
    for member in macos_pids().into_iter().filter(|member| *member > 1) {
        let group = unsafe { libc::getpgid(member) };
        if group > 1 && group != pid && unsafe { libc::getsid(member) } == pid {
            groups.insert(group);
            members.insert(group, member);
        }
    }
    for group in groups {
        #[cfg(target_os = "macos")]
        {
            // Recheck the observed member rather than trusting a stale PGID.
            // The session leader remains unreaped throughout this snapshot.
            let member = members.get(&group).copied().unwrap_or(group);
            if unsafe { libc::getpgid(member) } != group || unsafe { libc::getsid(member) } != pid {
                continue;
            }
        }
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    if pid > 1 {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

fn size(cols: u16, rows: u16) -> Result<PtySize, Error> {
    if !(1..=500).contains(&cols) || !(1..=500).contains(&rows) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Terminal dimensions must be between 1 and 500.".into(),
        ));
    }
    Ok(PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    })
}

async fn list(State(hub): State<TerminalHub>) -> Json<Vec<Summary>> {
    Json(
        hub.0
            .terminals
            .lock()
            .unwrap()
            .values()
            .map(|t| t.summary())
            .collect(),
    )
}

#[derive(Deserialize, Default)]
struct ScreenQuery {
    screen: Option<u32>,
}
async fn create(
    State(hub): State<TerminalHub>,
    Query(query): Query<ScreenQuery>,
    Json(request): Json<Create>,
) -> Result<Json<Summary>, Error> {
    if let Some(screen) = query.screen {
        hub.0
            .catalog
            .validate_screen(screen)
            .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    }
    let size = size(request.cols.unwrap_or(80), request.rows.unwrap_or(24))?;
    let cwd = hub.0.cwd.join(request.cwd.unwrap_or_default());
    let cwd = crate::blocking::run(|| {
        let cwd = cwd
            .canonicalize()
            .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
        if !cwd.is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                "Terminal working directory must be a directory.".into(),
            ));
        }
        Ok(cwd)
    })?;
    let id = format!("term-{}", uuid::Uuid::new_v4());
    hub.0
        .catalog
        .reserve_terminal_screen(&id, query.screen)
        .map_err(internal)?;
    let name = format!("#{}", hub.0.next_number.fetch_add(1, Ordering::SeqCst));
    let path = hub.0.state_dir.join(format!("{id}.jsonl"));
    let catalog = hub.0.catalog.clone();
    let terminal = tokio::task::spawn_blocking(move || {
        let result = Terminal::open(id.clone(), name, cwd, size, path, catalog.clone());
        if result.is_err() {
            catalog.cancel_terminal_creation(&id);
        }
        result
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    {
        let mut terminals = hub.0.terminals.lock().unwrap();
        if hub.0.closing.load(Ordering::SeqCst) {
            drop(terminals);
            terminal.close().map_err(internal)?;
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is shutting down.".into(),
            ));
        }
        terminals.insert(terminal.id.clone(), terminal.clone());
    }
    hub.0
        .catalog
        .terminal_upsert(serde_json::to_value(terminal.summary()).map_err(internal)?);
    let monitoring = terminal.clone();
    tokio::spawn(async move {
        while monitoring.running.load(Ordering::SeqCst) {
            let polling = monitoring.clone();
            let poll = tokio::task::spawn_blocking(move || {
                let monitoring = polling;
                let outcome = {
                    let Some(live) = monitoring.live() else {
                        return;
                    };
                    let mut child = live.child.lock().unwrap();
                    if !monitoring.running.load(Ordering::SeqCst) {
                        return;
                    }
                    let exited = match child.process_id() {
                        Some(pid) => shell_exited(pid).and_then(|exited| {
                            if !exited {
                                return Ok(None);
                            }
                            let foreground = live.master.lock().unwrap().process_group_leader();
                            kill_session_groups(pid as i32, foreground);
                            child.wait().map(Some)
                        }),
                        None => child.try_wait(),
                    };
                    match exited {
                        Ok(Some(status)) => {
                            monitoring.running.store(false, Ordering::SeqCst);
                            Some(format!("\r\n[Shell exited: {status}]\r\n"))
                        }
                        Err(error) => Some(format!("\r\n[Shell status error: {error}]\r\n")),
                        Ok(None) => {
                            monitoring.observe_cwd(child.process_id());
                            None
                        }
                    }
                };
                if let Some(message) = outcome {
                    *monitoring.status.lock().unwrap() = "exited".into();
                    monitoring.running.store(false, Ordering::SeqCst);
                    monitoring.live.lock().unwrap().take();
                    monitoring.publish(message.into_bytes());
                    if let Err(error) = monitoring.checkpoint() {
                        *monitoring.persistence_error.lock().unwrap() = Some(error.to_string());
                    }
                    monitoring
                        .catalog
                        .terminal_upsert(serde_json::to_value(monitoring.summary()).unwrap());
                }
            })
            .await;
            if poll.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    Ok(Json(terminal.summary()))
}

async fn rename(
    State(hub): State<TerminalHub>,
    Path(id): Path<String>,
    Json(request): Json<Rename>,
) -> Result<Json<Summary>, Error> {
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Terminal name must contain 1 to 128 characters without control characters.".into(),
        ));
    }
    let terminal = hub.find(&id)?;
    *terminal.name.lock().unwrap() = name.to_owned();
    let saving = terminal.clone();
    tokio::task::spawn_blocking(move || saving.checkpoint_metadata())
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let summary = terminal.summary();
    terminal
        .catalog
        .terminal_upsert(serde_json::to_value(&summary).map_err(internal)?);
    let _ = terminal
        .output
        .lock()
        .unwrap()
        .tx
        .send(TerminalEvent::Name(name.to_owned()));
    Ok(Json(summary))
}

async fn close(
    State(hub): State<TerminalHub>,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    let terminal = hub.find(&id)?;
    tokio::task::spawn_blocking(move || {
        terminal.close()?;
        terminal.archived.store(true, Ordering::SeqCst);
        terminal.checkpoint()?;
        terminal
            .catalog
            .terminal_upsert(serde_json::to_value(terminal.summary())?);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

// The browser can see Mac clipboard images; a remote TUI cannot. Save each
// explicitly pasted image as a private file that Claude Code can read by path.
// Never use a shared server clipboard or put image bytes in terminal replay.
fn save_pasted_image(terminal: &Terminal, client: &str, bytes: &[u8]) -> anyhow::Result<String> {
    ensure!(bytes.len() <= crate::images::MAX_IMAGE_BYTES, "Image exceeds 10 MiB.");
    // The websocket owns its random client_id. No viewer-supplied HTTP header
    // can impersonate a controller whose ID is visible in replay/broadcast.
    ensure!(terminal.running.load(Ordering::SeqCst)
        && terminal.output.lock().unwrap().controller.as_deref() == Some(client),
        "Only the controlling live terminal can paste an image.");
    let (mime, extension) = match image::guess_format(bytes)? {
        image::ImageFormat::Png => ("image/png", "png"),
        image::ImageFormat::Jpeg => ("image/jpeg", "jpg"),
        image::ImageFormat::WebP => ("image/webp", "webp"),
        _ => anyhow::bail!("Paste a PNG, JPEG, or WebP image."),
    };
    crate::images::validate(mime, bytes)?;
    let directory = terminal.journal.lock().unwrap().path.parent()
        .context("Terminal state directory missing")?.join("pastes").join(&terminal.id);
    let parent = directory.parent().context("Missing private terminal image directory")?;
    private_paste_directory(parent)?;
    private_paste_directory(&directory)?;
    let target = directory.join(format!("{}.{}", uuid::Uuid::new_v4(), extension));
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    let controller = terminal.output.lock().unwrap();
    ensure!(terminal.running.load(Ordering::SeqCst)
        && controller.controller.as_deref() == Some(client),
        "Terminal control changed during image upload.");
    file.persist_noclobber(&target).map_err(|error| error.error)?;
    drop(controller);
    File::open(&directory)?.sync_all()?;
    let absolute = target.canonicalize()?.to_str()
        .context("Image path is not valid UTF-8")?.to_owned();
    ensure!(!absolute.chars().any(char::is_control), "Image path contains control characters.");
    Ok(absolute)
}

fn private_paste_directory(path: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {},
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(fs::symlink_metadata(path)?.file_type().is_dir(),
                "Image directory is not a regular directory.");
        },
        Err(error) => return Err(error.into()),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

async fn connect(
    State(hub): State<TerminalHub>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
    lease: Option<axum::Extension<crate::browser_auth::BrowserLease>>,
) -> Result<Response, Error> {
    let terminal = hub.find(&id)?;
    Ok(ws
        .max_message_size(crate::images::MAX_IMAGE_BYTES)
        .on_upgrade(move |socket| connected(terminal, socket, lease)))
}

async fn connected(
    terminal: Arc<Terminal>,
    socket: WebSocket,
    lease: Option<axum::Extension<crate::browser_auth::BrowserLease>>,
) {
    let client_id = uuid::Uuid::new_v4().to_string();
    tokio::select! {
        biased;
        _ = crate::browser_auth::revoked(lease) => {},
        _ = connected_inner(terminal.clone(), socket, client_id.clone()) => {},
    }
    terminal.release_control(&client_id);
}
async fn connected_inner(terminal: Arc<Terminal>, mut socket: WebSocket, client_id: String) {
    let hello = Message::Text(
        serde_json::json!({"type":"hello", "id":client_id})
            .to_string()
            .into(),
    );
    if socket.send(hello).await.is_err() {
        return;
    }
    let (replay, mut output, controller) = terminal.attach();
    let name = terminal.name.lock().unwrap().clone();
    if socket
        .send(TerminalEvent::Name(name).message())
        .await
        .is_err()
    {
        return;
    }
    if replay_to(&mut socket, replay, controller).await.is_err() {
        return;
    }
    let mut interval = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            result = output.recv() => match result {
                Ok(event) => if socket.send(event.message()).await.is_err() { break },
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (replay, receiver, controller) = terminal.attach();
                    output = receiver;
                    if replay_to(&mut socket, replay, controller).await.is_err() { break }
                }
                Err(_) => break,
            },
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break };
                let text = match message {
                    Message::Binary(bytes) => {
                        if terminal.output.lock().unwrap().controller.as_deref() != Some(&client_id)
                            || !terminal.running.load(Ordering::SeqCst) {
                            let reply = serde_json::json!({"type":"paste_image_error",
                                "message":"Only the controlling live terminal can paste an image."});
                            if socket.send(Message::Text(reply.to_string().into())).await.is_err() { break }
                            continue;
                        }
                        let saving = terminal.clone();
                        let owner = client_id.clone();
                        let result = tokio::task::spawn_blocking(move ||
                            save_pasted_image(&saving, &owner, &bytes)).await;
                        let reply = match result {
                            Ok(Ok(path)) => serde_json::json!({"type":"paste_image","path":path}),
                            Ok(Err(error)) => serde_json::json!({"type":"paste_image_error","message":error.to_string()}),
                            Err(error) => serde_json::json!({"type":"paste_image_error","message":error.to_string()}),
                        };
                        if socket.send(Message::Text(reply.to_string().into())).await.is_err() { break }
                        continue;
                    }
                    Message::Text(text) if text.len() <= 64 * 1024 => text,
                    Message::Text(_) => {
                        if socket.send(Message::Text(serde_json::json!({"error":"Terminal text exceeds 64 KiB."}).to_string().into())).await.is_err() { break }
                        continue;
                    },
                    Message::Close(_) => break,
                    _ => continue,
                };
                let result = match serde_json::from_str::<Input>(&text) {
                    Ok(Input::Input { data }) => {
                        if terminal.output.lock().unwrap().controller.as_ref() != Some(&client_id) { continue; }
                        if !terminal.running.load(Ordering::SeqCst) { continue; }
                        let writing = terminal.clone();
                        tokio::task::spawn_blocking(move || {
                            let live = writing.live().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Terminal has ended."))?;
                            let mut writer = live.writer.lock().unwrap();
                            writer.write_all(data.as_bytes()).and_then(|_| writer.flush())
                        }).await.map_err(|error| error.to_string())
                            .and_then(|result| result.map_err(|error| error.to_string()))
                    }
                    Ok(Input::Resize { cols, rows }) => match size(cols, rows) {
                        Ok(size) => {
                            let output = terminal.output.lock().unwrap();
                            if output.controller.as_ref() != Some(&client_id) { continue; }
                            if !terminal.running.load(Ordering::SeqCst) { continue; }
                            let Some(live) = terminal.live() else { continue; };
                            let master = live.master.lock().unwrap();
                            match master.get_size().and_then(|current| {
                                if current.cols == size.cols && current.rows == size.rows { return Ok(false); }
                                master.resize(size)?;
                                Ok(true)
                            }) {
                                Ok(true) => {
                                    drop(master);
                                    drop(output);
                                    terminal.publish_event(TerminalEvent::Resize(size));
                                    Ok(())
                                },
                                Ok(false) => Ok(()),
                                Err(error) => Err(error.to_string()),
                            }
                        },
                        Err((_, message)) => Err(message),
                    },
                    Ok(Input::Control) => {
                        if !terminal.running.load(Ordering::SeqCst) { continue; }
                        let mut output = terminal.output.lock().unwrap();
                        output.controller = Some(client_id.clone());
                        let _ = output.tx.send(TerminalEvent::Control(client_id.clone()));
                        Ok(())
                    }
                    Err(error) => Err(format!("Invalid terminal input: {error}")),
                };
                if let Err(error) = result {
                    let message = format!("\r\n[Terminal error: {error}]\r\n");
                    if socket.send(Message::Binary(message.into_bytes().into())).await.is_err() { break }
                }
            },
            _ = interval.tick() => {
                if !terminal.running.load(Ordering::SeqCst)
                    && terminal.output_done.load(Ordering::SeqCst)
                    && output.is_empty()
                {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    }
}

async fn replay_to(
    socket: &mut WebSocket,
    replay: Vec<TerminalEvent>,
    controller: String,
) -> Result<(), axum::Error> {
    socket.send(marker("replay_start")).await?;
    for event in replay {
        socket.send(event.message()).await?;
    }
    socket.send(marker("replay_end")).await?;
    socket
        .send(TerminalEvent::Control(controller).message())
        .await
}

fn internal(error: impl std::fmt::Display) -> Error {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    use crate::api::Client;

    #[tokio::test]
    async fn terminal_image_paste_binds_live_socket_owner_and_keeps_private_original() {
        use std::os::unix::fs::PermissionsExt;
        let repository = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(Client::test_client()).unwrap();
        let hub = TerminalHub::open(repository.path().to_path_buf(), state.path().into(), catalog).unwrap();
        let Json(created) = create(State(hub.clone()), Query(ScreenQuery::default()),
            Json(Create { cwd: None, cols: None, rows: None })).await.unwrap();
        let image = crate::images::fixture_png();
        let terminal = hub.find(&created.id).unwrap();
        assert!(save_pasted_image(&terminal, "viewer", &image).is_err());
        terminal.output.lock().unwrap().controller = Some("controller".into());
        // A viewer learns the controller's ID in the broadcast but can only
        // send binary image bytes on its own websocket, whose owner is viewer.
        assert!(save_pasted_image(&terminal, "viewer", &image).is_err());
        assert!(save_pasted_image(&terminal, "controller", b"not an image").is_err());
        assert!(save_pasted_image(&terminal, "controller",
            &vec![0; crate::images::MAX_IMAGE_BYTES + 1]).is_err());
        let path = std::path::PathBuf::from(save_pasted_image(&terminal, "controller", &image).unwrap());
        assert_eq!(fs::read(&path).unwrap(), image);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(!terminal.output.lock().unwrap().history.iter().any(|event|
            matches!(event, TerminalEvent::Data(bytes) if bytes == &image)));
        terminal.output.lock().unwrap().controller = Some("viewer".into());
        assert!(save_pasted_image(&terminal, "controller", &image).is_err());
        hub.shutdown().await.unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn shell_directory_changes_publish_and_survive_end() {
        let repository = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = repository.path().canonicalize().unwrap();
        let destination = root.join("nested directory");
        fs::create_dir(&destination).unwrap();
        let catalog = Catalog::new(Client::test_client()).unwrap();
        let hub = TerminalHub::open(root.clone(), state.path().into(), catalog.clone()).unwrap();
        let (_, mut events) = catalog.subscribe();
        let Json(created) = create(
            State(hub.clone()),
            Query(ScreenQuery::default()),
            Json(Create {
                cwd: None,
                cols: None,
                rows: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(created.cwd, root.to_string_lossy());
        let terminal = hub.find(&created.id).unwrap();
        {
            let live = terminal.live().unwrap();
            let mut writer = live.writer.lock().unwrap();
            writer.write_all(b"cd 'nested directory'\r").unwrap();
            writer.flush().unwrap();
        }
        let changed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = events.recv().await.unwrap();
                if event["type"] == "terminal"
                    && event["terminal"]["id"] == created.id
                    && event["terminal"]["cwd"] == destination.to_string_lossy().as_ref()
                    && event["terminal"]["cwd_observed"] == true
                {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(terminal.summary().cwd, destination.to_string_lossy());
        assert_eq!(changed["terminal"]["running"], true);
        let Json(renamed) = rename(
            State(hub.clone()),
            Path(created.id.clone()),
            Json(Rename {
                name: "Retained shell".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(renamed.name, "Retained shell");
        // Recover a copy before End: cwd/name journal records must themselves
        // be durable, without relying on the full close checkpoint.
        let copy = state.path().join("metadata-recovery.jsonl");
        fs::copy(
            state
                .path()
                .join("terminals")
                .join(format!("{}.jsonl", created.id)),
            &copy,
        )
        .unwrap();
        let from_metadata = Terminal::restore(copy, catalog.clone()).unwrap();
        assert_eq!(from_metadata.summary().cwd, destination.to_string_lossy());
        assert_eq!(from_metadata.summary().name, "Retained shell");
        assert!(from_metadata.summary().cwd_observed);
        assert!(from_metadata.live().is_none());
        close(State(hub.clone()), Path(created.id.clone()))
            .await
            .unwrap();
        assert!(terminal.summary().archived);
        assert_eq!(terminal.summary().cwd, destination.to_string_lossy());
        let recovered = Terminal::restore(
            state
                .path()
                .join("terminals")
                .join(format!("{}.jsonl", created.id)),
            catalog,
        )
        .unwrap();
        assert_eq!(recovered.summary().cwd, destination.to_string_lossy());
        assert!(recovered.summary().cwd_observed);
        assert!(recovered.summary().archived);
        assert!(recovered.live().is_none());
        hub.shutdown().await.unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn terminal_lifecycle_stops_background_jobs() {
        struct Cleanup(Arc<Terminal>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.close();
            }
        }
        for action in ["end", "shutdown", "exit"] {
            let repository = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let root = repository.path().canonicalize().unwrap();
            let catalog = Catalog::new(Client::test_client()).unwrap();
            let hub = TerminalHub::open(root.clone(), state.path().into(), catalog).unwrap();
            let Json(created) = create(
                State(hub.clone()),
                Query(ScreenQuery::default()),
                Json(Create {
                    cwd: None,
                    cols: None,
                    rows: None,
                }),
            )
            .await
            .unwrap();
            let terminal = hub.find(&created.id).unwrap();
            let _cleanup = Cleanup(terminal.clone());
            let live = terminal.live().unwrap();
            let shell = live.child.lock().unwrap().process_id().unwrap() as i32;
            {
                let mut writer = live.writer.lock().unwrap();
                // A real interactive POSIX shell starts a separate background
                // job group. Ignoring HUP makes group cleanup observable.
                writer.write_all(b"exec /bin/sh\r/bin/sh -c 'trap \"\" HUP; sleep 1; echo leaked > leaked' & echo $! > job.pid\r").unwrap();
                writer.flush().unwrap();
            }
            let job = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(pid) = fs::read_to_string(root.join("job.pid"))
                        .ok()
                        .and_then(|text| text.trim().parse::<i32>().ok())
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                unsafe { libc::getsid(job) },
                shell,
                "{action}: owned session"
            );
            assert_ne!(
                unsafe { libc::getpgid(job) },
                shell,
                "{action}: separate job group"
            );
            match action {
                "end" => {
                    close(State(hub.clone()), Path(created.id.clone()))
                        .await
                        .unwrap();
                }
                "shutdown" => {
                    hub.shutdown().await.unwrap();
                }
                _ => {
                    let mut writer = live.writer.lock().unwrap();
                    writer.write_all(b"exit\r").unwrap();
                    writer.flush().unwrap();
                    drop(writer);
                    tokio::time::timeout(Duration::from_secs(3), async {
                        while terminal.running.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
                }
            }
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(
                !root.join("leaked").exists(),
                "{action}: background job survived"
            );
            assert!(!terminal.summary().running);
            assert!(terminal.live().is_none());
            hub.shutdown().await.unwrap();
        }
    }

    #[test]
    fn partial_append_keeps_later_records_recoverable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("term-partial.jsonl");
        let mut journal = Journal::open(path.clone()).unwrap();
        let mut meta = Summary {
            id: "term-partial".into(),
            name: "Partial write fixture".into(),
            cwd: directory.path().display().to_string(),
            cwd_observed: false,
            running: false,
            status: "ended".into(),
            archived: true,
            persistence_error: None,
        };
        journal.append(&Record::Format { version: 1 }).unwrap();
        journal.append(&Record::Meta(meta.clone())).unwrap();
        journal
            .append(&Record::Event(StoredEvent::Data(b"before\n".to_vec())))
            .unwrap();
        let error = journal
            .append_with(
                &Record::Event(StoredEvent::Data(b"failed\n".to_vec())),
                |file, bytes| {
                    file.write_all(&bytes[..bytes.len() / 2])?;
                    Err(std::io::Error::other("injected partial write"))
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("injected partial write"));
        journal
            .append(&Record::Event(StoredEvent::Data(b"after\n".to_vec())))
            .unwrap();
        // The existing caller reports a failed append through retained metadata.
        meta.persistence_error = Some(error.to_string());
        journal.append(&Record::Meta(meta)).unwrap();
        journal.file.sync_data().unwrap();
        drop(journal);

        let catalog = Catalog::new(Client::test_client()).unwrap();
        let recovered = Terminal::restore(path.clone(), catalog.clone()).unwrap();
        assert!(
            recovered
                .summary()
                .persistence_error
                .as_deref()
                .unwrap()
                .contains("injected partial write")
        );
        let (events, _, _) = recovered.attach();
        let bytes: Vec<u8> = events
            .into_iter()
            .filter_map(|event| match event {
                TerminalEvent::Data(bytes) => Some(bytes),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(bytes, b"before\nafter\n");
        drop(recovered);

        // A malformed complete historical record remains an error, not a tail
        // that this repair is allowed to erase or silently skip.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{malformed complete record}\n")
            .unwrap();
        let malformed = fs::read(&path).unwrap();
        assert!(Terminal::restore(path.clone(), catalog).is_err());
        assert_eq!(fs::read(path).unwrap(), malformed);
    }

    #[test]
    fn failed_tail_rollback_blocks_appends_until_repaired() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("term-rollback.jsonl");
        let mut journal = Journal::open(path.clone()).unwrap();
        journal.append(&Record::Format { version: 1 }).unwrap();
        let error = journal
            .append_with(
                &Record::Event(StoredEvent::Data(b"failed".to_vec())),
                |file, bytes| {
                    file.write_all(&bytes[..bytes.len() / 2])?;
                    // A read-only descriptor deterministically makes rollback
                    // fail without changing global limits or other tests.
                    *file = File::open(&path)?;
                    Err(std::io::Error::other("injected partial write"))
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("rollback failed"));
        assert!(journal.repair_required);
        let partial = fs::read(&path).unwrap();
        assert!(partial.len() as u64 > journal.bytes);
        assert!(
            journal
                .append_with(&Record::Format { version: 1 }, |_, _| {
                    panic!("A new append must not follow an unrepaired partial record")
                })
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), partial);

        journal.file = OpenOptions::new().append(true).open(&path).unwrap();
        journal
            .append(&Record::Event(StoredEvent::Data(b"after".to_vec())))
            .unwrap();
        assert!(!journal.repair_required);
        assert_eq!(journal.file.metadata().unwrap().len(), journal.bytes);
        let records: Vec<Record> = BufReader::new(File::open(&path).unwrap())
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert!(
            matches!(&records[1], Record::Event(StoredEvent::Data(bytes)) if bytes == b"after")
        );
    }

    #[test]
    fn terminal_recovery_keeps_replay_and_never_restarts_a_shell() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("term-recovery.jsonl");
        let meta = Summary {
            id: "term-recovery".into(),
            name: "Research shell".into(),
            cwd: directory.path().display().to_string(),
            cwd_observed: false,
            running: true,
            status: "running".into(),
            archived: false,
            persistence_error: None,
        };
        let mut output = Output {
            history: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            initial_size: PtySize {
                cols: 90,
                rows: 25,
                pixel_width: 0,
                pixel_height: 0,
            },
            controller: None,
            tx: broadcast::channel(64).0,
        };
        output.publish(TerminalEvent::Data(b"before\r\n".to_vec()));
        output.publish(TerminalEvent::Resize(PtySize {
            cols: 72,
            rows: 20,
            pixel_width: 0,
            pixel_height: 0,
        }));
        output.publish(TerminalEvent::Data(b"after\r\n".to_vec()));
        let mut journal = Journal::open(path.clone()).unwrap();
        journal.compact(&meta, &output).unwrap();
        journal.file.write_all(b"{incomplete append").unwrap();
        drop(journal);

        let catalog = Catalog::new(Client::test_client()).unwrap();
        let recovered = Terminal::restore(path.clone(), catalog.clone()).unwrap();
        assert!(recovered.live().is_none());
        assert!(!recovered.summary().running);
        assert_eq!(recovered.summary().status, "interrupted");
        let (events, _, controller) = recovered.attach();
        assert!(controller.is_empty());
        assert_eq!(recovered.summary().name, "Research shell");
        assert!(matches!(events[0], TerminalEvent::Resize(size) if size.cols == 90));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, TerminalEvent::Resize(size) if size.cols == 72))
        );
        let bytes: Vec<u8> = events
            .into_iter()
            .filter_map(|event| match event {
                TerminalEvent::Data(data) => Some(data),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(bytes, b"before\r\nafter\r\n");

        recovered.archived.store(true, Ordering::SeqCst);
        recovered.close().unwrap();
        drop(recovered);
        let archived = Terminal::restore(path, catalog).unwrap();
        assert!(archived.summary().archived);
        assert_eq!(archived.summary().status, "interrupted");
        assert!(archived.live().is_none());
    }
}
