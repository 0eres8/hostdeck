//! File transfer over SFTP.
//!
//! The transfer runs through the system `ssh` client, which speaks the SFTP subsystem on
//! its standard input and output. Logins therefore behave exactly like an SSH session in a
//! tab: `~/.ssh/config`, keys, the agent, known_hosts and jump hosts all apply, and a saved
//! password is handed to ssh through an askpass helper instead of the command line.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use russh_sftp::client::SftpSession as Sftp;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub use crate::screen::{End, Phase};

/// How much of a file is moved per read or write.
const CHUNK: usize = 128 * 1024;
/// The SFTP handshake has to finish within this time, including the ssh login.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

pub struct Params {
    /// `ssh` and the arguments that start the SFTP subsystem.
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Answered to ssh's password and passphrase prompts when there is one.
    pub password: Option<String>,
    /// Helper script ssh runs to ask for the password.
    pub askpass: PathBuf,
    /// Where files are saved when the remote side is copied to this computer.
    pub download_dir: PathBuf,
}

/// Requests from the UI to the session thread.
pub enum Request {
    /// List a folder and make it the current one.
    List(String),
    /// Open what was double-clicked: a folder is listed, a file is downloaded.
    Open(String),
    Upload(Vec<PathBuf>),
    Download(Vec<String>),
    MakeDir(String),
    Remove(Vec<String>),
    Rename(String, String),
    Disconnect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<u64>,
    pub permissions: Option<u32>,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, PartialEq, Eq)]
pub enum TransferState {
    Running,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Clone)]
pub struct Transfer {
    /// Identifies this transfer while it runs, even when older ones are dropped.
    pub id: u64,
    pub name: String,
    pub direction: Direction,
    pub done: u64,
    pub total: u64,
    pub state: TransferState,
}

#[derive(Default)]
pub struct Shared {
    pub phase: Phase,
    /// The folder on the remote computer that is shown.
    pub cwd: String,
    pub entries: Vec<Entry>,
    /// What the session is doing right now, if anything.
    pub busy: Option<String>,
    pub transfers: Vec<Transfer>,
    pub log: Vec<String>,
    /// The last thing that went wrong, shown above the file list until it is dismissed.
    pub error: Option<String>,
    /// Bumped whenever the listing is replaced, so the view can drop its selection.
    pub listing: u64,
    /// Where downloads land on this computer, for the UI to show.
    pub download_dir: String,
    /// The folder the login landed in. SFTP has no `~`, so it is remembered here.
    pub home: String,
    /// The id the next transfer gets.
    next_transfer: u64,
}

impl Shared {
    fn log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > 300 {
            self.log.drain(..50);
        }
    }

    fn fail(&mut self, what: &str, why: impl std::fmt::Display) {
        let message = format!("{what}: {why}");
        self.log(message.clone());
        self.error = Some(message);
    }
}

pub struct SftpSession {
    tx: mpsc::UnboundedSender<Request>,
    shared: Arc<Mutex<Shared>>,
    cancel: Arc<AtomicBool>,
}

impl SftpSession {
    pub fn spawn(params: Params, ctx: egui::Context) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (thread_shared, thread_cancel) = (shared.clone(), cancel.clone());
        thread::Builder::new().name("sftp".into()).spawn(move || {
            let end = runtime.block_on(run(&params, rx, &thread_shared, &thread_cancel, &ctx));
            let mut s = thread_shared.lock().unwrap();
            if let Some(detail) = &end.detail {
                s.log(format!("{}: {detail}", end.headline));
            }
            s.busy = None;
            s.phase = Phase::Ended(end);
            drop(s);
            ctx.request_repaint();
        })?;
        Ok(Self { tx, shared, cancel })
    }

    pub fn send(&self, request: Request) {
        let _ = self.tx.send(request);
    }

    /// Stop the transfer that is running. The queue keeps its place; only the current file
    /// is given up.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    pub fn is_running(&self) -> bool {
        !matches!(self.shared().phase, Phase::Ended(_))
    }
}

impl Drop for SftpSession {
    fn drop(&mut self) {
        self.cancel();
        self.send(Request::Disconnect);
    }
}

