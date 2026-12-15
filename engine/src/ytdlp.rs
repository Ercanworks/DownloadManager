//! Runs of yt-dlp. Normally through the resident worker (bin\python\python.exe running
//! bin\ytdlp_worker.py): yt-dlp stays loaded, so a run starts at once instead of waiting
//! ~2 s for yt-dlp.exe to unpack and load. The worker takes the same arguments and prints
//! the same lines as yt-dlp.exe; without it (or with DOWNLOADMANAGER_NO_WORKER set) yt-dlp.exe runs.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::download::lock;
use crate::tools::{self, ProcessGroup, CREATE_NO_WINDOW};

pub(crate) enum Event {
    /// A line yt-dlp printed (stdout or stderr: both are read the same way).
    Line(String),
    /// The run ended with this exit code (101 = cancelled, -1 = the worker stopped).
    Exit(i32),
}

// ---------------------------------------------------------------- worker

struct Worker {
    stdin: Mutex<std::process::ChildStdin>,
    pending: Mutex<HashMap<u64, mpsc::UnboundedSender<Event>>>,
    next: AtomicU64,
    alive: AtomicBool,
    /// A newer yt-dlp was installed: new runs go to a fresh worker, this one stops when idle.
    stale: AtomicBool,
    update: Mutex<Option<oneshot::Sender<Value>>>,
    child: Mutex<std::process::Child>,
    _group: Option<ProcessGroup>,
}

impl Worker {
    fn send(&self, msg: &Value) -> bool {
        let mut line = msg.to_string();
        line.push('\n');
        let ok = {
            let mut stdin = lock(&self.stdin);
            stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()).is_ok()
        };
        if !ok {
            self.alive.store(false, Ordering::Relaxed);
        }
        ok
    }

    fn stop(&self) {
        self.alive.store(false, Ordering::Relaxed);
        let _ = lock(&self.child).kill();
    }
}

fn worker_files() -> Option<(PathBuf, PathBuf)> {
    if std::env::var_os("DOWNLOADMANAGER_NO_WORKER").is_some() {
        return None;
    }
    let python = tools::find("python\\python")?;
    let script = python.parent()?.parent()?.join("ytdlp_worker.py");
    script.is_file().then_some((python, script))
}

struct Slot {
    worker: Option<Arc<Worker>>,
    /// After a failed start, yt-dlp.exe is used for a while before trying again.
    failed_at: Option<Instant>,
}

static SLOT: LazyLock<tokio::sync::Mutex<Slot>> = LazyLock::new(|| tokio::sync::Mutex::new(Slot { worker: None, failed_at: None }));

/// The running worker, started if needed (None = use yt-dlp.exe).
async fn worker() -> Option<Arc<Worker>> {
    let mut slot = SLOT.lock().await;
    if let Some(w) = &slot.worker {
        if w.alive.load(Ordering::Relaxed) && !w.stale.load(Ordering::Relaxed) {
            return Some(w.clone());
        }
        // Gone, or a newer yt-dlp was installed: new runs go to a fresh worker; an old one
        // finishes its runs and then stops itself.
        if lock(&w.pending).is_empty() {
            w.stop();
        }
        slot.worker = None;
    }
    if slot.failed_at.is_some_and(|t| t.elapsed() < Duration::from_secs(120)) {
        return None;
    }
    let (python, script) = worker_files()?;
    match start(python, script).await {
        Some(w) => {
            slot.failed_at = None;
            slot.worker = Some(w.clone());
            Some(w)
        }
        None => {
            slot.failed_at = Some(Instant::now());
            None
        }
    }
}

