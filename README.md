# Download Manager

A download manager for Windows that works like IDM. It downloads files over several connections
at once, continues interrupted downloads, and saves videos from web pages through a Chrome/Edge
extension.

## Install

1. Download the `x64-setup.exe` file from [Releases](../../releases/latest) and run it. It installs
   for the current user; no admin rights are needed. yt-dlp and ffmpeg are included.
2. To download from the browser, open `chrome://extensions` (or `edge://extensions`) and turn on
   **Developer mode**.
3. Click **Load unpacked** and select `%LOCALAPPDATA%\Download Manager\extension`.

The installer is not signed, so Windows SmartScreen may show a warning. After updating the app,
click the reload button on the extension's card in `chrome://extensions`.

## Use

- **Files:** click a download link in the browser as usual. Archives, installers, documents, music and
  video files go to Download Manager; hold **Alt** while clicking to let the browser download it.
- **Videos:** click the download icon on the video and pick a quality, or MP3 for the sound only. The
  icon can be turned off for all sites or a single site in the extension's popup.
- **Without the extension:** click **Add URL** or paste a link with **Ctrl+V**.

Closing the window keeps downloads running in the tray. By default the app also starts with Windows
and watches the clipboard for download links; both can be turned off in **Options**.

## Features

- Up to 32 connections per download (8 by default)
- Downloads continue after a lost connection, a crash or a restart, if the server supports resuming
- Queues with start and stop times, and sleep or shutdown when they finish
- Speed limit for all downloads together
- Separate folders by file type, or a folder of your choice per site
- Batch download of numbered files (`file*.zip`) and of all links on a page
- Series download: give one episode's address and the seasons and episodes you want
- Optional checksum check (MD5, SHA-1, SHA-256, SHA-512)

DRM-protected videos (Netflix and similar) cannot be downloaded.

## Development

Building from source, the project layout and how the engine works: [DEVELOPMENT.md](DEVELOPMENT.md).