// ── Remote paths ─────────────────────────────────────────────────────────────

/// Join a folder and a name the way the remote POSIX side sees it.
pub fn join_remote(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    match (dir.is_empty(), name) {
        (true, name) => format!("/{}", name.trim_start_matches('/')),
        (false, name) => format!("{dir}/{}", name.trim_start_matches('/')),
    }
}

/// The folder that contains `path`, or `/` at the top.
pub fn parent_remote(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
    }
}

pub fn leaf_remote(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// A local file name that does not overwrite an existing one: `notes.txt` becomes
/// `notes (2).txt` when it is already there.
pub fn free_local_path(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    if !path.exists() {
        return path;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name.to_string(), String::new()),
    };
    for n in 2..1000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

// ── The session thread ───────────────────────────────────────────────────────

/// Write the helper ssh runs to ask for a password. The password itself is passed to the
/// child in its environment, never written to this file.
fn write_askpass(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let script = "#!/bin/sh\n\
                  # Written by Hostdeck. ssh runs this to ask for the password of a file\n\
                  # transfer; the password is only in this process's environment.\n\
                  printf '%s\\n' \"$HOSTDECK_SSH_PASSWORD\"\n";
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o700).open(path)?;
    f.write_all(script.as_bytes())?;
    f.sync_all()
}

fn spawn_child(p: &Params, shared: &Mutex<Shared>) -> std::io::Result<Child> {
    let mut command = Command::new(&p.program);
    command.args(&p.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    match &p.password {
        Some(password) => {
            write_askpass(&p.askpass)?;
            command
                .env("SSH_ASKPASS", &p.askpass)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("HOSTDECK_SSH_PASSWORD", password);
        }
        None => {
            command.env_remove("SSH_ASKPASS").env("SSH_ASKPASS_REQUIRE", "never");
        }
    }
    shared.lock().unwrap().log(format!("{} {}", p.program.display(), p.args.join(" ")));
    command.spawn()
}

async fn run(
    p: &Params,
    mut rx: mpsc::UnboundedReceiver<Request>,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> End {
    let mut child = match spawn_child(p, shared) {
        Ok(c) => c,
        Err(e) => return End::failed(format!("Could not start {}: {e}", p.program.display())),
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return End::failed("The ssh client did not give Hostdeck a connection.");
    };
    // Everything ssh says goes to the log; it holds the reason when a login fails.
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    if let Some(stderr) = child.stderr.take() {
        let (errors, shared, ctx) = (errors.clone(), shared.clone(), ctx.clone());
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                shared.lock().unwrap().log(line.clone());
                errors.lock().unwrap().push(line);
                ctx.request_repaint();
            }
        });
    }

    let stream = tokio::io::join(stdout, stdin);
    let sftp = match tokio::time::timeout(CONNECT_TIMEOUT, Sftp::new(stream)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            shared.lock().unwrap().log(format!("SFTP: {e}"));
            // Let ssh finish saying why it gave up before its output is read: the reason
            // for a refused login arrives just after the connection drops.
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            let _ = child.kill().await;
            return End::failed(explain_ssh(&errors.lock().unwrap()));
        }
        Err(_) => {
            let _ = child.kill().await;
            return End::failed("The server did not answer within 45 seconds.");
        }
    };

    // Start in the folder the login lands in, as an SSH session would.
    let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".to_string());
    {
        let mut s = shared.lock().unwrap();
        s.phase = Phase::Connected;
        s.download_dir = p.download_dir.display().to_string();
        s.home = home.clone();
        s.log(format!("Connected, starting in {home}"));
    }
    list(&sftp, &home, shared).await;
    ctx.request_repaint();

    loop {
        let Some(request) = rx.recv().await else { break };
        if matches!(request, Request::Disconnect) {
            break;
        }
        cancel.store(false, Ordering::Relaxed);
        handle(&sftp, request, p, shared, cancel, ctx).await;
        shared.lock().unwrap().busy = None;
        ctx.request_repaint();
        // A broken connection shows up as an error on every request; stop instead of
        // answering each one with the same failure.
        if sftp.canonicalize(".").await.is_err() {
            let _ = child.kill().await;
            let lines = errors.lock().unwrap();
            let detail = if lines.is_empty() {
                "The connection to the server was closed.".to_string()
            } else {
                explain_ssh(&lines)
            };
            return End { normal: false, headline: "Connection lost".into(), detail: Some(detail), untrusted_cert: None };
        }
    }
    let _ = sftp.close().await;
    let _ = child.kill().await;
    End::normal("Disconnected", None)
}

