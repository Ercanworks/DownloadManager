//! The icons Windows shows for files and folders (Explorer's own), as PNG data URLs
//! for the download list, the category tree and the dialogs.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

/// `target`: "folder", a file type like ".zip", or the full path of an existing file
/// (programs have their own icon).
#[tauri::command]
pub fn file_icon(target: String, large: bool) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<(String, bool), Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = (target.to_ascii_lowercase(), large);
    if let Some(hit) = cache.lock().ok()?.get(&key) {
        return hit.clone();
    }
    let url = shell_icon(&target, large).and_then(|(w, h, rgba)| png_data_url(w, h, &rgba));
    cache.lock().ok()?.insert(key, url.clone());
    url
}

fn shell_icon(target: &str, large: bool) -> Option<(u32, u32, Vec<u8>)> {
    let (name, attrs, by_type) = match target {
        "folder" => ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY, true),
        t if t.starts_with('.') => (format!("file{t}"), FILE_ATTRIBUTE_NORMAL, true),
        t => (t.to_string(), 0, false),
    };
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let size = if large { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
    let flags = SHGFI_ICON | size | if by_type { SHGFI_USEFILEATTRIBUTES } else { 0 };
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let ok = SHGetFileInfoW(wide.as_ptr(), attrs, &mut info, std::mem::size_of::<SHFILEINFOW>() as u32, flags);
        if ok == 0 || info.hIcon.is_null() {
            return None;
        }
        let pixels = icon_pixels(info.hIcon);
        DestroyIcon(info.hIcon);
        pixels
    }
}

/// RGBA pixels of an icon (with transparency, also for old icons that only have a mask).
unsafe fn icon_pixels(icon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(icon, &mut ii) == 0 {
            return None;
        }
        let result = (|| {
            let mut bm: BITMAP = std::mem::zeroed();
            if GetObjectW(ii.hbmColor, std::mem::size_of::<BITMAP>() as i32, &mut bm as *mut _ as *mut _) == 0 {
                return None;
            }
            let (w, h) = (bm.bmWidth, bm.bmHeight);
            let read = |bitmap| {
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB as u32,
                    ..std::mem::zeroed()
                };
                let mut buf = vec![0u8; (w * h * 4) as usize];
                let dc = CreateCompatibleDC(std::ptr::null_mut());
                let lines = GetDIBits(dc, bitmap, 0, h as u32, buf.as_mut_ptr() as *mut _, &mut bi, DIB_RGB_COLORS);
                DeleteDC(dc);
                (lines != 0).then_some(buf)
            };
            let mut px = read(ii.hbmColor)?;
            if !px.chunks(4).any(|p| p[3] != 0) {
                // No alpha channel: the mask is white where the icon is transparent.
                let mask = read(ii.hbmMask)?;
                for (p, m) in px.chunks_mut(4).zip(mask.chunks(4)) {
                    p[3] = if m[0] > 127 { 0 } else { 255 };
                }
            }
            for p in px.chunks_mut(4) {
                p.swap(0, 2); // BGRA -> RGBA
            }
            Some((w as u32, h as u32, px))
        })();
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor as _);
        }
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask as _);
        }
        result
    }
}

fn png_data_url(w: u32, h: u32, rgba: &[u8]) -> Option<String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(rgba).ok()?;
    }
    Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(out)))
}
