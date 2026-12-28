# Development notes

How Download Manager (Rust + Tauri 2) is built and how it works inside. For installing and using it, see the [README](README.md).

## Layout

- `engine/` – download engine (no UI): multi-connection HTTP with dynamic segmentation, SQLite queue, crash-safe resume. Tested with `cargo test -p engine` against a local server that throttles, drops connections, limits connections and goes silent.
- `src-tauri/` – desktop app: commands, tray icon, single instance, closing the window keeps downloads running.
- `ui/` – plain HTML/CSS/JS front end (no build step): IDM-style main window (`index.html`) and one small progress window per download (`progress.html`, switches to "Download complete").
- `extension/` – Chrome/Edge extension (load unpacked). Talks to the bridge on `127.0.0.1:47821`; starts the app through native messaging (the app registers itself on every start).
- `bin/` – `yt-dlp.exe` (keep it updated: `bin\yt-dlp.exe -U`). ffmpeg/ffprobe are taken from `bin\` or PATH.
- `bin/python/` + `bin/ytdlp_worker.py` – resident yt-dlp (`engine/src/ytdlp.rs`): embedded Python 3.13 (python.org embeddable zip) with `yt-dlp[default,curl-cffi]` in `Lib\site-packages`, started with the app; it takes yt-dlp.exe's arguments as JSON lines and prints the same lines, so a run starts at once instead of ~2 s. Rebuild: unzip `python-3.13.x-embed-amd64.zip` to `bin\python`, `pip install --target bin\python\Lib\site-packages --python-version 3.13 --platform win_amd64 --only-binary=:all: "yt-dlp[default,curl-cffi]"`, add `Lib\site-packages` to `python313._pth`. Daily update: the worker installs the newest yt-dlp wheel (and the yt-dlp-ejs it pins) from PyPI. Without the worker (or with `DOWNLOADMANAGER_NO_WORKER=1`) `yt-dlp.exe` runs as before.
- `bin/yt-dlp-plugins/downloadmanager/` – our own yt-dlp extractors (official plugin mechanism: the official `yt-dlp.exe` loads them from next to itself, and `-U` leaves them alone). `nowtv_tr.py`: NOW TV episodes without the browser.
- `build-tools/` – our own small ffmpeg/ffprobe build (`build-ffmpeg.sh`, sources in `src/`): LGPL, only remuxing, mp3 (LAME) and https, about 10 MB each instead of 217 MB. Run it from Git Bash; it copies the results to `bin\`.

## Build and run

```powershell
cargo test -p engine
cargo build -p downloadmanager
.\target\debug\downloadmanager.exe       # --tray starts hidden in the tray
```

Data: `%APPDATA%\com.ercanworks.downloadmanager\downloadmanager.db`. Partial files are `<name>.mgpart` next to the target file.

## Engine behaviour worth knowing

- The first request is `Range: bytes=0-`; other connections take over the second half of the largest unfinished part, and finished connections do the same, so all connections stay busy to the end.
- A connection whose server stops answering is timed out (30 s) and its part is taken over by a working connection.
- On 429/503 while other connections work, the extra connection steps back and the connection limit drops (e.g. Hetzner allows 2 per IP).
- While a download runs, the saved positions are 30 s old (`PERSIST_LAG`), so that data is already on disk without a flush; stopping flushes and saves the exact positions. A crash or power loss costs about the last 30 s; interrupted downloads continue on the next start.
- `If-Range` with the ETag/Last-Modified prevents mixing data from a changed file.
- TLS is Windows Schannel (`native-tls`) and the User-Agent is `DownloadManager/<version>`: rustls and a fake Chrome User-Agent were both dropped by real servers/network filters during testing.

## Planned phases

1. Engine, queue, resume, list UI – done
2. Video + extension – done: yt-dlp for pages/YouTube/HLS/DASH (node is passed as JS runtime for YouTube); YouTube like IDM: yt-dlp only finds the file addresses of the chosen quality (`-J -f`), the own downloader fetches them in parallel 10 MB ranges and joins video+audio with ffmpeg (`media.rs::youtube_direct`, `hls.rs::run_direct`; falls back to yt-dlp for streams/unknown sizes; network test `cargo test -p engine --test youtube -- --ignored`, needs `bin\` on PATH), plain files found by the extension go to the HTTP engine with the browser's cookies/Referer/User-Agent; small video icon on players (only while "Show download icon on videos" is on, per-site switch)
3. Own HLS downloader – done (`engine/src/hls.rs`): variant by the resolution picked in the panel (closest lower one if missing), separate audio playlists, AES-128, fMP4/BYTERANGE, parallel segments with retries, resume after pause, ffmpeg joins without re-encoding. Live streams and SAMPLE-AES/DRM go to yt-dlp automatically (noted in `logs\download-<id>.log`).
3b. IDM behaviour – done: the extension takes over browser downloads of IDM's file types (Alt+click skips), video menu shows only qualities, every download is confirmed in "Download File Info" (`ui/add.html`, `src-tauri/src/pending.rs`), category folders, start with Windows in the tray. Browser headers (User-Agent, Referer) are dropped automatically if a server cuts the connection because of them.
4. Scheduler (main download queue, start/stop time, days, sleep/shut down when done), global speed limiter (HTTP, HLS and yt-dlp), clipboard monitoring, batch download with `*`, series downloader opened from the app – done
5. Installer: `npx @tauri-apps/cli@2 build` → `target\release\bundle\nsis\Download Manager_<version>_x64-setup.exe` (copied to `release\`) (per-user install; includes `bin\yt-dlp.exe`, `ffmpeg.exe`, `ffprobe.exe` and the extension folder). yt-dlp updates itself once a day.