async fn handle(
    sftp: &Sftp,
    request: Request,
    p: &Params,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) {
    let busy = |what: &str| {
        let mut s = shared.lock().unwrap();
        s.busy = Some(what.to_string());
        s.error = None;
    };
    match request {
        Request::Disconnect => {}
        Request::List(path) => {
            busy("Reading the folder");
            list(sftp, &path, shared).await;
        }
        Request::Open(path) => {
            busy("Opening");
            match sftp.metadata(path.clone()).await {
                Ok(meta) if meta.file_type().is_dir() => list(sftp, &path, shared).await,
                Ok(_) => download(sftp, vec![path], p, shared, cancel, ctx).await,
                Err(e) => shared.lock().unwrap().fail("Could not open it", e),
            }
        }
        Request::Upload(paths) => {
            busy("Uploading");
            let cwd = shared.lock().unwrap().cwd.clone();
            upload(sftp, paths, &cwd, shared, cancel, ctx).await;
            refresh(sftp, shared).await;
        }
        Request::Download(paths) => {
            busy("Downloading");
            download(sftp, paths, p, shared, cancel, ctx).await;
        }
        Request::MakeDir(path) => {
            busy("Creating the folder");
            match sftp.create_dir(path).await {
                Ok(()) => refresh(sftp, shared).await,
                Err(e) => shared.lock().unwrap().fail("Could not create the folder", e),
            }
        }
        Request::Rename(from, to) => {
            busy("Renaming");
            match sftp.rename(from, to).await {
                Ok(()) => refresh(sftp, shared).await,
                Err(e) => shared.lock().unwrap().fail("Could not rename it", e),
            }
        }
        Request::Remove(paths) => {
            busy("Deleting");
            for path in paths {
                if let Err(e) = remove(sftp, &path).await {
                    shared.lock().unwrap().fail(&format!("Could not delete {}", leaf_remote(&path)), e);
                    break;
                }
            }
            refresh(sftp, shared).await;
        }
    }
}

async fn refresh(sftp: &Sftp, shared: &Arc<Mutex<Shared>>) {
    let cwd = shared.lock().unwrap().cwd.clone();
    list(sftp, &cwd, shared).await;
}

async fn list(sftp: &Sftp, path: &str, shared: &Arc<Mutex<Shared>>) {
    // Resolve `..` and symlinks on the server, so the path shown is the real one.
    let path = sftp.canonicalize(path.to_string()).await.unwrap_or_else(|_| path.to_string());
    let dir = match sftp.read_dir(path.clone()).await {
        Ok(d) => d,
        Err(e) => {
            shared.lock().unwrap().fail(&format!("Could not open {path}"), e);
            return;
        }
    };
    let mut entries: Vec<Entry> = dir
        .filter(|e| !matches!(e.file_name().as_str(), "." | ".."))
        .map(|e| {
            let meta = e.metadata();
            let t = e.file_type();
            Entry {
                name: e.file_name(),
                kind: if t.is_dir() {
                    Kind::Dir
                } else if t.is_symlink() {
                    Kind::Link
                } else {
                    Kind::File
                },
                size: meta.size.unwrap_or(0),
                modified: meta.mtime.map(u64::from),
                permissions: meta.permissions,
            }
        })
        .collect();
    entries.sort_by(|a, b| b.is_dir().cmp(&a.is_dir()).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    let mut s = shared.lock().unwrap();
    s.cwd = path;
    s.entries = entries;
    s.listing += 1;
    s.error = None;
}

/// Delete a file, or a folder with everything in it.
async fn remove(sftp: &Sftp, path: &str) -> Result<(), russh_sftp::client::error::Error> {
    let meta = sftp.symlink_metadata(path.to_string()).await?;
    if !meta.file_type().is_dir() {
        return sftp.remove_file(path.to_string()).await;
    }
    let mut stack = vec![path.to_string()];
    let mut dirs = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in sftp.read_dir(dir.clone()).await? {
            if matches!(entry.file_name().as_str(), "." | "..") {
                continue;
            }
            let child = join_remote(&dir, &entry.file_name());
            if entry.file_type().is_dir() {
                stack.push(child);
            } else {
                sftp.remove_file(child).await?;
            }
        }
        dirs.push(dir);
    }
    // Deepest first: a folder can only go once it is empty.
    for dir in dirs.into_iter().rev() {
        sftp.remove_dir(dir).await?;
    }
    Ok(())
}

