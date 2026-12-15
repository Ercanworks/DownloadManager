//! SQLite persistence: downloads, their segments and settings.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::types::{Record, Seg, State};

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS downloads(
                 id INTEGER PRIMARY KEY,
                 url TEXT NOT NULL,
                 file_name TEXT NOT NULL,
                 name_fixed INTEGER NOT NULL,
                 dir TEXT NOT NULL,
                 total INTEGER,
                 state TEXT NOT NULL,
                 error TEXT,
                 resumable INTEGER NOT NULL,
                 started INTEGER NOT NULL,
                 validator TEXT,
                 headers TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 completed_at INTEGER,
                 position INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS segments(
                 download_id INTEGER NOT NULL,
                 start INTEGER NOT NULL,
                 end INTEGER NOT NULL,
                 pos INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS segments_download ON segments(download_id);
             CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        // Columns added after the first release.
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN media TEXT", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN later INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN queue INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN speed_limit INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN checksum TEXT", []);
        Ok(Db { conn })
    }

    pub fn insert(&self, r: &Record) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO downloads(url, file_name, name_fixed, dir, total, state, error, resumable, started,
                 validator, headers, created_at, completed_at, position, media, later, queue, speed_limit, checksum)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                r.url,
                r.file_name,
                r.name_fixed,
                r.dir,
                r.total,
                r.state.as_str(),
                r.error,
                r.resumable,
                r.started,
                r.validator,
                serde_json::to_string(&r.headers).unwrap_or_else(|_| "[]".into()),
                r.created_at,
                r.completed_at,
                r.position,
                r.media.as_ref().and_then(|m| serde_json::to_string(m).ok()),
                r.later,
                r.queue,
                r.speed_limit_kb,
                r.checksum
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update(&self, r: &Record) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE downloads SET file_name=?2, name_fixed=?3, total=?4, state=?5, error=?6, resumable=?7,
                 started=?8, validator=?9, completed_at=?10, later=?11, queue=?12, url=?13, headers=?14, speed_limit=?15, checksum=?16 WHERE id=?1",
            params![
                r.id,
                r.file_name,
                r.name_fixed,
                r.total,
                r.state.as_str(),
                r.error,
                r.resumable,
                r.started,
                r.validator,
                r.completed_at,
                r.later,
                r.queue,
                r.url,
                serde_json::to_string(&r.headers).unwrap_or_else(|_| "[]".into()),
                r.speed_limit_kb,
                r.checksum
            ],
        )?;
        Ok(())
    }

    pub fn save_segments(&mut self, id: i64, segs: &[Seg]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM segments WHERE download_id=?1", [id])?;
        {
            let mut stmt = tx.prepare("INSERT INTO segments(download_id, start, end, pos) VALUES (?1, ?2, ?3, ?4)")?;
            // Unknown-length downloads use u64::MAX as end; they are never resumed, so skip them.
            for s in segs.iter().filter(|s| s.end <= i64::MAX as u64) {
                stmt.execute(params![id, s.start, s.end, s.pos])?;
            }
        }
        tx.commit()
    }

    pub fn delete(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM segments WHERE download_id=?1", [id])?;
        self.conn.execute("DELETE FROM downloads WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn load_all(&self) -> rusqlite::Result<Vec<(Record, Vec<Seg>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url, file_name, name_fixed, dir, total, state, error, resumable, started, validator,
                 headers, created_at, completed_at, position, media, later, queue, speed_limit, checksum FROM downloads ORDER BY position",
        )?;
        let records = stmt
            .query_map([], |row| {
                let headers: String = row.get(11)?;
                let state: String = row.get(6)?;
                Ok(Record {
                    id: row.get(0)?,
                    url: row.get(1)?,
                    file_name: row.get(2)?,
                    name_fixed: row.get(3)?,
                    dir: row.get(4)?,
                    total: row.get(5)?,
                    state: State::parse(&state),
                    error: row.get(7)?,
                    resumable: row.get(8)?,
                    started: row.get(9)?,
                    validator: row.get(10)?,
                    headers: serde_json::from_str(&headers).unwrap_or_default(),
                    created_at: row.get(12)?,
                    completed_at: row.get(13)?,
                    position: row.get(14)?,
                    media: row.get::<_, Option<String>>(15)?.and_then(|m| serde_json::from_str(&m).ok()),
                    later: row.get(16)?,
                    queue: row.get(17)?,
                    speed_limit_kb: row.get(18)?,
                    checksum: row.get(19)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut seg_stmt = self.conn.prepare("SELECT start, end, pos FROM segments WHERE download_id=?1 ORDER BY start")?;
        records
            .into_iter()
            .map(|r| {
                let segs = seg_stmt
                    .query_map([r.id], |row| Ok(Seg { start: row.get(0)?, end: row.get(1)?, pos: row.get(2)? }))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((r, segs))
            })
            .collect()
    }

    pub fn max_position(&self) -> rusqlite::Result<i64> {
        self.conn.query_row("SELECT COALESCE(MAX(position), 0) FROM downloads", [], |r| r.get(0))
    }

    pub fn get_setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).optional()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}
