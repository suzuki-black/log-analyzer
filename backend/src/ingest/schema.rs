use std::collections::HashMap;
use sqlx::MySqlPool;
use anyhow::Result;
use serde_json::Value;
use chrono::DateTime;

/// MySQL column type we track
#[derive(Debug, Clone, PartialEq)]
pub enum ColType {
    TinyInt,
    BigInt,
    Double,
    DateTime,
    Text,
}

impl ColType {
    pub fn sql(&self) -> &'static str {
        match self {
            ColType::TinyInt => "TINYINT(1)",
            ColType::BigInt => "BIGINT",
            ColType::Double => "DOUBLE",
            ColType::DateTime => "DATETIME",
            ColType::Text => "TEXT",
        }
    }
}

/// Infer the ColType for a JSON value.
/// Returns None for Value::Null — callers should defer column creation until
/// the first non-null value is observed (prevents null-first columns being
/// created as TEXT and later clashing with the real BIGINT/DOUBLE/etc type).
pub fn infer_type(v: &Value) -> Option<ColType> {
    match v {
        Value::Null => None,
        Value::Bool(_) => Some(ColType::TinyInt),
        Value::Number(n) => {
            // serde_json represents JSON numbers that have a fractional component
            // OR that don't fit in i64 as f64.  We call is_f64() first so that
            // values like 1.0 (representable as i64 but flagged as f64 by serde)
            // are correctly inferred as Double.
            if n.is_f64() { Some(ColType::Double) } else { Some(ColType::BigInt) }
        }
        Value::String(s) => {
            if looks_like_datetime(s) { Some(ColType::DateTime) } else { Some(ColType::Text) }
        }
        _ => Some(ColType::Text),
    }
}

/// Check if a string looks like a datetime
pub fn looks_like_datetime(s: &str) -> bool {
    // ISO 8601 with time component
    if DateTime::parse_from_rfc3339(s).is_ok() {
        return true;
    }
    // YYYY-MM-DD HH:MM:SS
    if chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok() {
        return true;
    }
    // YYYY-MM-DDTHH:MM:SS (no tz)
    if chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").is_ok() {
        return true;
    }
    // YYYY-MM-DDTHH:MM:SS.fff
    if chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").is_ok() {
        return true;
    }
    false
}