// ── Transfers ────────────────────────────────────────────────────────────────

fn start_transfer(shared: &Mutex<Shared>, name: &str, direction: Direction, total: u64) -> u64 {
    let mut s = shared.lock().unwrap();
    let id = s.next_transfer;
    s.next_transfer += 1;
    s.transfers.push(Transfer { id, name: name.to_string(), direction, done: 0, total, state: TransferState::Running });
    // Keep the list short; finished transfers are only a record. Running ones stay, and
    // every lookup is by id, so dropping old entries never moves progress to another row.
    while s.transfers.len() > 100 {
        let Some(oldest) = s.transfers.iter().position(|t| t.state != TransferState::Running) else { break };
        s.transfers.remove(oldest);
    }
    id
}

fn transfer(s: &mut Shared, id: u64) -> Option<&mut Transfer> {
    s.transfers.iter_mut().find(|t| t.id == id)
}

fn finish_transfer(shared: &Mutex<Shared>, id: u64, state: TransferState) {
    let mut s = shared.lock().unwrap();
    let Some(name) = transfer(&mut s, id).map(|t| t.name.clone()) else { return };
    if let TransferState::Failed(why) = &state {
        let message = format!("{name}: {why}");
        s.log(message.clone());
        s.error = Some(message);
    }
    if let Some(t) = transfer(&mut s, id) {
        t.state = state;
    }
}

/// Copy bytes from one side to the other, keeping the progress of the transfer up to date
/// and stopping when the cancel flag is set.
async fn pump<R, W>(
    reader: &mut R,
    writer: &mut W,
    shared: &Arc<Mutex<Shared>>,
    id: u64,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<bool, std::io::Error>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut painted = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read]).await?;
        done += read as u64;
        if painted.elapsed() > Duration::from_millis(80) {
            painted = Instant::now();
            if let Some(t) = transfer(&mut shared.lock().unwrap(), id) {
                t.done = done;
            }
            ctx.request_repaint();
        }
    }
    writer.flush().await?;
    if let Some(t) = transfer(&mut shared.lock().unwrap(), id) {
        t.done = done;
        t.total = t.total.max(done);
    }
    ctx.request_repaint();
    Ok(true)
}

