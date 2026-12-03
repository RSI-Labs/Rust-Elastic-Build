use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use elastic_core::{now_ms, EventRecord};
use serde_json::{json, Value};

use crate::db::Db;

#[derive(Clone, Copy, Debug)]
pub struct LogLimits {
    pub limit_bytes: u64,
    pub keep_files: usize,
}

pub struct EventLog {
    directory: PathBuf,
    file: PathBuf,
    limits: RwLock<LogLimits>,
    write_lock: Mutex<()>,
    db: Db,
}

impl EventLog {
    pub fn open(directory: PathBuf, limits: LogLimits, db: Db) -> std::io::Result<Self> {
        fs::create_dir_all(&directory)?;
        let file = directory.join("server.log.jsonl");
        if !file.exists() {
            fs::write(&file, b"")?;
        }
        Ok(Self {
            directory,
            file,
            limits: RwLock::new(limits),
            write_lock: Mutex::new(()),
            db,
        })
    }

    pub fn set_limits(&self, limit_bytes: u64, keep_files: usize) {
        if let Ok(mut limits) = self.limits.write() {
            *limits = LogLimits {
                limit_bytes,
                keep_files,
            };
        }
    }

    pub fn limits(&self) -> LogLimits {
        *self
            .limits
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn file_path(&self) -> &PathBuf {
        &self.file
    }

    pub fn directory(&self) -> &PathBuf {
        &self.directory
    }

    /// Append a structured event both to SQLite (for queries through the API)
    /// and to a rotating JSON-lines file (for operators).
    pub fn log(
        &self,
        kind: &str,
        message: impl Into<String>,
        details: Value,
    ) -> std::io::Result<EventRecord> {
        let message = message.into();
        let ts = now_ms();
        let id = self
            .db
            .insert_event(ts, kind, &message, &details)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let record = EventRecord {
            id,
            ts,
            kind: kind.to_string(),
            message,
            details,
        };
        let line = serde_json::to_string(&record).unwrap_or_else(|_| {
            json!({ "id": id, "kind": kind, "message": record.message }).to_string()
        });
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.rotate_if_needed(line.len() as u64 + 1)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?;
        writeln!(file, "{line}")?;
        Ok(record)
    }

    fn rotate_if_needed(&self, incoming: u64) -> std::io::Result<()> {
        let limits = self.limits();
        if limits.limit_bytes == 0 {
            return Ok(());
        }
        let current = fs::metadata(&self.file).map(|meta| meta.len()).unwrap_or(0);
        if current + incoming <= limits.limit_bytes {
            return Ok(());
        }
        let keep = limits.keep_files.max(1);
        // Remove the oldest file, then shift .1 -> .2, ... .n-1 -> .n
        let oldest = self.directory.join(format!("server.log.jsonl.{keep}"));
        let _ = fs::remove_file(oldest);
        for index in (1..keep).rev() {
            let from = self.directory.join(format!("server.log.jsonl.{index}"));
            let to = self
                .directory
                .join(format!("server.log.jsonl.{}", index + 1));
            if from.exists() {
                let _ = fs::rename(from, to);
            }
        }
        let first = self.directory.join("server.log.jsonl.1");
        let _ = fs::remove_file(&first);
        fs::rename(&self.file, first)?;
        fs::write(&self.file, b"")?;
        Ok(())
    }
}
