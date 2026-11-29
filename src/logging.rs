use crate::platform::desktop::timestamp;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static ACTIVE_LOG: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn primary_log_file() -> PathBuf {
    crate::settings::dir().join("detent.log")
}

/// The last successfully written log, including the fallback when AppData was unavailable.
pub fn log_file() -> PathBuf {
    ACTIVE_LOG.get_or_init(|| Mutex::new(None)).lock().unwrap().clone().unwrap_or_else(primary_log_file)
}

fn append_log(main: &std::path::Path, fallback: &std::path::Path, line: &str) -> std::io::Result<PathBuf> {
    let append = |path: &std::path::Path, text: &str| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(text.as_bytes())
    };
    match append(main, line) {
        Ok(()) => Ok(main.to_owned()),
        Err(e) => {
            append(fallback, &format!("{}  (main log {} failed: {e})\n", line.trim_end(), main.display()))?;
            Ok(fallback.to_owned())
        }
    }
}

/// Writes synchronously so lines survive sign-out, with a temporary-directory fallback.
pub fn log(msg: &str) {
    let line = format!("{} [{}] {}\n", timestamp(), std::process::id(), msg);
    // Serialize both the writes and the active-path update so Open log follows the latest line.
    let mut active = ACTIVE_LOG.get_or_init(|| Mutex::new(None)).lock().unwrap();
    match append_log(&primary_log_file(), &std::env::temp_dir().join("detent.log"), &line) {
        Ok(path) => *active = Some(path),
        Err(e) => eprintln!("Detent couldn't write either log: {e}"),
    }
}

pub fn rotate_log() {
    let f = primary_log_file();
    if std::fs::metadata(&f).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&f, f.with_extension("log.old"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logging_follows_fallback_and_recovers_when_primary_becomes_writable() {
        let root = std::env::temp_dir().join(format!("detent-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let blocker = root.join("blocker");
        std::fs::write(&blocker, "blocks a directory").unwrap();
        let primary = blocker.join("detent.log");
        let fallback = root.join("fallback.log");
        assert_eq!(append_log(&primary, &fallback, "fallback entry\n").unwrap(), fallback);
        let text = std::fs::read_to_string(&fallback).unwrap();
        assert!(text.contains("fallback entry") && text.contains("main log") && text.contains("failed"));
        std::fs::remove_file(&blocker).unwrap();
        assert_eq!(append_log(&primary, &fallback, "recovered entry\n").unwrap(), primary);
        assert_eq!(std::fs::read_to_string(&primary).unwrap(), "recovered entry\n");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
