//! IDM's "Download all links" / "Download selected links": the links the extension found on a
//! page wait here while the user picks some in the links window (`ui/links.html`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use engine::{AddRequest, Cookie, MediaRequest};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};

use crate::App;

#[derive(Clone, Serialize, Deserialize)]
pub struct Link {
    pub url: String,
    #[serde(default)]
    pub text: String,
}

/// What the extension sends to `/links`.
#[derive(Clone, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    pub links: Vec<Link>,
}

#[derive(Serialize)]
pub struct View {
    page_url: String,
    title: String,
    links: Vec<Link>,
}

fn store() -> std::sync::MutexGuard<'static, HashMap<u64, Page>> {
    static S: OnceLock<Mutex<HashMap<u64, Page>>> = OnceLock::new();
    S.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the page's links and opens the links window.
pub fn open(app: &AppHandle, mut page: Page) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut seen = std::collections::HashSet::new();
    page.links.retain(|l| (l.url.starts_with("http://") || l.url.starts_with("https://")) && seen.insert(l.url.clone()));
    if page.links.is_empty() {
        return;
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    store().insert(id, page);
    crate::pending::create_window_with(app, format!("links-{id}"), format!("links.html?id={id}"), "Download links", (760.0, 480.0), false, true);
}

#[tauri::command]
pub fn get_links(id: u64) -> Result<View, String> {
    let s = store();
    let p = s.get(&id).ok_or("These links are no longer waiting")?;
    Ok(View { page_url: p.page_url.clone(), title: p.title.clone(), links: p.links.clone() })
}

/// Adds the chosen links with the page's Referer, User-Agent and cookies. `start` false puts
/// them into `queue`. Returns the errors of links that could not be added.
#[tauri::command]
pub fn add_links(app: State<App>, id: u64, urls: Vec<String>, start: bool, queue: Option<i64>) -> Result<Vec<String>, String> {
    let page = store().remove(&id).ok_or("These links are no longer waiting")?;
    let mut errors = Vec::new();
    for url in urls {
        let req = MediaRequest {
            url: url.clone(),
            referer: page.page_url.clone(),
            user_agent: page.user_agent.clone(),
            cookies: page.cookies.clone(),
            ..Default::default()
        };
        match app.engine.add(AddRequest { url, headers: req.http_headers(), start, ..Default::default() }) {
            Ok(new) if !start => app.engine.set_queue(&[new], Some(queue.unwrap_or(0))),
            Ok(_) => {}
            Err(e) => errors.push(e.to_string()),
        }
    }
    Ok(errors)
}

#[tauri::command]
pub fn cancel_links(id: u64) {
    store().remove(&id);
}

/// A closed links window drops its links.
pub fn on_window_closed(label: &str) {
    if let Some(id) = label.strip_prefix("links-").and_then(|s| s.parse().ok()) {
        store().remove(&id);
    }
}
