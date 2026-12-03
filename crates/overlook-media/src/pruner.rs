use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use overlook_core::{Database, StorageConfig};
use tracing::{info, warn};

/// Manages Hot -> Cold tiered archival, age-based retention, and GB quota pruning
/// to protect SSD/HDD longevity while keeping recordings within configured bounds.
pub struct StoragePruner {
    db: Database,
    cfg: StorageConfig,
}

impl StoragePruner {
    pub fn new(db: Database, cfg: StorageConfig) -> Self {
        Self { db, cfg }
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                if let Err(err) = self.run_maintenance_cycle() {
                    warn!(error = %err, "storage maintenance cycle failed");
                }
            }
        })
    }

    pub fn run_maintenance_cycle(&self) -> anyhow::Result<MaintenanceStats> {
        let mut stats = MaintenanceStats::default();

        // 1. Delete clips older than max_age_days (if configured)
        if self.cfg.max_age_days > 0 {
            let cutoff = Utc::now() - chrono::Duration::days(self.cfg.max_age_days as i64);
            for seg in self.db.expired_segments(cutoff, 128)? {
                let path = PathBuf::from(&seg.file_path);
                if path.exists() {
                    let _ = std::fs::remove_file(&path);
                }
                self.db.delete_segment(seg.id)?;
                stats.deleted_expired += 1;
            }
        }

        // 2. Enforce Hot tier quota (move to Cold if configured, else delete)
        let max_hot_bytes = (self.cfg.max_hot_gb as i64) * 1024 * 1024 * 1024;
        let mut hot_total = self.db.total_tier_bytes("hot")?;
        if hot_total > max_hot_bytes {
            for seg in self.db.oldest_tier_segments("hot", 64)? {
                if hot_total <= max_hot_bytes {
                    break;
                }
                if let Some(cold_root) = &self.cfg.cold_dir {
                    let src = PathBuf::from(&seg.file_path);
                    let dst_dir = cold_root.join(&seg.camera_id);
                    std::fs::create_dir_all(&dst_dir)?;
                    let file_name = src
                        .file_name()
                        .unwrap_or_else(|| std::ffi::OsStr::new("clip.mp4"));
                    let dst = dst_dir.join(file_name);
                    if src.exists() {
                        if std::fs::rename(&src, &dst).is_err() {
                            std::fs::copy(&src, &dst)?;
                            let _ = std::fs::remove_file(&src);
                        }
                    }
                    self.db
                        .move_segment_tier(seg.id, "cold", &dst.to_string_lossy())?;
                    stats.moved_to_cold += 1;
                } else {
                    let path = PathBuf::from(&seg.file_path);
                    if path.exists() {
                        let _ = std::fs::remove_file(&path);
                    }
                    self.db.delete_segment(seg.id)?;
                    stats.deleted_quota += 1;
                }
                hot_total = hot_total.saturating_sub(seg.size_bytes);
            }
        }

        // 3. Enforce Cold tier quota
        if self.cfg.cold_dir.is_some() {
            let max_cold_bytes = (self.cfg.max_cold_gb as i64) * 1024 * 1024 * 1024;
            let mut cold_total = self.db.total_tier_bytes("cold")?;
            if cold_total > max_cold_bytes {
                for seg in self.db.oldest_tier_segments("cold", 64)? {
                    if cold_total <= max_cold_bytes {
                        break;
                    }
                    let path = PathBuf::from(&seg.file_path);
                    if path.exists() {
                        let _ = std::fs::remove_file(&path);
                    }
                    self.db.delete_segment(seg.id)?;
                    cold_total = cold_total.saturating_sub(seg.size_bytes);
                    stats.deleted_quota += 1;
                }
            }
        }

        if stats.moved_to_cold > 0 || stats.deleted_expired > 0 || stats.deleted_quota > 0 {
            info!(?stats, "storage maintenance completed");
        }
        Ok(stats)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct MaintenanceStats {
    pub moved_to_cold: usize,
    pub deleted_expired: usize,
    pub deleted_quota: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use overlook_core::RecordingSegment;
    use uuid::Uuid;

    #[test]
    fn moves_hot_segments_to_cold_tier_under_quota_pressure() {
        let root = std::env::temp_dir().join(format!("overlook_tier_test_{}", Uuid::new_v4()));
        let hot_dir = root.join("hot");
        let cold_dir = root.join("cold");
        std::fs::create_dir_all(hot_dir.join("cam1")).unwrap();

        let db = Database::open(&root.join("overlook.db")).unwrap();
        let file = hot_dir.join("cam1").join("clip1.mp4");
        std::fs::write(&file, vec![0u8; 4096]).unwrap();

        let seg = RecordingSegment {
            id: Uuid::new_v4(),
            camera_id: "cam1".into(),
            file_path: file.to_string_lossy().into_owned(),
            start_time: Utc::now() - chrono::Duration::minutes(10),
            end_time: Some(Utc::now() - chrono::Duration::minutes(5)),
            duration_ms: 300_000,
            size_bytes: 2 * 1024 * 1024 * 1024, // 2 GB simulated
            codec: "h264".into(),
            width: 1920,
            height: 1080,
            tier: "hot".into(),
            locked: false,
        };
        db.insert_segment(&seg).unwrap();

        let cfg = StorageConfig {
            data_dir: root.clone(),
            hot_dir,
            cold_dir: Some(cold_dir.clone()),
            max_hot_gb: 1, // Force archival
            max_cold_gb: 100,
            max_age_days: 30,
            ..Default::default()
        };

        let pruner = StoragePruner::new(db.clone(), cfg);
        let stats = pruner.run_maintenance_cycle().unwrap();
        assert_eq!(stats.moved_to_cold, 1);
        assert!(cold_dir.join("cam1").join("clip1.mp4").exists());
        assert!(!file.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
