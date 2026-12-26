//! Writes the log to standard error, which the editor shows as the log of the server.

use std::{
    io::Write as _,
    sync::OnceLock,
    time::{Duration, Instant},
};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// `debug`, or a level per module: `warn,pascal_language_server::project=trace`.
pub const LEVEL_VARIABLES: [&str; 2] = ["PASCAL_LANGUAGE_SERVER_LOG", "RUST_LOG"];

const OWN_TARGET: &str = "pascal_language_server";

/// A request which takes longer than this is worth a line in the log.
pub const SLOW_REQUEST: Duration = Duration::from_millis(500);

struct Logger {
    start: Instant,
    /// The most specific modules first. The last one has no module and stands for all others.
    levels: Vec<(String, LevelFilter)>,
}

/// Does nothing when the executable the server is a part of has set up its own logging.
pub fn initialize() {
    static LOGGER: OnceLock<Logger> = OnceLock::new();
    let directives = LEVEL_VARIABLES
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_default();
    let logger = LOGGER.get_or_init(|| Logger {
        start: Instant::now(),
        levels: parse_levels(&directives),
    });
    if log::set_logger(logger).is_ok() {
        let level = logger.levels.iter().map(|(_, level)| *level).max();
        log::set_max_level(level.unwrap_or(LevelFilter::Info));
    }
}

fn parse_levels(directives: &str) -> Vec<(String, LevelFilter)> {
    let mut levels = Vec::new();
    let mut default = None;
    for directive in directives.split(',').map(str::trim) {
        match directive.split_once('=') {
            Some((module, level)) => {
                if let Ok(level) = level.trim().parse() {
                    levels.push((module.trim().to_owned(), level));
                }
            }
            None => {
                if let Ok(level) = directive.parse() {
                    default = Some(level);
                }
            }
        }
    }
    if default.is_none() && !levels.iter().any(|(module, _)| module == OWN_TARGET) {
        levels.push((OWN_TARGET.to_owned(), LevelFilter::Info));
    }
    levels.push((String::new(), default.unwrap_or(LevelFilter::Warn)));
    levels.sort_by_key(|(module, _)| std::cmp::Reverse(module.len()));
    levels
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.levels
            .iter()
            .find(|(module, _)| metadata.target().starts_with(module.as_str()))
            .is_some_and(|(_, level)| metadata.level() <= *level)
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        let line = format!(
            "[{:9.3} {level} {}] {}\n",
            self.start.elapsed().as_secs_f64(),
            record.target(),
            record.args()
        );
        // There is no place left to report a failure to.
        std::io::stderr().lock().write_all(line.as_bytes()).ok();
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_read_per_module() {
        let level_of = |directives: &str, target: &str, level: Level| {
            let logger = Logger {
                start: Instant::now(),
                levels: parse_levels(directives),
            };
            logger.enabled(&Metadata::builder().target(target).level(level).build())
        };
        let own = "pascal_language_server::server";
        assert!(level_of("", own, Level::Info));
        assert!(!level_of("", own, Level::Debug));
        assert!(!level_of("", "other", Level::Info));
        assert!(level_of("debug", own, Level::Debug));
        let directives = "warn,pascal_language_server::server=trace";
        assert!(level_of(directives, own, Level::Trace));
        assert!(!level_of(directives, OWN_TARGET, Level::Info));
        assert!(level_of(directives, OWN_TARGET, Level::Warn));
    }
}
