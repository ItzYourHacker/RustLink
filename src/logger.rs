use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use rand::RngCore;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;

use crate::js;

const CLOCK: &[BorrowedFormatItem<'_>] = format_description!("[hour]:[minute]:[second].[subsecond digits:3]");
const ISO: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

#[derive(Default)]
struct Settings {
    level: u8,
    debug: Value,
    file: Option<FileSettings>,
}

struct FileSettings {
    directory: PathBuf,
    rotation: String,
    ttl_days: f64,
}

struct LogFile {
    path: PathBuf,
    file: File,
}

static SETTINGS: OnceLock<RwLock<Settings>> = OnceLock::new();
static FILE: Mutex<Option<LogFile>> = Mutex::new(None);

fn settings() -> &'static RwLock<Settings> {
    SETTINGS.get_or_init(|| RwLock::new(Settings { level: 1, ..Settings::default() }))
}

pub fn iso_time(milliseconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000)
        .ok()
        .and_then(|time| time.format(ISO).ok())
        .unwrap_or_else(|| String::from("Invalid Date"))
}

fn clock() -> String {
    OffsetDateTime::now_utc().format(CLOCK).unwrap_or_default()
}

pub fn init(config: &Value, header: &str) {
    let logging = js::at(config, "logging");
    let level = match js::at(logging, "level").as_str() {
        Some("debug") => 0,
        Some("warn") => 2,
        Some("error") => 3,
        _ => 1,
    };
    let file = js::truthy(js::at(logging, "file.enabled")).then(|| FileSettings {
        directory: js::at(logging, "file.path").as_str().filter(|p| !p.is_empty()).unwrap_or("logs").into(),
        rotation: js::at(logging, "file.rotation").as_str().unwrap_or("session").to_owned(),
        ttl_days: js::at(logging, "file.ttlDays").as_f64().filter(|d| *d != 0.0).unwrap_or(7.0),
    });
    if let Ok(mut current) = settings().write() {
        *current = Settings { level, debug: js::at(logging, "debug").clone(), file };
    }
    rotate(header);
    clean_old_logs();
}

pub fn file_rotation_seconds() -> Option<u64> {
    let current = settings().read().ok()?;
    match current.file.as_ref()?.rotation.as_str() {
        "hourly" => Some(60 * 60),
        "daily" => Some(24 * 60 * 60),
        _ => None,
    }
}

pub fn writes_files() -> bool {
    settings().read().is_ok_and(|current| current.file.is_some())
}

fn file_name(rotation: &str) -> String {
    let now = iso_time(js::now_ms());
    match rotation {
        "hourly" => format!("rustlink-{}.log", now[..13].replace([':', '.'], "-")),
        "daily" => format!("rustlink-{}.log", &now[..10]),
        _ => {
            let id = rand::rng().next_u32();
            format!("rustlink-{}-{id:08x}.log", now.replace([':', '.'], "-"))
        }
    }
}

pub fn rotate(header: &str) {
    let Ok(current) = settings().read() else { return };
    let Some(file) = &current.file else { return };
    let path = file.directory.join(file_name(&file.rotation));
    let Ok(mut open) = FILE.lock() else { return };
    if open.as_ref().is_some_and(|log| log.path == path) {
        return;
    }
    if std::fs::create_dir_all(&file.directory).is_err() {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let time = iso_time(js::now_ms());
        let _ = write!(file, "\n--- Rustlink Log ---\nTimestamp: {time}\n{header}--------------------\n");
        *open = Some(LogFile { path, file });
    }
}

pub fn clean_old_logs() {
    let Some((directory, ttl_days)) =
        settings().read().ok().and_then(|s| s.file.as_ref().map(|f| (f.directory.clone(), f.ttl_days)))
    else {
        return;
    };
    let cleaned = remove_older(&directory, ttl_days * 24.0 * 60.0 * 60.0);
    if cleaned > 0 {
        print(&format!("[{}] \x1b[1m\x1b[3;42m[INFO] >\x1b[0m: Logs > Cleaned {cleaned} old log files", clock()));
    }
}

fn remove_older(directory: &Path, limit: f64) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else { return 0 };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("rustlink-") && name.ends_with(".log")
        })
        .filter(|entry| {
            let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok());
            age.is_some_and(|age| age.as_secs_f64() > limit)
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

fn print(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
}

pub fn enabled(level: &str, category: &str) -> bool {
    let Ok(current) = settings().read() else { return true };
    let rank = match level {
        "debug" => 0,
        "warn" => 2,
        "error" => 3,
        _ => 1,
    };
    if rank < current.level {
        return false;
    }
    if level != "debug" {
        return true;
    }
    let flags = &current.debug;
    let flag = match flags.get(category) {
        Some(value) if !value.is_null() => Some(value),
        _ => flags.get(category.to_lowercase()),
    };
    if js::truthy(js::at(flags, "all")) { flag != Some(&Value::Bool(false)) } else { flag.is_some_and(js::truthy) }
}

pub fn write(level: &str, category: &str, message: &str) {
    if !enabled(level, category) {
        return;
    }
    let (label, color) = match level {
        "info" => ("INFO", "\x1b[1m\x1b[3;42m"),
        "warn" => ("WARN", "\x1b[1m\x1b[3;43m"),
        "error" => ("ERROR", "\x1b[1m\x1b[3;41m"),
        "debug" => ("DEBUG", "\x1b[1m\x1b[3;45m"),
        "sources" => ("SOURCES", "\x1b[1m\x1b[3;46m"),
        "started" => ("STARTED", "\x1b[1m\x1b[3;44m"),
        "network" => ("NETWORK", "\x1b[1m\x1b[3;44m"),
        other => (other, ""),
    };
    let place = if category.is_empty() { String::new() } else { format!(": {category} >") };
    print(&format!("[{}] {color}[{label}] >\x1b[0m{place} {message}", clock()));
    if let Ok(mut open) = FILE.lock()
        && let Some(log) = open.as_mut()
    {
        let _ = writeln!(log.file, "[{}] [{label}] {place} {message}", iso_time(js::now_ms()));
    }
}

#[macro_export]
macro_rules! log {
    ($level:literal, $category:expr, $($message:tt)+) => {
        if $crate::logger::enabled($level, $category) {
            $crate::logger::write($level, $category, &format!($($message)+));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_logs_are_removed() -> std::io::Result<()> {
        let folder = std::env::temp_dir().join(format!("rustlink-logs-{}", std::process::id()));
        std::fs::create_dir_all(&folder)?;
        let hour = std::time::Duration::from_secs(3600);
        for (name, hours) in [("rustlink-old.log", 30), ("rustlink-new.log", 20), ("other.log", 900)] {
            File::create(folder.join(name))?.set_modified(std::time::SystemTime::now() - hour * hours)?;
        }
        assert_eq!(remove_older(&folder, 86_400.0), 1);
        let gone = !folder.join("rustlink-old.log").exists();
        assert!(gone && folder.join("rustlink-new.log").exists() && folder.join("other.log").exists());
        std::fs::remove_dir_all(&folder)
    }
}