/// Parse a string to MySQL DATETIME string (UTC), returns None if unparseable
pub fn parse_datetime(s: &str) -> Option<String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some(dt.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(dt.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(dt.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    None
}

/// Sanitize a JSON key to a safe SQL column name
pub fn sanitize_col(key: &str) -> String {
    let s: String = key.chars().map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' }).collect();
    let s = s.to_lowercase();
    // prefix reserved words
    let reserved = ["select","from","where","insert","update","delete","create","drop",
                    "alter","table","index","order","group","by","limit","offset",
                    "join","left","right","inner","outer","on","as","and","or","not",
                    "null","true","false","primary","key","unique","foreign","references",
                    "default","values","set","into","is","in","like","between","case","when",
                    "then","else","end","exists","having","union","all","distinct","count",
                    "sum","avg","max","min","if","schema","database","show","use","id"];
    if reserved.contains(&s.as_str()) || s.starts_with(|c: char| c.is_ascii_digit()) {
        format!("k_{}", s)
    } else {
        s
    }
}

pub struct SchemaTracker {
    /// col_name -> ColType
    pub known: HashMap<String, ColType>,
    /// col_name -> type_error companion col name
    pub type_error_cols: HashMap<String, String>,
}

impl SchemaTracker {
    pub fn new() -> Self {
        Self {
            known: HashMap::new(),
            type_error_cols: HashMap::new(),
        }
    }

    /// Ensure table exists with system columns
    pub async fn ensure_table(&self, pool: &MySqlPool, table: &str) -> Result<()> {
        sqlx::query(&format!(
            r#"CREATE TABLE IF NOT EXISTS `{table}` (
                _id           BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
                _job_id       VARCHAR(36) NOT NULL,
                _line_no      BIGINT NOT NULL,
                _is_dup       TINYINT(1) DEFAULT NULL,
                _content_hash CHAR(64) DEFAULT NULL,
                _raw          MEDIUMTEXT NOT NULL
            )"#
        ))
        .execute(pool)
        .await?;
        // Add _content_hash to tables created before this version
        self.add_column(pool, table, "_content_hash", "CHAR(64)").await?;
        Ok(())
    }

    /// Load existing columns from information_schema
    pub async fn load_existing(&mut self, pool: &MySqlPool, table: &str) -> Result<()> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT column_name, data_type FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ? ORDER BY ordinal_position"
        )
        .bind(table)
        .fetch_all(pool)
        .await?;

        for (col, dtype) in rows {
            if col.starts_with('_') { continue; }
            let ct = match dtype.to_uppercase().as_str() {
                "TINYINT" => ColType::TinyInt,
                "BIGINT" => ColType::BigInt,
                "DOUBLE" => ColType::Double,
                "DATETIME" => ColType::DateTime,
                _ => ColType::Text,
            };
            self.known.insert(col, ct);
        }
        Ok(())
    }

    /// Ensure a column exists; if type conflicts, ensure type_error companion col too.
    /// Returns (col_name, type_error_col_name_if_conflict).
    ///
    /// When `val` is Null and the column is not yet known, returns the sanitised name
    /// without creating any column — creation is deferred until the first non-null value
    /// so the column gets the correct type instead of defaulting to TEXT.
    pub async fn ensure_col(
        &mut self,
        pool: &MySqlPool,
        table: &str,
        key: &str,
        val: &Value,
    ) -> Result<(String, Option<String>)> {
        let col = sanitize_col(key);

        // Null values: defer new-column creation; existing columns are fine (store NULL).
        if matches!(val, Value::Null) {
            return Ok((col, None));
        }

        let inferred = match infer_type(val) {
            Some(t) => t,
            None => return Ok((col, None)), // shouldn't happen (non-null path)
        };

        if let Some(existing) = self.known.get(&col).cloned() {
            // ── TEXT is the universal type: it stores anything ───────────────────────
            // If the column is already TEXT, no conflict is possible.
            if existing == ColType::Text {
                return Ok((col, None));
            }
            // Non-text column receiving a string value → widen to TEXT in-place.
            // This handles mixed-type fields (e.g. `status_code` that alternates
            // between "OK" strings and 200-integer values) without creating _te_ cols.
            if inferred == ColType::Text {
                self.modify_col(pool, table, &col, "TEXT").await?;
                self.known.insert(col.clone(), ColType::Text);
                return Ok((col, None));
            }
            // ── Numeric promotions (no data loss) ────────────────────────────────────
            // TinyInt (bool 0/1) receiving a wider integer → promote to BigInt.
            if existing == ColType::TinyInt && inferred == ColType::BigInt {
                self.modify_col(pool, table, &col, "BIGINT").await?;
                self.known.insert(col.clone(), ColType::BigInt);
                return Ok((col, None));
            }
            // TinyInt or BigInt receiving a float → promote to Double.
            if (existing == ColType::TinyInt || existing == ColType::BigInt)
                && inferred == ColType::Double
            {
                self.modify_col(pool, table, &col, "DOUBLE").await?;
                self.known.insert(col.clone(), ColType::Double);
                return Ok((col, None));
            }
            // Smaller numeric value into a wider numeric column → compatible, no change.
            if (existing == ColType::Double || existing == ColType::BigInt)
                && inferred == ColType::TinyInt
            {
                return Ok((col, None));
            }
            if existing == ColType::Double && inferred == ColType::BigInt {
                return Ok((col, None));
            }
            // ── General type mismatch → _te_ companion column ───────────────────────
            // Remaining mismatches (e.g. DateTime ↔ BigInt) go to _te_ column so the
            // original typed column is preserved for the majority of rows.
            if existing != inferred {
                let te_col = format!("_te_{}", col);
                if !self.type_error_cols.contains_key(&col) {
                    self.add_column(pool, table, &te_col, "TEXT").await?;
                    self.type_error_cols.insert(col.clone(), te_col.clone());
                }
                return Ok((col.clone(), Some(self.type_error_cols[&col].clone())));
            }
            return Ok((col, None));
        }

        // New column — create it with the inferred type.
        self.add_column(pool, table, &col, inferred.sql()).await?;
        self.known.insert(col.clone(), inferred);
        Ok((col, None))
    }

    /// Generic in-place column type change (ALTER TABLE MODIFY COLUMN).
    /// Used for upward-compatible type promotions: TinyInt→BigInt, BigInt→Double,
    /// any numeric→TEXT, etc.  The existing values are preserved untouched.
    async fn modify_col(&self, pool: &MySqlPool, table: &str, col: &str, new_type: &str) -> Result<()> {
        sqlx::query(&format!(
            "ALTER TABLE `{table}` MODIFY COLUMN `{col}` {new_type} DEFAULT NULL"
        ))
        .execute(pool)
        .await?;
        eprintln!("[schema] `{table}`.`{col}` promoted → {new_type}");
        Ok(())
    }

    /// Widen a text-family column to the next larger type (TEXT → MEDIUMTEXT → LONGTEXT).
    /// Used to recover from MySQL error 1406 ("Data too long for column") without losing
    /// the rows already inserted — text-family types are upward-compatible, so existing
    /// values are preserved untouched. Returns the new SQL type name.
    pub async fn widen_text_column(&self, pool: &MySqlPool, table: &str, col: &str) -> Result<String> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT data_type FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?"
        )
        .bind(table)
        .bind(col)
        .fetch_optional(pool)
        .await?;

        let cur = row.map(|r| r.0.to_lowercase()).unwrap_or_default();
        // Widening ladder. Each step preserves all existing values:
        //   CHAR(N) / VARCHAR(N) → TEXT (64 KB)
        //   TINYTEXT / TEXT      → MEDIUMTEXT (16 MB)
        //   MEDIUMTEXT           → LONGTEXT (4 GB)
        // Realistically log lines almost always fit in TEXT — the common path is
        // a too-narrow VARCHAR(N) being promoted to TEXT.
        let new_type = match cur.as_str() {
            "char" | "varchar" | "tinytext" => "TEXT",
            "text" => "MEDIUMTEXT",
            "mediumtext" => "LONGTEXT",
            "longtext" => {
                return Err(anyhow::anyhow!(
                    "column `{}` is already LONGTEXT but the value is still too long",
                    col
                ));
            }
            // Non-text column (or unknown) — only widen if we can prove it's safe.
            // Bail out so the caller surfaces the original error instead of silently
            // changing semantics (e.g. BIGINT → LONGTEXT would discard numeric typing).
            _ => {
                return Err(anyhow::anyhow!(
                    "cannot widen non-text column `{}` (current type: {})",
                    col,
                    cur
                ));
            }
        };

        sqlx::query(&format!(
            "ALTER TABLE `{table}` MODIFY COLUMN `{col}` {new_type} DEFAULT NULL"
        ))
        .execute(pool)
        .await?;
        Ok(new_type.to_string())
    }

    async fn add_column(&self, pool: &MySqlPool, table: &str, col: &str, sql_type: &str) -> Result<()> {
        // MySQL 8 does not support "ADD COLUMN IF NOT EXISTS" (that's MariaDB only).
        // Instead of pre-checking information_schema (extra round-trip), we attempt the
        // ALTER directly and swallow MySQL error 1060 (ER_DUP_FIELDNAME) if the column
        // already exists.  This halves the DB round-trips for every new column.
        match sqlx::query(&format!(
            "ALTER TABLE `{table}` ADD COLUMN `{col}` {sql_type} DEFAULT NULL"
        ))
        .execute(pool)
        .await
        {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(dbe))
                if dbe.code().as_deref() == Some("1060")
                    || dbe.message().to_lowercase().contains("duplicate column name") =>
            {
                Ok(()) // column already exists — harmless, continue
            }
            Err(e) => Err(e.into()),
        }
    }
}
