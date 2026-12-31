//! Log lines on stderr, with the time since start, for `log`'s macros in every crate.

use std::sync::OnceLock;
use std::time::Instant;

struct Logger(Instant);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Info }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{:>8.3} {:<5} {}", self.0.elapsed().as_secs_f64(), r.level(), r.args());
        }
    }

    fn flush(&self) {}
}

/// Only lifecycle and endpoint identifiers go to disk, never audio or AAP payloads.
pub fn diagnostic(event: &str) {
    use std::io::Write;
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("WPods/logs")) else { return };
    if std::fs::create_dir_all(&dir).is_err() { return; }
    let path = dir.join("frontend.log");
    if path.metadata().is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::rename(&path, dir.join("frontend.previous.log"));
    }
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{time} pid={} session={:?} {event}", std::process::id(), wair_win::instance::session());
    }
}

pub fn init() {
    static LOGGER: OnceLock<Logger> = OnceLock::new();
    if log::set_logger(LOGGER.get_or_init(|| Logger(Instant::now()))).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}
