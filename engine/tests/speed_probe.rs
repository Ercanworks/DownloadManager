//! Measures the shown speed against a server sending at a steady (or, with PROBE_JITTER=1,
//! jittery) rate. Run: PROBE_MB=2500 PROBE_RATE=15 PROBE_JITTER=1 cargo test --release
//! --test speed_probe -- --ignored --nocapture

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::{AddRequest, Event, Manager, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn env(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn probe() {
    let len: u64 = (env("PROBE_MB", 600.0) as u64) << 20;
    let rate = env("PROBE_RATE", 5.0) * 1048576.0;
    let jitter = env("PROBE_JITTER", 0.0) > 0.0;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/big.bin", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut sock, peer) = listener.accept().await.unwrap();
            let mut seed = peer.port() as u64 * 0x9E3779B97F4A7C15 + 1;
            let total = len;
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_lowercase();
                let (a, b) = req
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| r.trim().split_once('-'))
                    .map(|(a, b)| (a.parse::<u64>().unwrap(), b.parse::<u64>().map(|e| e + 1).unwrap_or(total).min(total)))
                    .unwrap_or((0, total));
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{}/{total}\r\nContent-Length: {}\r\nETag: \"v\"\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    b - 1,
                    b - a
                );
                if sock.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let chunk = vec![7u8; 64 * 1024];
                let mut due = Instant::now();
                let mut sent = 0u64;
                let mut factor = 1.0;
                while a + sent < b {
                    let n = (chunk.len() as u64).min(b - a - sent) as usize;
                    if sock.write_all(&chunk[..n]).await.is_err() {
                        return;
                    }
                    sent += n as u64;
                    if jitter && sent % (1 << 20) < 65536 {
                        // Every MB: a new rate between 30% and 170%, sometimes a 0.5 s stall.
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        factor = 0.3 + (seed % 1400) as f64 / 1000.0;
                        if seed % 25 == 0 {
                            due += Duration::from_millis(500);
                        }
                    }
                    due += Duration::from_secs_f64(n as f64 / (rate * factor));
                    tokio::time::sleep_until(due.into()).await;
                }
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("mg-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log: Arc<Mutex<Vec<(Instant, u64, u64)>>> = Arc::default();
    let l = log.clone();
    let m = Manager::with_timeout(&dir.join("t.db"), Duration::from_secs(5), move |e| {
        if let Event::Updated(list) = e {
            for d in list {
                if d.state == State::Downloading {
                    l.lock().unwrap().push((Instant::now(), d.speed, d.downloaded));
                }
            }
        }
    })
    .unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("out").to_string_lossy().into_owned();
    m.set_settings(s).unwrap();
    let id = m.add(AddRequest { url, start: true, ..Default::default() }).unwrap();
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let d = m.list().into_iter().find(|d| d.id == id).unwrap();
        if matches!(d.state, State::Completed | State::Error) {
            break;
        }
    }
    let log = log.lock().unwrap();
    let t0 = log[0].0;
    let mut prev: Option<(Instant, u64)> = None;
    for (t, speed, done) in log.iter() {
        let gap = prev.map(|(pt, _)| (*t - pt).as_millis()).unwrap_or(0);
        let inst = prev.map(|(pt, pd)| (done - pd) as f64 / (*t - pt).as_secs_f64() / 1048576.0).unwrap_or(0.0);
        println!("{:6} ms  gap {:4}  shown {:6.2} MB/s  instant {:6.2}", (*t - t0).as_millis(), gap, *speed as f64 / 1048576.0, inst);
        prev = Some((*t, *done));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
