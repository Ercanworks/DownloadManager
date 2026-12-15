//! File name detection, sanitising and reservation of unique names.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use reqwest::Response;

pub const PART_EXT: &str = ".mgpart";

pub fn part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{PART_EXT}"))
}

/// Marks a finished file as downloaded from the internet (Mark-of-the-Web), as browsers do,
/// so Windows applies its usual checks when it is opened. Drives without alternate data
/// streams (FAT32, exFAT) cannot hold the mark: then nothing is written.
pub fn mark_of_the_web(path: &Path, host_url: &str, referrer: &str) {
    if !cfg!(windows) {
        return;
    }
    let mut text = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    for (key, url) in [("ReferrerUrl", referrer), ("HostUrl", host_url)] {
        if url.starts_with("http://") || url.starts_with("https://") {
            text.push_str(&format!("{key}={}\r\n", url.replace(['\r', '\n'], "")));
        }
    }
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = std::fs::write(stream, text);
}

/// Name taken from the last path segment of a URL (used before the server answers).
pub fn from_url(url: &str) -> String {
    let name = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments().and_then(|mut s| s.next_back().map(str::to_owned)))
        .map(|s| percent_decode_str(&s).decode_utf8_lossy().into_owned())
        .unwrap_or_default();
    let name = sanitize(&name);
    if name.is_empty() { "download".into() } else { name }
}

/// Name from Content-Disposition, else the final URL; adds an extension from
/// Content-Type when the name has none.
pub fn from_response(resp: &Response) -> String {
    let header = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let mut name = header
        .as_deref()
        .and_then(parse_disposition)
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| from_url(resp.url().as_str()));
    if Path::new(&name).extension().is_none() {
        let ctype = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        if let Some(ext) = ext_for_mime(ctype) {
            name = format!("{name}.{ext}");
        }
    }
    name
}

fn parse_disposition(h: &str) -> Option<String> {
    let mut plain = None;
    for part in h.split(';').map(str::trim) {
        let Some((key, value)) = part.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if key == "filename*" {
            // RFC 5987: charset'lang'percent-encoded
            let encoded = value.splitn(3, '\'').nth(2).unwrap_or(value);
            return Some(percent_decode_str(encoded.trim_matches('"')).decode_utf8_lossy().into_owned());
        }
        if key == "filename" {
            plain = Some(value.trim_matches('"').to_owned());
        }
    }
    plain
}

fn ext_for_mime(ctype: &str) -> Option<&'static str> {
    let mime = ctype.split(';').next()?.trim().to_ascii_lowercase();
    Some(match mime.as_str() {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-rar-compressed" | "application/vnd.rar" => "rar",
        "application/x-7z-compressed" => "7z",
        "application/pdf" => "pdf",
        "application/x-msdownload" | "application/x-msdos-program" => "exe",
        "application/x-msi" => "msi",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "text/html" => "html",
        "text/plain" => "txt",
        _ => return None,
    })
}

/// Lowercase name without the " (1)" that a free name may have got: "a (2).zip" → "a.zip".
pub fn base_name(name: &str) -> String {
    let path = Path::new(name);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let stem = match stem.rsplit_once(" (") {
        Some((s, n)) if n.ends_with(')') && n[..n.len() - 1].chars().all(|c| c.is_ascii_digit()) && n.len() > 1 => s.to_string(),
        _ => stem,
    };
    format!("{stem}{ext}").to_lowercase()
}

/// A name under which a web page is a fair answer (no extension, or a page extension).
pub fn is_page_name(name: &str) -> bool {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext {
        None => true,
        Some(e) => ["html", "htm", "xhtml", "shtml", "mht", "mhtml", "php", "asp", "aspx", "jsp", "cgi"].contains(&e.as_str()),
    }
}

/// IDM's categories: the subfolder of the download folder a file goes to ("" = General).
pub fn category_folder(name: &str) -> &'static str {
    let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "gzip" | "bz2" | "xz" | "arj" | "lzh" | "sit" | "sitx" | "sea" | "ace" | "z" | "r00" | "r01" | "iso" | "img" => "Compressed",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pps" | "txt" | "rtf" | "odt" | "ods" | "epub" | "csv" => "Documents",
        "mp3" | "m4a" | "aac" | "flac" | "wav" | "wma" | "ogg" | "opus" | "aif" | "ra" | "mpa" => "Music",
        "exe" | "msi" | "msu" | "apk" | "msix" | "appx" | "dmg" => "Programs",
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "3gp" | "mpg" | "mpeg" | "mpe" | "ogv" | "qt" | "rm" | "rmvb" | "asf" | "ts" => "Video",
        _ => "",
    }
}

/// Makes a string safe as a Windows file name.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let mut cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_owned();
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        cleaned.insert(0, '_');
    }
    if cleaned.chars().count() > 200 {
        let ext = Path::new(&cleaned).extension().map(|e| e.to_string_lossy().into_owned());
        let mut short: String = cleaned.chars().take(180).collect();
        if let Some(ext) = ext.filter(|e| e.len() <= 10) {
            short = format!("{short}.{ext}");
        }
        cleaned = short;
    }
    cleaned
}

/// "name.ext", "name (1).ext", "name (2).ext", ...
fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let path = Path::new(name);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    std::iter::once(name.to_owned()).chain((1..).map(move |i| format!("{stem} ({i}){ext}")))
}

/// Creates `<name>.mgpart` exclusively for a name whose final file does not exist yet.
pub fn reserve(dir: &Path, name: &str) -> io::Result<(String, File)> {
    std::fs::create_dir_all(dir)?;
    for candidate in candidates(name).take(10_000) {
        if dir.join(&candidate).exists() {
            continue;
        }
        match OpenOptions::new().read(true).write(true).create_new(true).open(part_path(dir, &candidate)) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free file name"))
}

/// First name that does not exist in `dir` (used when renaming a finished part file).
pub fn unique_final(dir: &Path, name: &str) -> String {
    candidates(name).find(|c| !dir.join(c).exists()).unwrap_or_else(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition() {
        assert_eq!(parse_disposition("attachment; filename=\"a b.zip\"").as_deref(), Some("a b.zip"));
        assert_eq!(
            parse_disposition("attachment; filename=\"x.zip\"; filename*=UTF-8''%C3%A7%C4%B1kt%C4%B1.zip").as_deref(),
            Some("çıktı.zip")
        );
    }

    #[test]
    fn base_names_and_pages() {
        assert_eq!(base_name("Film (2).MKV"), "film.mkv");
        assert_eq!(base_name("a (b).zip"), "a (b).zip");
        assert_eq!(base_name("a ().zip"), "a ().zip");
        assert!(is_page_name("index.php") && is_page_name("download") && !is_page_name("setup.exe"));
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("a/b:c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize("con.txt"), "_con.txt");
        assert_eq!(sanitize("name. "), "name");
        assert_eq!(from_url("https://x.com/dir/file%20name.iso?x=1"), "file name.iso");
        assert_eq!(from_url("https://x.com/"), "download");
    }
}
