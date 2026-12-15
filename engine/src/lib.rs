//! Download Manager engine: multi-connection HTTP downloads with dynamic
//! segmentation, a persistent queue and crash-safe resume.

mod checksum;
mod curl;
mod db;
mod download;
mod filename;
mod hls;
mod hosts;
mod limit;
pub mod links;
mod manager;
mod media;
mod relink;
mod rotator;
mod tools;
mod types;
mod ytdlp;

pub use checksum::parse as parse_checksum;
pub use curl::{is_curl, parse as parse_curl};
pub use filename::{category_folder, from_url as file_name_from_url};
pub use manager::Manager;
pub use media::{Cookie, MediaRequest};
pub use rotator::status as proxy_status;
pub use tools::yt_dlp as yt_dlp_path;
pub use ytdlp::{update_worker as update_ytdlp_worker, warm as warm_ytdlp};
pub use types::{site_excepted, AddRequest, DownloadInfo, Event, Queue, Schedule, Seg, Settings, SiteFolder, State};
