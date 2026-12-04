use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use uuid::Uuid;

use crate::model::{BoundingBox, DetectionEvent, RecordingSegment};

#[derive(Debug, Default, Clone)]
pub struct SegmentFilter {
    pub camera_id: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub tier: Option<String>,
    pub limit: i64,
}

#[derive(Debug, Default, Clone)]
pub struct EventFilter {
    pub camera_id: Option<String>,
    pub label: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub min_confidence: Option<f32>,
    pub limit: i64,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -16000;

            CREATE TABLE IF NOT EXISTS segments (
                id TEXT PRIMARY KEY,
                camera_id TEXT NOT NULL,
                file_path TEXT NOT NULL,
                start_time TEXT NOT NULL,
                end_time TEXT,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                codec TEXT NOT NULL DEFAULT 'h264',
                width INTEGER NOT NULL DEFAULT 0,
                height INTEGER NOT NULL DEFAULT 0,
                tier TEXT NOT NULL DEFAULT 'hot',
                locked INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_segments_cam_time
                ON segments(camera_id, start_time DESC);
            CREATE INDEX IF NOT EXISTS idx_segments_tier_time
                ON segments(tier, start_time ASC);

            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                camera_id TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                label TEXT NOT NULL,
                confidence REAL NOT NULL,
                zone_id TEXT,
                thumbnail_path TEXT,
                clip_segment_id TEXT,
                boxes_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE INDEX IF NOT EXISTS idx_events_cam_time
                ON events(camera_id, timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_events_label_time
                ON events(label, timestamp DESC);
            ",
        )?;

        // Safe migration for existing databases created before `locked` column existed
        let _ = conn.execute(
            "ALTER TABLE segments ADD COLUMN locked INTEGER NOT NULL DEFAULT 0",
            [],
        );

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn insert_segment(&self, seg: &RecordingSegment) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "INSERT INTO segments (id, camera_id, file_path, start_time, end_time, duration_ms, size_bytes, codec, width, height, tier, locked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                seg.id.to_string(),
                seg.camera_id,
                seg.file_path,
                seg.start_time.to_rfc3339(),
                seg.end_time.map(|t| t.to_rfc3339()),
                seg.duration_ms,
                seg.size_bytes,
                seg.codec,
                seg.width,
                seg.height,
                seg.tier,
                if seg.locked { 1i32 } else { 0i32 },
            ],
        )?;
        Ok(())
    }

    pub fn finish_segment(
        &self,
        id: Uuid,
        end_time: DateTime<Utc>,
        duration_ms: i64,
        size_bytes: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "UPDATE segments SET end_time = ?2, duration_ms = ?3, size_bytes = ?4 WHERE id = ?1",
            params![id.to_string(), end_time.to_rfc3339(), duration_ms, size_bytes],
        )?;
        Ok(())
    }

    /// Reconciles any `end_time IS NULL` segments left open from a previous unclean shutdown:
    /// updates their `size_bytes` and `end_time` from disk metadata, or drops empty 0-byte stubs.
    pub fn reconcile_orphaned_segments(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, file_path, start_time FROM segments WHERE end_time IS NULL",
        )?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut fixed = 0usize;
        for (id_s, file_path, start_s) in rows {
            let meta = std::fs::metadata(&file_path).ok();
            let size = meta.as_ref().map(|m| m.len() as i64).unwrap_or(0);
            if size == 0 {
                let _ = std::fs::remove_file(&file_path);
                let _ = conn.execute("DELETE FROM segments WHERE id = ?1", params![id_s]);
                fixed += 1;
                continue;
            }
            let start_dt = DateTime::parse_from_rfc3339(&start_s)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let end_dt = meta
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(Utc::now)
                .max(start_dt);
            let dur_ms = (end_dt - start_dt).num_milliseconds().max(1000);
            let _ = conn.execute(
                "UPDATE segments SET end_time = ?2, duration_ms = ?3, size_bytes = ?4 WHERE id = ?1",
                params![id_s, end_dt.to_rfc3339(), dur_ms, size],
            );
            fixed += 1;
        }
        Ok(fixed)
    }

    pub fn move_segment_tier(&self, id: Uuid, new_tier: &str, new_path: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "UPDATE segments SET tier = ?2, file_path = ?3 WHERE id = ?1",
            params![id.to_string(), new_tier, new_path],
        )?;
        Ok(())
    }

    pub fn query_segments(&self, filter: &SegmentFilter) -> Result<Vec<RecordingSegment>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let limit = if filter.limit <= 0 { 200 } else { filter.limit };
        let from_s = filter.from.map(|t| t.to_rfc3339());
        let to_s = filter.to.map(|t| t.to_rfc3339());

        let mut stmt = conn.prepare(
            "SELECT id, camera_id, file_path, start_time, end_time, duration_ms, size_bytes, codec, width, height, tier, locked
             FROM segments
             WHERE (?1 IS NULL OR camera_id = ?1)
               AND (?2 IS NULL OR start_time >= ?2)
               AND (?3 IS NULL OR start_time <= ?3)
               AND (?4 IS NULL OR tier = ?4)
             ORDER BY start_time DESC
             LIMIT ?5",
        )?;
        let mut rows = stmt.query(params![
            filter.camera_id.as_deref(),
            from_s.as_deref(),
            to_s.as_deref(),
            filter.tier.as_deref(),
            limit,
        ])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_segment_row(row)?);
        }
        Ok(out)
    }

    pub fn list_segments(
        &self,
        camera_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<RecordingSegment>> {
        self.query_segments(&SegmentFilter {
            camera_id: camera_id.map(str::to_string),
            limit,
            ..Default::default()
        })
    }

    pub fn get_segment(&self, id: Uuid) -> Result<Option<RecordingSegment>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, camera_id, file_path, start_time, end_time, duration_ms, size_bytes, codec, width, height, tier, locked
             FROM segments WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.to_string()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(read_segment_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn insert_event(&self, ev: &DetectionEvent) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let boxes_json = serde_json::to_string(&ev.boxes)?;
        conn.execute(
            "INSERT INTO events (id, camera_id, timestamp, duration_ms, label, confidence, zone_id, thumbnail_path, clip_segment_id, boxes_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                ev.id.to_string(),
                ev.camera_id,
                ev.timestamp.to_rfc3339(),
                ev.duration_ms,
                ev.label,
                ev.confidence,
                ev.zone_id,
                ev.thumbnail_path,
                ev.clip_segment_id.map(|u| u.to_string()),
                boxes_json,
            ],
        )?;
        Ok(())
    }

    pub fn query_events(&self, filter: &EventFilter) -> Result<Vec<DetectionEvent>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let limit = if filter.limit <= 0 { 200 } else { filter.limit };
        let from_s = filter.from.map(|t| t.to_rfc3339());
        let to_s = filter.to.map(|t| t.to_rfc3339());
        let mut stmt = conn.prepare(
            "SELECT id, camera_id, timestamp, duration_ms, label, confidence, zone_id, thumbnail_path, clip_segment_id, boxes_json
             FROM events
             WHERE (?1 IS NULL OR camera_id = ?1)
               AND (?2 IS NULL OR label = ?2)
               AND (?3 IS NULL OR timestamp >= ?3)
               AND (?4 IS NULL OR timestamp <= ?4)
               AND (?5 IS NULL OR confidence >= ?5)
             ORDER BY timestamp DESC
             LIMIT ?6",
        )?;
        let mut rows = stmt.query(params![
            filter.camera_id.as_deref(),
            filter.label.as_deref(),
            from_s.as_deref(),
            to_s.as_deref(),
            filter.min_confidence,
            limit,
        ])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id_str: String = row.get(0)?;
            let ts_str: String = row.get(2)?;
            let seg_str: Option<String> = row.get(8)?;
            let boxes_json: String = row.get(9)?;
            let boxes: Vec<BoundingBox> = serde_json::from_str(&boxes_json).unwrap_or_default();
            out.push(DetectionEvent {
                id: Uuid::parse_str(&id_str)?,
                camera_id: row.get(1)?,
                timestamp: DateTime::parse_from_rfc3339(&ts_str)?.with_timezone(&Utc),
                duration_ms: row.get(3)?,
                label: row.get(4)?,
                confidence: row.get(5)?,
                zone_id: row.get(6)?,
                thumbnail_path: row.get(7)?,
                clip_segment_id: match seg_str {
                    Some(s) => Some(Uuid::parse_str(&s)?),
                    None => None,
                },
                boxes,
            });
        }
        Ok(out)
    }

    pub fn list_events(
        &self,
        camera_id: Option<&str>,
        label: Option<&str>,
        limit: i64,
    ) -> Result<Vec<DetectionEvent>> {
        self.query_events(&EventFilter {
            camera_id: camera_id.map(str::to_string),
            label: label.map(str::to_string),
            limit,
            ..Default::default()
        })
    }

    pub fn total_tier_bytes(&self, tier: &str) -> Result<i64> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM segments WHERE tier = ?1",
            params![tier],
            |r| r.get(0),
        )?;
        Ok(total)
    }

    pub fn total_hot_bytes(&self) -> Result<i64> {
        self.total_tier_bytes("hot")
    }

    pub fn oldest_tier_segments(&self, tier: &str, limit: i64) -> Result<Vec<RecordingSegment>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, camera_id, file_path, start_time, end_time, duration_ms, size_bytes, codec, width, height, tier, locked
             FROM segments WHERE tier = ?1 AND end_time IS NOT NULL AND locked = 0 ORDER BY start_time ASC LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![tier, limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_segment_row(row)?);
        }
        Ok(out)
    }

    pub fn oldest_hot_segments(&self, limit: i64) -> Result<Vec<RecordingSegment>> {
        self.oldest_tier_segments("hot", limit)
    }

    pub fn expired_segments(
        &self,
        older_than: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<RecordingSegment>> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, camera_id, file_path, start_time, end_time, duration_ms, size_bytes, codec, width, height, tier, locked
             FROM segments WHERE end_time IS NOT NULL AND locked = 0 AND start_time < ?1 ORDER BY start_time ASC LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![older_than.to_rfc3339(), limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_segment_row(row)?);
        }
        Ok(out)
    }

    pub fn set_segment_locked(&self, id: Uuid, locked: bool) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute(
            "UPDATE segments SET locked = ?2 WHERE id = ?1",
            params![id.to_string(), if locked { 1i32 } else { 0i32 }],
        )?;
        Ok(())
    }

    pub fn set_segments_locked(&self, ids: &[Uuid], locked: bool) -> Result<usize> {
        let conn = self.conn.lock().expect("db lock poisoned");
        let flag = if locked { 1i32 } else { 0i32 };
        let mut count = 0;
        for id in ids {
            count += conn.execute(
                "UPDATE segments SET locked = ?2 WHERE id = ?1",
                params![id.to_string(), flag],
            )?;
        }
        Ok(count)
    }

    /// Deletes a batch of segments (both `.mp4` files on disk and DB rows).
    /// Returns `(deleted_count, skipped_locked_count)`.
    pub fn delete_segments_with_files(
        &self,
        ids: &[Uuid],
        allow_locked: bool,
    ) -> Result<(usize, usize)> {
        let mut deleted = 0;
        let mut skipped_locked = 0;
        for &id in ids {
            let Some(seg) = self.get_segment(id)? else {
                continue;
            };
            if seg.locked && !allow_locked {
                skipped_locked += 1;
                continue;
            }
            let p = Path::new(&seg.file_path);
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
            self.delete_segment(id)?;
            deleted += 1;
        }
        Ok((deleted, skipped_locked))
    }

    pub fn delete_segment(&self, id: Uuid) -> Result<()> {
        let conn = self.conn.lock().expect("db lock poisoned");
        conn.execute("DELETE FROM segments WHERE id = ?1", params![id.to_string()])?;
        Ok(())
    }
}

