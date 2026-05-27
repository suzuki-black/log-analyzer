use std::io::{BufRead, BufReader, Read};
use flate2::read::GzDecoder;
use anyhow::Result;

/// Count processable lines in a file.
/// For .csv / .csv.gz: returns the number of data rows (header excluded).
/// For .log / .log.gz: returns the number of non-empty lines.
pub fn count_lines(path: &str) -> Result<usize> {
    if is_csv(path) {
        return count_csv_lines(path);
    }
    let file = std::fs::File::open(path)?;
    let reader: Box<dyn Read> = if path.ends_with(".gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let count = BufReader::new(reader)
        .lines()
        .filter(|l| l.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false))
        .count();
    Ok(count)
}

/// Iterate processable lines from a file.
/// For .csv / .csv.gz: each data row is yielded as a compact JSON object string
/// (keys = CSV headers, values = strings).  Empty fields are omitted so the
/// type-inference and null-defer logic in schema.rs works correctly.
/// For .log / .log.gz: yields non-empty raw lines as before.
pub fn lines(path: &str) -> Result<Box<dyn Iterator<Item = Result<String>>>> {
    if is_csv(path) {
        return csv_lines(path);
    }
    let file = std::fs::File::open(path)?;
    let reader: Box<dyn Read> = if path.ends_with(".gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let iter = BufReader::new(reader)
        .lines()
        .filter_map(|r| match r {
            Ok(s) if s.trim().is_empty() => None,
            Ok(s) => Some(Ok(s)),
            Err(e) => Some(Err(anyhow::anyhow!(e))),
        });
    Ok(Box::new(iter))
}

// ─── CSV helpers ─────────────────────────────────────────────────────────────

fn is_csv(path: &str) -> bool {
    path.ends_with(".csv") || path.ends_with(".csv.gz")
}

fn open_reader(path: &str) -> Result<Box<dyn Read>> {
    let file = std::fs::File::open(path)?;
    Ok(if path.ends_with(".gz") {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    })
}

fn count_csv_lines(path: &str) -> Result<usize> {
    // Fast path: count raw non-empty lines and subtract 1 for the header.
    // This is ~10× faster than iterating through the CSV parser because it avoids
    // field parsing and quoting logic.  The count may be slightly too high when
    // quoted fields contain embedded newlines, but that is rare in log CSVs and
    // an approximate count is sufficient for the progress bar.
    let reader = open_reader(path)?;
    let data_lines = BufReader::new(reader)
        .lines()
        .filter(|l| l.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false))
        .count();
    Ok(data_lines.saturating_sub(1)) // subtract the header row
}

fn csv_lines(path: &str) -> Result<Box<dyn Iterator<Item = Result<String>>>> {
    let reader = open_reader(path)?;
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(reader);

    // Read headers eagerly into an owned Vec so they can be moved into the closure.
    let headers: Vec<String> = rdr
        .headers()
        .map_err(|e| anyhow::anyhow!("CSV header error: {}", e))?
        .iter()
        .map(|s| s.trim().to_string())
        .collect();

    // Stream records lazily — no Vec allocation for the whole file.
    // rdr.into_records() consumes `rdr`; `headers` is moved into the closure.
    // Empty CSV fields are omitted so schema.rs null-defer assigns the right type
    // on the first non-empty value rather than defaulting to TEXT.
    let iter = rdr.into_records().map(move |result| {
        let record = result.map_err(|e| anyhow::anyhow!("CSV read error: {}", e))?;
        let mut map = serde_json::Map::with_capacity(headers.len());
        for (i, field) in record.iter().enumerate() {
            let field = field.trim();
            if field.is_empty() {
                continue; // empty cell → omit (null-deferred column)
            }
            let key = headers
                .get(i)
                .filter(|k| !k.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("col_{}", i));
            map.insert(key, serde_json::Value::String(field.to_string()));
        }
        serde_json::to_string(&serde_json::Value::Object(map))
            .map_err(|e| anyhow::anyhow!("CSV → JSON serialisation error: {}", e))
    });

    Ok(Box::new(iter))
}
