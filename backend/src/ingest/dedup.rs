use std::collections::HashSet;
use sha2::{Sha256, Digest};
use sqlx::MySqlPool;
use anyhow::Result;

pub struct DedupTracker {
    seen: HashSet<[u8; 32]>,
}

impl DedupTracker {
    pub fn new() -> Self {
        Self { seen: HashSet::new() }
    }

    /// Maximum number of existing hashes loaded from the DB at job start.
    /// At 32 bytes/hash this caps memory usage at ~64 MB — enough to catch
    /// duplicates in the most recent batches without OOM on very large tables.
    const LOAD_LIMIT: usize = 2_000_000;

    /// Load existing content hashes from the target table into the in-memory set.
    /// This enables cross-job duplicate detection.
    /// For tables with more than LOAD_LIMIT rows only the most-recent hashes are
    /// loaded (ordered by descending _id) so memory stays bounded.
    pub async fn load_existing(&mut self, pool: &MySqlPool, table: &str) -> Result<()> {
        // Check if _content_hash column exists first
        let col_exists: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ? AND column_name = '_content_hash'"
        )
        .bind(table)
        .fetch_optional(pool)
        .await?;

        if col_exists.is_none() {
            return Ok(());
        }

        let rows: Vec<(String,)> = sqlx::query_as(
            &format!(
                "SELECT _content_hash FROM `{}` WHERE _content_hash IS NOT NULL ORDER BY _id DESC LIMIT {}",
                table, Self::LOAD_LIMIT
            )
        )
        .fetch_all(pool)
        .await?;

        let loaded = rows.len();
        for (hex,) in rows {
            if let Ok(bytes) = hex_to_hash(&hex) {
                self.seen.insert(bytes);
            }
        }
        eprintln!("[dedup] loaded {} existing hashes from `{}`", loaded, table);
        Ok(())
    }

    /// Hash the line and check if it's a duplicate. Returns (is_dup, hex_hash).
    pub fn check(&mut self, line: &str) -> (bool, String) {
        let mut hasher = Sha256::new();
        hasher.update(line.as_bytes());
        let hash: [u8; 32] = hasher.finalize().into();
        let hex = hex_encode(&hash);
        let is_dup = !self.seen.insert(hash);
        (is_dup, hex)
    }
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = vec![0u8; 64];
    for (i, b) in bytes.iter().enumerate() {
        out[i * 2]     = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    // Safety: 全バイトが ASCII hex 文字であることが保証されている
    unsafe { String::from_utf8_unchecked(out) }
}

fn hex_to_hash(hex: &str) -> Result<[u8; 32], ()> {
    if hex.len() != 64 { return Err(()); }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i*2..i*2+2], 16).map_err(|_| ())?;
    }
    Ok(out)
}
