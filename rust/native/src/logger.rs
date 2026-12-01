//! Process-wide file logger. Timestamps are Unix seconds with milliseconds.
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINES: usize = 200;
static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

struct Logger {
    file: Option<File>,
    lines: VecDeque<String>,
}

impl Logger {
    fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let truncate = match fs::metadata(path) {
            Ok(metadata) => metadata.len() > MAX_BYTES,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let file = if truncate {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)?
        } else {
            OpenOptions::new().create(true).append(true).open(path)?
        };
        Ok(Self {
            file: Some(file),
            lines: VecDeque::with_capacity(MAX_LINES),
        })
    }

    fn write(&mut self, level: &str, cat: &str, msg: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // Keep each call on one physical line, including multiline messages.
        let cat = cat.replace('\r', "\\r").replace('\n', "\\n");
        let msg = msg.replace('\r', "\\r").replace('\n', "\\n");
        let line = format!(
            "[{}.{:03}] [{level}] [{cat}] {msg}",
            now.as_secs(),
            now.subsec_millis()
        );
        if let Some(file) = &mut self.file {
            if let Err(error) = writeln!(file, "{line}") {
                eprintln!("dcmod logger: {error}");
            }
        }
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }
}

pub fn log_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dcmod-native")
        .join("dcmod.log")
}

fn logger() -> &'static Mutex<Logger> {
    LOGGER.get_or_init(|| {
        let logger = Logger::open(&log_path()).unwrap_or_else(|error| {
            eprintln!("dcmod logger: {error}");
            Logger {
                file: None,
                lines: VecDeque::with_capacity(MAX_LINES),
            }
        });
        Mutex::new(logger)
    })
}

/// Initializes once; logging also initializes lazily. File errors retain memory logging.
pub fn init() {
    let _ = logger();
}

fn log(level: &str, cat: &str, msg: &str) {
    logger()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .write(level, cat, msg);
}

pub fn info(cat: &str, msg: impl AsRef<str>) {
    log("INFO", cat, msg.as_ref());
}
pub fn warn(cat: &str, msg: impl AsRef<str>) {
    log("WARN", cat, msg.as_ref());
}
pub fn error(cat: &str, msg: impl AsRef<str>) {
    log("ERROR", cat, msg.as_ref());
}

/// Oldest to newest, with at most 200 entries.
pub fn recent_lines() -> Vec<String> {
    logger()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .lines
        .iter()
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn file_ring_rotation_and_threads() {
        let path = std::env::temp_dir()
            .join(format!(
                "dcmod-logger-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join("dcmod.log");
        let mut logger = Logger::open(&path).unwrap();
        logger.write("INFO", "test", "first");
        drop(logger);
        let mut logger = Logger::open(&path).unwrap();
        logger.write("WARN", "test", "second\nline");
        drop(logger);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("[WARN] [test] second\\nline"));
        // Exactly 2 MiB is retained; only larger files are truncated.
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES)
            .unwrap();
        drop(Logger::open(&path).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        let logger = Arc::new(Mutex::new(Logger::open(&path).unwrap()));
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        let threads: Vec<_> = (0..4)
            .map(|thread| {
                let logger = Arc::clone(&logger);
                std::thread::spawn(move || {
                    for i in 0..100 {
                        logger
                            .lock()
                            .unwrap()
                            .write("ERROR", "thread", &format!("{thread}:{i}"));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let guard = logger.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 400);
        assert_eq!(
            guard.lines.iter().map(String::as_str).collect::<Vec<_>>(),
            lines[200..]
        );
        for line in lines {
            let timestamp = line.split(']').next().unwrap().trim_start_matches('[');
            assert!(timestamp.parse::<f64>().unwrap() > 0.0);
            assert!(line.contains("[ERROR] [thread] "));
        }
        drop(guard);
        drop(logger);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
