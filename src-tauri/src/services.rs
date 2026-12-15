//! Background services of the app: the scheduler for the main queue, clipboard
//! monitoring, the daily yt-dlp update and opening the series downloader.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Local, Timelike};
use engine::Manager;
use tauri::AppHandle;

use crate::pending::{self, Pending};

const NO_WINDOW: u32 = 0x0800_0000;

/// Queues that run (started by their scheduler or "Start Queue"), so their "when done"
/// action runs once they have finished.
static RUNNING: Mutex<Option<HashSet<i64>>> = Mutex::new(None);

fn running() -> std::sync::MutexGuard<'static, Option<HashSet<i64>>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn start_queue(engine: &Manager, q: i64) {
    if engine.start_queue(q) > 0 {
        running().get_or_insert_default().insert(q);
    }
}

pub fn stop_queue(engine: &Manager, q: i64) {
    running().get_or_insert_default().remove(&q);
    engine.stop_queue(q);
}

pub fn spawn_scheduler(app: AppHandle, engine: Arc<Manager>) {
    std::thread::spawn(move || {
        let mut last_minute = String::new();
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let settings = engine.settings();
            let queues: Vec<(i64, engine::Schedule)> = std::iter::once((0, settings.schedule.clone()))
                .chain(settings.queues.iter().map(|q| (q.id, q.schedule.clone())))
                .collect();
            let now = Local::now();
            let minute = format!("{:02}:{:02}", now.hour(), now.minute());
            let new_minute = minute != last_minute;
            last_minute = minute.clone();
            for (q, s) in queues {
                if new_minute {
                    let today = s.days.is_empty() || s.days.contains(&(now.weekday().num_days_from_monday() as u8));
                    if today && s.start_on && minute == s.start_at {
                        start_queue(&engine, q);
                    }
                    if today && s.stop_on && minute == s.stop_at {
                        stop_queue(&engine, q);
                    }
                }
                let finished = running().as_ref().is_some_and(|r| r.contains(&q)) && !engine.queue_busy(q);
                if finished {
                    running().get_or_insert_default().remove(&q);
                    when_done(&app, &s.when_done);
                }
            }
        }
    });
}

pub fn when_done(app: &AppHandle, action: &str) {
    match action {
        "exit" => app.exit(0),
        "sleep" => {
            let _ = Command::new("rundll32.exe").args(["powrprof.dll,SetSuspendState", "0,1,0"]).creation_flags(NO_WINDOW).spawn();
        }
        // A minute's warning; `shutdown /a` cancels it.
        "shutdown" => {
            let _ = Command::new("shutdown")
                .args(["/s", "/t", "60", "/c", "Download Manager: all downloads in the queue have finished."])
                .creation_flags(NO_WINDOW)
                .spawn();
        }
        _ => {}
    }
}

/// File types offered from the clipboard (the same list the extension takes over).
const DOWNLOAD_EXT: &str = "3gp 7z aac ace aif apk arj asf avi bin bz2 doc docx exe gz gzip img iso lzh m4a m4v mkv mov mp3 mp4 \
    mpa mpe mpeg mpg msi msu ogg ogv pdf plj pps ppt pptx qt r00 r01 ra rar rm rmvb sea sit sitx tar tif tiff wav webm wma wmv xls xlsx xz z zip";

fn download_link(text: &str) -> Option<String> {
    let text = text.trim();
    if text.contains(char::is_whitespace) {
        return None;
    }
    let url = reqwest::Url::parse(text).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let name = url.path_segments()?.next_back()?.to_ascii_lowercase();
    let ext = name.rsplit_once('.')?.1;
    DOWNLOAD_EXT.split(' ').any(|e| e == ext).then(|| url.to_string())
}

/// IDM's clipboard monitoring: a copied download link opens "Download File Info".
pub fn spawn_clipboard(app: AppHandle, engine: Arc<Manager>) {
    std::thread::spawn(move || {
        let Ok(mut clipboard) = arboard::Clipboard::new() else { return };
        // What is already on the clipboard at start is not offered.
        let mut last = clipboard.get_text().unwrap_or_default();
        loop {
            std::thread::sleep(Duration::from_millis(800));
            let Ok(text) = clipboard.get_text() else { continue };
            if text == last {
                continue;
            }
            last = text.clone();
            if !engine.settings().clipboard_monitor {
                continue;
            }
            let Some(url) = download_link(&text) else { continue };
            // Links copied from Download Manager's own list are not offered again.
            if engine.list().iter().any(|d| d.url == url) {
                continue;
            }
            let file_name = engine::file_name_from_url(&url);
            pending::open(&app, Pending::File { url, file_name, headers: Vec::new(), size: None, site: None });
        }
    });
}

/// yt-dlp follows site changes (YouTube above all): update it once a day.
pub fn spawn_ytdlp_update(data_dir: std::path::PathBuf) {
    std::thread::spawn(move || {
        let marker = data_dir.join("yt-dlp-updated");
        let fresh = std::fs::metadata(&marker)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().unwrap_or_default() < Duration::from_secs(24 * 3600));
        if fresh {
            return;
        }
        // The resident yt-dlp (worker) and yt-dlp.exe, which stands in when the worker is missing.
        let worker_ok = engine::update_ytdlp_worker().is_ok();
        let exe_ok = engine::yt_dlp_path().is_none_or(|exe| Command::new(exe).arg("-U").creation_flags(NO_WINDOW).output().is_ok_and(|o| o.status.success()));
        if worker_ok && exe_ok {
            let _ = std::fs::write(&marker, b"");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_links() {
        assert!(download_link("https://x.com/a/setup.EXE").is_some());
        assert!(download_link(" https://x.com/file.zip?x=1 ").is_some());
        assert!(download_link("https://x.com/page.html").is_none());
        assert!(download_link("see https://x.com/a.zip").is_none());
        assert!(download_link("C:\\a.zip").is_none());
    }
}