fn read_segment_row(row: &rusqlite::Row<'_>) -> Result<RecordingSegment> {
    let id_str: String = row.get(0)?;
    let start_str: String = row.get(3)?;
    let end_str: Option<String> = row.get(4)?;
    let locked_int: i32 = row.get(11).unwrap_or(0);
    Ok(RecordingSegment {
        id: Uuid::parse_str(&id_str)?,
        camera_id: row.get(1)?,
        file_path: row.get(2)?,
        start_time: DateTime::parse_from_rfc3339(&start_str)?.with_timezone(&Utc),
        end_time: match end_str {
            Some(s) => Some(DateTime::parse_from_rfc3339(&s)?.with_timezone(&Utc)),
            None => None,
        },
        duration_ms: row.get(5)?,
        size_bytes: row.get(6)?,
        codec: row.get(7)?,
        width: row.get(8)?,
        height: row.get(9)?,
        tier: row.get(10)?,
        locked: locked_int != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn queries_segments_and_events_by_time_and_label() {
        let dir = std::env::temp_dir().join(format!("overlook_db_test_{}", Uuid::new_v4()));
        let db = Database::open(&dir.join("test.db")).unwrap();
        let now = Utc::now();

        let seg = RecordingSegment {
            id: Uuid::new_v4(),
            camera_id: "front".into(),
            file_path: "front_1.mp4".into(),
            start_time: now - Duration::minutes(10),
            end_time: Some(now - Duration::minutes(5)),
            duration_ms: 300_000,
            size_bytes: 50_000_000,
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            tier: "hot".into(),
            locked: false,
        };
        db.insert_segment(&seg).unwrap();

        let ev = DetectionEvent {
            id: Uuid::new_v4(),
            camera_id: "front".into(),
            timestamp: now - Duration::minutes(8),
            duration_ms: 4000,
            label: "person".into(),
            confidence: 0.91,
            zone_id: Some("driveway".into()),
            thumbnail_path: None,
            clip_segment_id: Some(seg.id),
            boxes: vec![],
        };
        db.insert_event(&ev).unwrap();

        let found_segs = db
            .query_segments(&SegmentFilter {
                camera_id: Some("front".into()),
                from: Some(now - Duration::hours(1)),
                to: Some(now),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found_segs.len(), 1);

        let found_evs = db
            .query_events(&EventFilter {
                label: Some("person".into()),
                min_confidence: Some(0.8),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found_evs.len(), 1);
        assert_eq!(found_evs[0].label, "person");

        // Lock segment and verify bulk delete skips it unless allow_locked = true
        db.set_segment_locked(seg.id, true).unwrap();
        assert!(db.oldest_hot_segments(10).unwrap().is_empty());
        let (deleted, skipped) = db.delete_segments_with_files(&[seg.id], false).unwrap();
        assert_eq!((deleted, skipped), (0, 1));

        // Verify PIN hashing
        let mut sec = crate::config::SecurityConfig::default();
        sec.set_pin("2580");
        assert!(sec.has_pin());
        assert!(sec.verify_pin("2580"));
        assert!(!sec.verify_pin("0000"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