async fn upload(
    sftp: &Sftp,
    paths: Vec<PathBuf>,
    remote_dir: &str,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) {
    for path in paths {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else { continue };
        let target = join_remote(remote_dir, &name);
        let result = if path.is_dir() {
            upload_dir(sftp, &path, &target, shared, cancel, ctx).await
        } else {
            upload_file(sftp, &path, &target, shared, cancel, ctx).await
        };
        if let Err(e) = result {
            shared.lock().unwrap().fail(&format!("Could not upload {name}"), e);
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }
}

async fn upload_file(
    sftp: &Sftp,
    local: &Path,
    remote: &str,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let name = leaf_remote(remote).to_string();
    let total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
    let id = start_transfer(shared, &name, Direction::Upload, total);
    let mut source = match tokio::fs::File::open(local).await {
        Ok(f) => f,
        Err(e) => {
            finish_transfer(shared, id, TransferState::Failed(e.to_string()));
            return Ok(());
        }
    };
    let flags = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE;
    let mut target = match sftp.open_with_flags(remote.to_string(), flags).await {
        Ok(f) => f,
        Err(e) => {
            finish_transfer(shared, id, TransferState::Failed(e.to_string()));
            return Ok(());
        }
    };
    let state = match pump(&mut source, &mut target, shared, id, cancel, ctx).await {
        Ok(true) => TransferState::Done,
        Ok(false) => TransferState::Cancelled,
        Err(e) => TransferState::Failed(e.to_string()),
    };
    let cancelled = state == TransferState::Cancelled;
    let _ = target.shutdown().await;
    finish_transfer(shared, id, state);
    if cancelled {
        // Do not leave half a file behind on the server.
        let _ = sftp.remove_file(remote.to_string()).await;
    }
    Ok(())
}

async fn upload_dir(
    sftp: &Sftp,
    local: &Path,
    remote: &str,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut stack = vec![(local.to_path_buf(), remote.to_string())];
    while let Some((dir, target)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !sftp.try_exists(target.clone()).await.unwrap_or(false)
            && let Err(e) = sftp.create_dir(target.clone()).await
        {
            return Err(format!("could not create {target}: {e}"));
        }
        let listing = std::fs::read_dir(&dir).map_err(|e| format!("could not read {}: {e}", dir.display()))?;
        for entry in listing.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let child = join_remote(&target, &name);
            // Follow the local file type, but never follow a symlink into a loop.
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push((entry.path(), child)),
                Ok(t) if t.is_file() => upload_file(sftp, &entry.path(), &child, shared, cancel, ctx).await?,
                _ => {}
            }
        }
    }
    Ok(())
}