/// Starts the worker with plain threads (not tied to any tokio runtime: the worker outlives
/// the request that started it) and waits until yt-dlp is loaded.
async fn start(python: PathBuf, script: PathBuf) -> Option<Arc<Worker>> {
    let mut cmd = std::process::Command::new(python);
    cmd.arg("-X").arg("utf8").arg(&script).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    // Ends with the app (the job closes when the app's process does), also after a crash.
    let group = ProcessGroup::new();
    if let Some(g) = &group {
        g.add_std(&child);
    }
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let worker = Arc::new(Worker {
        stdin: Mutex::new(stdin),
        pending: Mutex::new(HashMap::new()),
        next: AtomicU64::new(1),
        alive: AtomicBool::new(true),
        stale: AtomicBool::new(false),
        update: Mutex::new(None),
        child: Mutex::new(child),
        _group: group,
    });
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let w = worker.clone();
    std::thread::spawn(move || {
        let mut ready = Some(ready_tx);
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            if msg.get("ready").is_some() {
                if let Some(r) = ready.take() {
                    let _ = r.send(());
                }
            } else if let Some(u) = msg.get("update") {
                if let Some(tx) = lock(&w.update).take() {
                    let _ = tx.send(u.clone());
                }
            } else if let Some(id) = msg["id"].as_u64() {
                if let Some(code) = msg["exit"].as_i64() {
                    if let Some(tx) = lock(&w.pending).remove(&id) {
                        let _ = tx.send(Event::Exit(code as i32));
                    }
                    if w.stale.load(Ordering::Relaxed) && lock(&w.pending).is_empty() {
                        w.stop();
                    }
                } else if let Some(text) = msg["line"].as_str() {
                    if let Some(tx) = lock(&w.pending).get(&id) {
                        let _ = tx.send(Event::Line(text.to_string()));
                    }
                }
            }
        }
        // The worker is gone: every run still waiting ends with an error.
        w.alive.store(false, Ordering::Relaxed);
        for (_, tx) in lock(&w.pending).drain() {
            let _ = tx.send(Event::Line("ERROR: the yt-dlp worker stopped".into()));
            let _ = tx.send(Event::Exit(-1));
        }
    });
    match tokio::time::timeout(Duration::from_secs(30), ready_rx).await {
        Ok(Ok(())) => Some(worker),
        _ => {
            worker.stop();
            None
        }
    }
}

/// Starts the worker ahead of the first request (app start).
pub fn warm() {
    std::thread::spawn(|| {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            rt.block_on(worker());
        }
    });
}

/// Installs the newest yt-dlp into the worker's Python; the worker is replaced once idle.
/// Some(version) when an update was installed, None when there was nothing to do (or no worker).
pub fn update_worker() -> Result<Option<String>, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async {
        let Some(w) = worker().await else { return Ok(None) };
        let (tx, rx) = oneshot::channel();
        *lock(&w.update) = Some(tx);
        if !w.send(&json!({ "op": "update" })) {
            return Err("the yt-dlp worker stopped".into());
        }
        let answer = tokio::time::timeout(Duration::from_secs(300), rx).await.map_err(|_| "update timed out".to_string())?.map_err(|_| "the yt-dlp worker stopped".to_string())?;
        if let Some(e) = answer["error"].as_str() {
            return Err(e.to_string());
        }
        if answer["updated"].as_bool() == Some(true) {
            w.stale.store(true, Ordering::Relaxed);
            return Ok(answer["version"].as_str().map(str::to_string));
        }
        Ok(None)
    })
}

// ---------------------------------------------------------------- runs

pub(crate) struct Run {
    kind: Kind,
}

enum Kind {
    Worker { worker: Arc<Worker>, id: u64, rx: mpsc::UnboundedReceiver<Event>, ended: bool },
    Exe(Box<ExeRun>),
}

struct ExeRun {
    child: tokio::process::Child,
    _group: Option<ProcessGroup>,
    out: tokio::io::Split<BufReader<tokio::process::ChildStdout>>,
    err: tokio::io::Split<BufReader<tokio::process::ChildStderr>>,
    out_done: bool,
    err_done: bool,
    exited: bool,
}

