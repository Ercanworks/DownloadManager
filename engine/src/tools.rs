//! External programs (yt-dlp, ffmpeg, ffprobe, node) and process lifetime.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Hides the console window of child processes.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `bin\` next to the executable (also further up, for builds and tests under `target\`), then PATH.
pub fn find(name: &str) -> Option<PathBuf> {
    let file = format!("{name}.exe");
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(7) {
            let candidate = dir.join("bin").join(&file);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(&file)).find(|p| p.is_file())
}

pub fn yt_dlp() -> Option<PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| find("yt-dlp")).clone()
}

pub fn ffmpeg() -> Option<PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| find("ffmpeg")).clone()
}

pub fn ffprobe() -> Option<PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| find("ffprobe")).clone()
}

/// YouTube needs a JavaScript runtime; yt-dlp only looks for deno by default.
pub fn js_runtime_args() -> Vec<String> {
    static P: OnceLock<Vec<String>> = OnceLock::new();
    P.get_or_init(|| {
        if find("deno").is_some() {
            Vec::new()
        } else if let Some(node) = find("node") {
            vec!["--js-runtimes".into(), format!("node:{}", node.display())]
        } else {
            Vec::new()
        }
    })
    .clone()
}

pub fn file_url(path: &Path) -> String {
    format!("file:///{}", path.display().to_string().replace('\\', "/"))
}

/// Kills every process assigned to it (including their children) when dropped,
/// so no ffmpeg or yt-dlp is left running after a cancel or a crash of the app.
pub struct ProcessGroup {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

unsafe impl Send for ProcessGroup {}
unsafe impl Sync for ProcessGroup {}

impl ProcessGroup {
    #[cfg(windows)]
    pub fn new() -> Option<ProcessGroup> {
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            Some(ProcessGroup { handle })
        }
    }

    #[cfg(windows)]
    pub fn add(&self, child: &tokio::process::Child) {
        if let Some(raw) = child.raw_handle() {
            unsafe {
                windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.handle, raw as _);
            }
        }
    }
}

#[cfg(windows)]
impl ProcessGroup {
    pub fn add_std(&self, child: &std::process::Child) {
        use std::os::windows::io::AsRawHandle;
        unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.handle, child.as_raw_handle() as _);
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, 1);
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}
