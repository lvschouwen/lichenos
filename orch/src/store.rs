//! Durable state: an append-only journal of whole records. One line is one upsert `{"t":table,"k":key,"v":record}` (or a
//! delete, `v` null); the last line of a key wins. The daemon is the only writer, held by an flock on the journal.
//!
//! A crash can tear only the last line, which was never acknowledged: replay drops it. A bad line anywhere else is
//! corruption and refuses the start, because guessing would silently forget a job or a lease.
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct Store {
    path: PathBuf,
    file: File,
    tables: BTreeMap<String, BTreeMap<String, Value>>,
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn line(t: &str, k: &str, v: &Value) -> String {
    let mut s = json!({"t": t, "k": k, "v": v}).to_string();
    s.push('\n');
    s
}

fn replay(text: &str) -> io::Result<BTreeMap<String, BTreeMap<String, Value>>> {
    let mut tables: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    // a line without its newline was torn by a crash, even when it happens to parse
    let whole = text.rfind('\n').map_or("", |n| &text[..n]);
    for (n, l) in whole.lines().enumerate() {
        let rec: Value = serde_json::from_str(l).map_err(|e| bad(format!("journal line {}: {e}", n + 1)))?;
        let (Some(t), Some(k)) = (rec["t"].as_str(), rec["k"].as_str()) else {
            return Err(bad(format!("journal line {}: no table or key", n + 1)));
        };
        let table = tables.entry(t.into()).or_default();
        match &rec["v"] {
            Value::Null => table.remove(k),
            v => table.insert(k.into(), v.clone()),
        };
    }
    Ok(tables)
}

impl Store {
    /// Open and compact. Fails when another daemon holds the journal.
    pub fn open(dir: &Path) -> io::Result<Store> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("journal.jsonl");
        // the lock is on its own file: compaction replaces the journal's inode
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("journal.lock"))?;
        lock.try_lock().map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "another daemon has the journal"))?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let tables = replay(&text)?;
        let tmp = dir.join("journal.tmp");
        let mut f = File::create(&tmp)?;
        for (t, rows) in &tables {
            for (k, v) in rows {
                f.write_all(line(t, k, v).as_bytes())?;
            }
        }
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        File::open(dir)?.sync_all()?;
        let file = OpenOptions::new().append(true).open(&path)?;
        std::mem::forget(lock); // held until the process ends
        Ok(Store { path, file, tables })
    }

    fn append(&mut self, t: &str, k: &str, v: &Value) -> io::Result<()> {
        let len = self.file.metadata()?.len();
        let r = self.file.write_all(line(t, k, v).as_bytes()).and_then(|()| self.file.sync_data());
        if r.is_err() {
            // a half-written line must not swallow the next record
            let _ = self.file.set_len(len);
        }
        r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())))
    }

    /// Durable when it returns Ok. An unchanged record writes nothing.
    pub fn put<T: Serialize>(&mut self, table: &str, key: &str, rec: &T) -> io::Result<()> {
        let v = serde_json::to_value(rec).map_err(|e| bad(e.to_string()))?;
        if self.tables.get(table).and_then(|t| t.get(key)) == Some(&v) {
            return Ok(());
        }
        self.append(table, key, &v)?;
        self.tables.entry(table.into()).or_default().insert(key.into(), v);
        Ok(())
    }

    pub fn delete(&mut self, table: &str, key: &str) -> io::Result<()> {
        if self.tables.get(table).is_some_and(|t| t.contains_key(key)) {
            self.append(table, key, &Value::Null)?;
            self.tables.get_mut(table).map(|t| t.remove(key));
        }
        Ok(())
    }

    pub fn get<T: DeserializeOwned>(&self, table: &str, key: &str) -> io::Result<Option<T>> {
        match self.tables.get(table).and_then(|t| t.get(key)) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| bad(format!("{table} {key}: {e}"))),
        }
    }

    pub fn all<T: DeserializeOwned>(&self, table: &str) -> io::Result<Vec<T>> {
        let rows = self.tables.get(table).into_iter().flatten();
        rows.map(|(k, v)| serde_json::from_value(v.clone()).map_err(|e| bad(format!("{table} {k}: {e}")))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("orch-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_last_record_of_a_key_wins_and_a_delete_stays_deleted() {
        let t = "{\"t\":\"a\",\"k\":\"1\",\"v\":1}\n{\"t\":\"a\",\"k\":\"1\",\"v\":2}\n{\"t\":\"a\",\"k\":\"2\",\"v\":3}\n{\"t\":\"a\",\"k\":\"2\",\"v\":null}\n";
        let r = replay(t).unwrap();
        assert_eq!(r["a"].get("1"), Some(&json!(2)));
        assert_eq!(r["a"].get("2"), None);
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_a_bad_line_elsewhere_refuses() {
        let good = "{\"t\":\"a\",\"k\":\"1\",\"v\":1}\n";
        assert_eq!(replay(&format!("{good}{{\"t\":\"a\",\"k\"")).unwrap()["a"].len(), 1);
        assert_eq!(
            replay(&format!("{good}{{\"t\":\"a\",\"k\":\"2\",\"v\":1}}")).unwrap()["a"].len(),
            1,
            "no newline: torn"
        );
        assert!(replay(&format!("xx\n{good}")).is_err());
    }

    #[test]
    fn state_survives_a_reopen_and_a_second_writer_is_refused() {
        let d = dir("reopen");
        let mut s = Store::open(&d).unwrap();
        s.put("a", "1", &"x").unwrap();
        s.put("a", "1", &"y").unwrap();
        let before = std::fs::metadata(d.join("journal.jsonl")).unwrap().len();
        s.put("a", "1", &"y").unwrap();
        assert_eq!(std::fs::metadata(d.join("journal.jsonl")).unwrap().len(), before, "unchanged writes nothing");
        assert!(Store::open(&d).is_err());
        // what a restarted daemon would read
        let text = std::fs::read_to_string(d.join("journal.jsonl")).unwrap();
        assert_eq!(replay(&text).unwrap()["a"]["1"], json!("y"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
