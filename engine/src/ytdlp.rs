//! Runs of yt-dlp.exe. It needs ~1 s to unpack and load, so while videos are being handled a
//! spare one waits, already loaded, for its options on stdin (`--config-locations -`). A spare
//! nobody needed for SPARE_LIFE is closed: nothing runs while the app is idle.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::download::lock;
use crate::tools::{self, ProcessGroup, CREATE_NO_WINDOW};

const SPARE_LIFE: Duration = Duration::from_secs(300);

pub(crate) enum Event {
    /// A line yt-dlp printed (stdout or stderr: both are read the same way).
    Line(String),
    /// The run ended with this exit code.
    Exit(i32),
}

// ---------------------------------------------------------------- temporary files

/// The folder yt-dlp.exe unpacks itself into (30 MB). It removes the files itself, but not
/// when it is stopped; so each run gets its own folder, deleted with the run.
struct UnpackDir(PathBuf);

impl UnpackDir {
    fn new() -> std::io::Result<UnpackDir> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        static SWEEP: Once = Once::new();
        let root = std::env::temp_dir().join("downloadmanager-yt-dlp");
        SWEEP.call_once(|| sweep(&root));
        let dir = root.join(format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir)?;
        Ok(UnpackDir(dir))
    }
}

impl Drop for UnpackDir {
    fn drop(&mut self) {
        let dir = std::mem::take(&mut self.0);
        std::thread::spawn(move || {
            // The files stay locked for a moment after the process was stopped.
            for _ in 0..50 {
                if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
}

/// Removes what an earlier start of the app left behind (it ended while yt-dlp was running).
fn sweep(root: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        // Another copy of the app may just be unpacking into a new one.
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_none_or(|a| a < Duration::from_secs(3600)) {
            continue;
        }
        // Windows refuses to rename a folder with files in use.
        let old = entry.path().with_extension("old");
        if std::fs::rename(entry.path(), &old).is_ok() {
            let _ = std::fs::remove_dir_all(&old);
        }
    }
}

// ---------------------------------------------------------------- runs

pub(crate) struct Run {
    /// Ends yt-dlp and the ffmpeg it started when dropped (before `_unpacked` is deleted).
    group: Option<ProcessGroup>,
    child: tokio::process::Child,
    out: tokio::io::Split<BufReader<tokio::process::ChildStdout>>,
    err: tokio::io::Split<BufReader<tokio::process::ChildStderr>>,
    out_done: bool,
    err_done: bool,
    exited: bool,
    _unpacked: UnpackDir,
}

struct Spare {
    id: u64,
    run: Run,
}

static SPARE: Mutex<Option<Spare>> = Mutex::new(None);

/// Starts the next spare, if none is waiting.
fn prepare_spare() {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut spare = lock(&SPARE);
    if spare.is_some() {
        return;
    }
    let Ok(run) = Run::spawn(&["--config-locations".into(), "-".into()], Stdio::piped()) else { return };
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    *spare = Some(Spare { id, run });
    std::thread::spawn(move || {
        std::thread::sleep(SPARE_LIFE);
        let unused = lock(&SPARE).take_if(|s| s.id == id);
        drop(unused);
    });
}

/// The arguments as the text of a yt-dlp configuration (split like a POSIX shell does).
/// None for other than ASCII text: yt-dlp.exe would read it in the Windows code page.
/// `--` is left out: yt-dlp puts its command line after these, and would take that for URLs.
fn as_config(args: &[OsString]) -> Option<String> {
    let mut text = String::new();
    if args.iter().skip_while(|a| *a != "--").skip(1).any(|a| a.to_string_lossy().starts_with('-')) {
        return None;
    }
    for a in args.iter().filter(|a| *a != "--") {
        let a = a.to_str().filter(|a| a.is_ascii())?;
        text.push('\'');
        text.push_str(&a.replace('\'', r#"'"'"'"#));
        text.push_str("'\n");
    }
    Some(text)
}

/// Gives the arguments to the waiting spare. None = there is none (or it cannot take them).
async fn start_spare(args: &[OsString]) -> Option<Run> {
    let config = as_config(args)?;
    let mut run = lock(&SPARE).take()?.run;
    let mut stdin = run.child.stdin.take()?;
    stdin.write_all(config.as_bytes()).await.ok()?;
    stdin.shutdown().await.ok()?;
    Some(run)
}

impl Run {
    pub(crate) async fn start(args: Vec<OsString>) -> Result<Run, String> {
        let run = match start_spare(&args).await {
            Some(run) => run,
            None => Run::spawn(&args, Stdio::null())?,
        };
        prepare_spare();
        Ok(run)
    }

    fn spawn(args: &[OsString], stdin: Stdio) -> Result<Run, String> {
        let exe = tools::yt_dlp().ok_or("yt-dlp.exe was not found (put it into the bin folder)")?;
        let failed = |e: std::io::Error| format!("yt-dlp could not be started: {e}");
        let unpacked = UnpackDir::new().map_err(failed)?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(["--encoding", "utf-8"])
            .args(args)
            .env("TEMP", &unpacked.0)
            .env("TMP", &unpacked.0)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(stdin);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let group = ProcessGroup::new();
        let mut child = cmd.spawn().map_err(failed)?;
        if let Some(g) = &group {
            g.add(&child);
        }
        // Split on newlines: decoded leniently, line by line.
        let out = BufReader::new(child.stdout.take().expect("piped")).split(b'\n');
        let err = BufReader::new(child.stderr.take().expect("piped")).split(b'\n');
        Ok(Run { group, child, out, err, out_done: false, err_done: false, exited: false, _unpacked: unpacked })
    }

    /// Stops the run and waits until it has really ended: a run started before that (resume)
    /// would find the part files still open.
    pub(crate) async fn stop(mut self) {
        self.group = None;
        let wait = async { while self.next().await.is_some() {} };
        let _ = tokio::time::timeout(Duration::from_secs(10), wait).await;
    }

    /// The next line, or the end of the run (after which None).
    pub(crate) async fn next(&mut self) -> Option<Event> {
        loop {
            if self.out_done && self.err_done {
                if self.exited {
                    return None;
                }
                self.exited = true;
                let code = self.child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
                return Some(Event::Exit(code));
            }
            let line = tokio::select! {
                l = self.out.next_segment(), if !self.out_done => match l { Ok(Some(l)) => l, _ => { self.out_done = true; continue } },
                l = self.err.next_segment(), if !self.err_done => match l { Ok(Some(l)) => l, _ => { self.err_done = true; continue } },
            };
            let text = String::from_utf8_lossy(&line).trim().to_string();
            if !text.is_empty() {
                return Some(Event::Line(text));
            }
        }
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
    use std::time::Instant;

    #[tokio::test]
    async fn spare_takes_the_arguments_unchanged() {
        // --print with a fixed text, for a saved analysis: no network.
        let dir = std::env::temp_dir().join(format!("downloadmanager-spare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = dir.join("it's an info.json");
        std::fs::write(&info, r#"{"id":"1","title":"Türkçe ğüşı 日本","ext":"mp4","url":"http://127.0.0.1:9/a.mp4","extractor":"x","extractor_key":"X","webpage_url":"http://127.0.0.1:9/"}"#).unwrap();
        let args = || -> Vec<OsString> { vec!["--print".into(), r#"a\b "c" 'd' # %(title)s"#.into(), "--load-info-json".into(), info.clone().into()] };
        let expected = r#"a\b "c" 'd' # Türkçe ğüşı 日本"#;

        let started = Instant::now();
        let (code, lines) = output(args(), Duration::from_secs(30)).await.unwrap();
        eprintln!("cold: {:?}", started.elapsed());
        assert!(code == 0 && lines.iter().any(|l| l == expected), "{code} {lines:?}");

        assert!(as_config(&args()).is_some() && lock(&SPARE).is_some());
        tokio::time::sleep(Duration::from_secs(4)).await;
        let started = Instant::now();
        let (code, lines) = output(args(), Duration::from_secs(30)).await.unwrap();
        eprintln!("spare: {:?}", started.elapsed());
        assert!(code == 0 && lines.iter().any(|l| l == expected), "{code} {lines:?}");
        assert!(lines.iter().any(|l| l.contains("STDIN")), "the spare was not used: {lines:?}");

        // A stopped run leaves nothing unpacked behind.
        let run = lock(&SPARE).take().unwrap().run;
        let unpacked = run._unpacked.0.clone();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(std::fs::read_dir(&unpacked).unwrap().next().is_some());
        run.stop().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!unpacked.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_than_ascii_does_not_go_to_the_spare() {
        assert!(as_config(&["-o".into(), "ışık".into()]).is_none());
    }
}