async fn download(
    sftp: &Sftp,
    paths: Vec<String>,
    p: &Params,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) {
    if let Err(e) = std::fs::create_dir_all(&p.download_dir) {
        shared.lock().unwrap().fail(&format!("Could not use {}", p.download_dir.display()), e);
        return;
    }
    for path in paths {
        let name = leaf_remote(&path).to_string();
        let result = match sftp.metadata(path.clone()).await {
            Ok(meta) if meta.file_type().is_dir() => {
                download_dir(sftp, &path, &free_local_path(&p.download_dir, &name), shared, cancel, ctx).await
            }
            Ok(meta) => {
                let local = free_local_path(&p.download_dir, &name);
                download_file(sftp, &path, &local, meta.size.unwrap_or(0), shared, cancel, ctx).await
            }
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = result {
            shared.lock().unwrap().fail(&format!("Could not download {name}"), e);
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }
    let dir = p.download_dir.display().to_string();
    shared.lock().unwrap().log(format!("Downloads are in {dir}"));
}

async fn download_file(
    sftp: &Sftp,
    remote: &str,
    local: &Path,
    total: u64,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let name = leaf_remote(remote).to_string();
    let id = start_transfer(shared, &name, Direction::Download, total);
    let mut source = match sftp.open(remote.to_string()).await {
        Ok(f) => f,
        Err(e) => {
            finish_transfer(shared, id, TransferState::Failed(e.to_string()));
            return Ok(());
        }
    };
    let mut target = match tokio::fs::File::create(local).await {
        Ok(f) => f,
        Err(e) => {
            finish_transfer(shared, id, TransferState::Failed(e.to_string()));
            return Ok(());
        }
    };
    let state = match pump(&mut source, &mut target, shared, id, cancel, ctx).await {
        Ok(true) => TransferState::Done,
        Ok(false) => TransferState::Cancelled,
        Err(e) => TransferState::Failed(e.to_string()),
    };
    let cancelled = state == TransferState::Cancelled;
    finish_transfer(shared, id, state);
    if cancelled {
        let _ = std::fs::remove_file(local);
    }
    Ok(())
}

async fn download_dir(
    sftp: &Sftp,
    remote: &str,
    local: &Path,
    shared: &Arc<Mutex<Shared>>,
    cancel: &Arc<AtomicBool>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut stack = vec![(remote.to_string(), local.to_path_buf())];
    while let Some((dir, target)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::fs::create_dir_all(&target).map_err(|e| format!("could not create {}: {e}", target.display()))?;
        let listing = sftp.read_dir(dir.clone()).await.map_err(|e| format!("could not read {dir}: {e}"))?;
        for entry in listing {
            let name = entry.file_name();
            if matches!(name.as_str(), "." | "..") {
                continue;
            }
            let child = join_remote(&dir, &name);
            if entry.file_type().is_dir() {
                stack.push((child, target.join(&name)));
            } else if entry.file_type().is_file() {
                let size = entry.metadata().size.unwrap_or(0);
                download_file(sftp, &child, &target.join(&name), size, shared, cancel, ctx).await?;
            }
        }
    }
    Ok(())
}

/// Turn what ssh wrote on its error output into one plain sentence.
pub fn explain_ssh(lines: &[String]) -> String {
    let text = lines.join("\n");
    let rules: &[(&str, &str)] = &[
        ("Permission denied", "The server refused the login. Check the username, the password or the key."),
        ("Too many authentication failures", "The server refused the login after too many keys were offered."),
        (
            "Host key verification failed",
            "The host key of this server is not known yet. Open an SSH session to it first and accept the key, then try again.",
        ),
        (
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
            "The host key of this server changed. Check with the administrator, then remove the old line from ~/.ssh/known_hosts.",
        ),
        ("Could not resolve hostname", "The host name could not be resolved."),
        ("Connection refused", "The server refused the connection. Check the host, the port and the firewall."),
        ("Connection timed out", "The server did not answer. Check the host, the port and the firewall."),
        ("No route to host", "The server could not be reached."),
        ("Connection closed by", "The server closed the connection."),
        ("subsystem request failed", "This server does not offer the SFTP subsystem, so files cannot be transferred."),
        ("Bad configuration option", "An extra ssh argument of this session was not accepted."),
    ];
    if let Some((_, why)) = rules.iter().find(|(needle, _)| text.contains(needle)) {
        return (*why).to_string();
    }
    // Nothing recognizable: show what ssh said, or a general reason.
    lines
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "The file transfer connection could not be opened.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths_stay_posix() {
        assert_eq!(join_remote("/home/bob", "notes.txt"), "/home/bob/notes.txt");
        assert_eq!(join_remote("/home/bob/", "notes.txt"), "/home/bob/notes.txt");
        assert_eq!(join_remote("/", "etc"), "/etc");
        assert_eq!(join_remote("", "etc"), "/etc");
        assert_eq!(parent_remote("/home/bob/notes.txt"), "/home/bob");
        assert_eq!(parent_remote("/home"), "/");
        assert_eq!(parent_remote("/"), "/");
        assert_eq!(leaf_remote("/home/bob/notes.txt"), "notes.txt");
        assert_eq!(leaf_remote("/home/bob/"), "bob");
    }

    #[test]
    fn downloads_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("hostdeck-sftp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_local_path(&dir, "notes.txt"), dir.join("notes.txt"));
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        assert_eq!(free_local_path(&dir, "notes.txt"), dir.join("notes (2).txt"));
        std::fs::write(dir.join("notes (2).txt"), "x").unwrap();
        assert_eq!(free_local_path(&dir, "notes.txt"), dir.join("notes (3).txt"));
        std::fs::write(dir.join("archive"), "x").unwrap();
        assert_eq!(free_local_path(&dir, "archive"), dir.join("archive (2)"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(20 * 1024), "20 KB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn ssh_failures_are_explained() {
        let denied = vec!["robby@host: Permission denied (publickey,password).".to_string()];
        assert!(explain_ssh(&denied).starts_with("The server refused the login"));
        let host_key = vec!["Host key verification failed.".to_string()];
        assert!(explain_ssh(&host_key).contains("not known yet"));
        assert_eq!(explain_ssh(&["something odd".to_string()]), "something odd");
        assert!(!explain_ssh(&[]).is_empty());
    }

    /// Drives the whole engine against OpenSSH's own `sftp-server`, so listing, uploading,
    /// downloading, renaming and deleting are covered without a network or a login.
    #[test]
    fn transfers_files_through_a_real_sftp_server() {
        let Some(server) = ["/usr/lib/openssh/sftp-server", "/usr/libexec/openssh/sftp-server", "/usr/lib/ssh/sftp-server"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
        else {
            eprintln!("skipped: no sftp-server on this system");
            return;
        };
        let root = std::env::temp_dir().join(format!("hostdeck-sftp-{}", uuid::Uuid::new_v4()));
        let (remote, downloads, local) = (root.join("remote"), root.join("downloads"), root.join("local"));
        std::fs::create_dir_all(remote.join("sub")).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(remote.join("hello.txt"), "hello from the server").unwrap();
        let payload: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(local.join("upload.bin"), &payload).unwrap();

        let ctx = egui::Context::default();
        let session = SftpSession::spawn(
            Params {
                program: server,
                args: Vec::new(),
                password: None,
                askpass: root.join("askpass.sh"),
                download_dir: downloads.clone(),
            },
            ctx,
        )
        .unwrap();
        let wait = |what: &str, ok: &dyn Fn(&Shared) -> bool| {
            let start = Instant::now();
            while !ok(&session.shared()) {
                assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}: {:?}", session.shared().log);
                thread::sleep(Duration::from_millis(20));
            }
        };
        wait("the connection", &|s| s.phase == Phase::Connected);

        // The server starts in its own working directory; move to the test folder.
        let remote_path = std::fs::canonicalize(&remote).unwrap().display().to_string();
        session.send(Request::List(remote_path.clone()));
        wait("the listing", &|s| s.cwd == remote_path);
        {
            let s = session.shared();
            let names: Vec<&str> = s.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["sub", "hello.txt"], "folders come first");
            assert!(s.entries[0].is_dir());
            assert_eq!(s.entries[1].size, "hello from the server".len() as u64);
        }

        // Upload a file and a folder, as a drag and drop would.
        session.send(Request::Upload(vec![local.join("upload.bin"), local.clone()]));
        wait("the upload", &|s| s.entries.iter().any(|e| e.name == "upload.bin") && s.busy.is_none());
        assert_eq!(std::fs::read(remote.join("upload.bin")).unwrap(), payload);
        let uploaded_dir = remote.join(local.file_name().unwrap());
        assert!(uploaded_dir.join("upload.bin").is_file(), "the folder was uploaded with its contents");

        // Download a file and a whole folder.
        session.send(Request::Download(vec![join_remote(&remote_path, "hello.txt"), join_remote(&remote_path, "sub")]));
        wait("the download", &|s| {
            s.busy.is_none()
                && s.transfers.iter().any(|t| t.direction == Direction::Download && t.state == TransferState::Done)
                && s.transfers.iter().all(|t| t.state != TransferState::Running)
        });
        assert_eq!(std::fs::read_to_string(downloads.join("hello.txt")).unwrap(), "hello from the server");
        assert!(downloads.join("sub").is_dir());
        assert!(session.shared().transfers.iter().all(|t| t.state == TransferState::Done), "{:?}", session.shared().log);

        // Folders, renaming and deleting.
        session.send(Request::MakeDir(join_remote(&remote_path, "new folder")));
        wait("the new folder", &|s| s.entries.iter().any(|e| e.name == "new folder"));
        session.send(Request::Rename(join_remote(&remote_path, "new folder"), join_remote(&remote_path, "renamed")));
        wait("the rename", &|s| s.entries.iter().any(|e| e.name == "renamed"));
        session.send(Request::Remove(vec![join_remote(&remote_path, "renamed"), join_remote(&remote_path, "sub")]));
        wait("the delete", &|s| !s.entries.iter().any(|e| e.name == "renamed" || e.name == "sub"));
        assert!(session.shared().error.is_none(), "{:?}", session.shared().log);

        // Opening a folder navigates to it.
        let uploaded = join_remote(&remote_path, &local.file_name().unwrap().to_string_lossy());
        session.send(Request::Open(uploaded.clone()));
        wait("the open", &|s| s.cwd == uploaded);
        drop(session);
        let _ = std::fs::remove_dir_all(root);
    }
}