impl Run {
    pub(crate) async fn start(args: Vec<OsString>) -> Result<Run, String> {
        if let Some(worker) = worker().await {
            let id = worker.next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::unbounded_channel();
            lock(&worker.pending).insert(id, tx);
            let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            if worker.send(&json!({ "op": "run", "id": id, "args": args })) {
                return Ok(Run { kind: Kind::Worker { worker, id, rx, ended: false } });
            }
            lock(&worker.pending).remove(&id);
        }
        let exe = tools::yt_dlp().ok_or("yt-dlp.exe was not found (put it into the bin folder)")?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(&args)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let group = ProcessGroup::new();
        let mut child = cmd.spawn().map_err(|e| format!("yt-dlp could not be started: {e}"))?;
        if let Some(g) = &group {
            g.add(&child);
        }
        // Split on newlines: names may come in the console's code page (decoded leniently).
        let out = BufReader::new(child.stdout.take().expect("piped")).split(b'\n');
        let err = BufReader::new(child.stderr.take().expect("piped")).split(b'\n');
        Ok(Run { kind: Kind::Exe(Box::new(ExeRun { child, _group: group, out, err, out_done: false, err_done: false, exited: false })) })
    }

    /// Stops the run and waits until it has really ended. The worker stops a run only at its
    /// next progress report; a run started before that (resume) would write into the same
    /// part files as the old one.
    pub(crate) async fn stop(mut self) {
        // yt-dlp.exe: dropping ends its whole process group at once.
        let Kind::Worker { worker, id, .. } = &self.kind else { return };
        if !worker.send(&json!({ "op": "cancel", "id": id })) {
            return;
        }
        let wait = async { while self.next().await.is_some_and(|ev| !matches!(ev, Event::Exit(_))) {} };
        let _ = tokio::time::timeout(Duration::from_secs(30), wait).await;
    }

    /// The next line, or the end of the run (after which None).
    pub(crate) async fn next(&mut self) -> Option<Event> {
        match &mut self.kind {
            Kind::Worker { rx, ended, .. } => {
                if *ended {
                    return None;
                }
                let ev = rx.recv().await.unwrap_or(Event::Exit(-1));
                if matches!(ev, Event::Exit(_)) {
                    *ended = true;
                }
                Some(ev)
            }
            Kind::Exe(e) => loop {
                if e.out_done && e.err_done {
                    if e.exited {
                        return None;
                    }
                    e.exited = true;
                    let code = e.child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
                    return Some(Event::Exit(code));
                }
                let line = tokio::select! {
                    l = e.out.next_segment(), if !e.out_done => match l { Ok(Some(l)) => l, _ => { e.out_done = true; continue } },
                    l = e.err.next_segment(), if !e.err_done => match l { Ok(Some(l)) => l, _ => { e.err_done = true; continue } },
                };
                let text = String::from_utf8_lossy(&line).trim().to_string();
                if !text.is_empty() {
                    return Some(Event::Line(text));
                }
            },
        }
    }
}

impl Drop for Run {
    /// A run left before its end (cancel, timeout) is stopped.
    fn drop(&mut self) {
        if let Kind::Worker { worker, id, ended: false, .. } = &self.kind {
            if lock(&worker.pending).remove(id).is_some() {
                worker.send(&json!({ "op": "cancel", "id": id }));
            }
        }
        // yt-dlp.exe: kill_on_drop and the process group end it.
    }
}

/// Runs yt-dlp to its end: (exit code, stdout+stderr lines).
pub(crate) async fn output(args: Vec<OsString>, limit: Duration) -> Result<(i32, Vec<String>), String> {
    let mut run = Run::start(args).await?;
    let mut lines = Vec::new();
    let collect = async {
        while let Some(ev) = run.next().await {
            match ev {
                Event::Line(l) => lines.push(l),
                Event::Exit(code) => return code,
            }
        }
        -1
    };
    let code = tokio::time::timeout(limit, collect).await.map_err(|_| "Analysis timed out".to_string())?;
    Ok((code, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_starts_and_answers() {
        assert!(worker_files().is_some(), "bin/python or ytdlp_worker.py missing");
        let started = Instant::now();
        assert!(worker().await.is_some(), "worker did not start");
        eprintln!("worker ready in {:?}", started.elapsed());
        let started = Instant::now();
        let (code, lines) = output(vec!["--version".into()], Duration::from_secs(10)).await.unwrap();
        eprintln!("run in {:?}: {lines:?}", started.elapsed());
        assert_eq!(code, 0);
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
