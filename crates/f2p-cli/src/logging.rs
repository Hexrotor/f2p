//! Terminal log formatting for the CLI.
//!
//! Lines use local time with seconds and an explicit UTC offset, an uppercase
//! level, the message, then `(key: value)` attributes. Colors are emitted only
//! when stdout is a terminal; redirected output stays plain text. Interactive
//! password prompts suspend user-facing output so prompts are not interleaved
//! with logs or status lines.

use std::{
    borrow::Cow,
    fmt::{self, Write as _},
    io::{self, IsTerminal},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use time::{OffsetDateTime, UtcOffset};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    EnvFilter,
    fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter, format::Writer},
    registry::LookupSpan,
};

const F2P_TARGETS: [&str; 8] = [
    "f2p",
    "f2p_cli",
    "f2p_config",
    "f2p_core",
    "f2p_net",
    "f2p_p2p",
    "f2p_proto",
    "f2p_punch",
];

static OUTPUT_GATE: Mutex<()> = Mutex::new(());
static SUSPENDED: AtomicBool = AtomicBool::new(false);
static TIME_OFFSET: OnceLock<Option<UtcOffset>> = OnceLock::new();

/// Keeps user-facing output off and waits for in-flight writes while alive.
pub struct SuspendGuard {
    _gate: MutexGuard<'static, ()>,
}

impl Drop for SuspendGuard {
    fn drop(&mut self) {
        SUSPENDED.store(false, Ordering::Release);
    }
}

/// Suspends log and status output for an interactive prompt.
pub fn suspend() -> SuspendGuard {
    let gate = OUTPUT_GATE.lock().unwrap_or_else(|e| e.into_inner());
    SUSPENDED.store(true, Ordering::Release);
    SuspendGuard { _gate: gate }
}

/// Waits for an active password prompt to release terminal output.
pub fn wait_for_output() {
    let _gate = OUTPUT_GATE.lock().unwrap_or_else(|e| e.into_inner());
}

/// Writes a complete status block as one unit, serialized with logs and
/// prompts. Status output is skipped only while an interactive prompt is
/// active; concurrent log writes are waited for rather than dropping the
/// block.
pub fn write_status(text: &str) {
    if SUSPENDED.load(Ordering::Acquire) {
        return;
    }
    let _gate = OUTPUT_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if SUSPENDED.load(Ordering::Acquire) {
        return;
    }
    let mut stdout = io::stdout().lock();
    let _ = io::Write::write_all(&mut stdout, text.as_bytes());
    let _ = io::Write::flush(&mut stdout);
}

/// Writes one status line.
pub fn status_line(text: &str) {
    let mut line = String::with_capacity(text.len() + 1);
    line.push_str(text);
    line.push('\n');
    write_status(&line);
}

/// Installs the process-wide subscriber. The first call wins.
pub fn init(level: &str) {
    let ansi = io::stdout().is_terminal();
    let filter = build_filter(level);
    let _ = TIME_OFFSET.set(configured_timezone());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .event_format(LineFormat { ansi })
        .with_writer(StdoutWriter { ansi })
        .try_init();
}

fn normalize_level(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "debug" => "debug",
        "warn" | "warning" => "warn",
        "error" => "error",
        "trace" => "trace",
        _ => "info",
    }
}

fn default_filter_directives(level: &str) -> String {
    let level = normalize_level(level);
    F2P_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn build_filter(level: &str) -> EnvFilter {
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        let rust_log = rust_log.trim();
        if !rust_log.is_empty()
            && let Ok(filter) = EnvFilter::try_new(rust_log)
        {
            return filter;
        }
    }
    let directives = default_filter_directives(level);
    EnvFilter::try_new(&directives).expect("static F2P filter directives are valid")
}

fn configured_timezone() -> Option<UtcOffset> {
    ["LOG_TZ", "TZ"].into_iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .and_then(|value| parse_offset(&value))
    })
}

fn parse_offset(value: &str) -> Option<UtcOffset> {
    let upper = value.trim().to_ascii_uppercase();
    if matches!(upper.as_str(), "UTC" | "GMT" | "Z") {
        return Some(UtcOffset::UTC);
    }
    let rest = upper
        .strip_prefix("UTC")
        .or_else(|| upper.strip_prefix("GMT"))
        .unwrap_or(&upper)
        .trim();
    let (sign, digits) = match rest.as_bytes().first()? {
        b'+' => (1, &rest[1..]),
        b'-' => (-1, &rest[1..]),
        _ => return None,
    };
    if !digits.is_ascii() {
        return None;
    }
    let (hours, minutes) = if let Some((hours, minutes)) = digits.split_once(':') {
        (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?)
    } else if digits.len() <= 2 {
        (digits.parse::<i32>().ok()?, 0)
    } else if digits.len() == 4 {
        (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        )
    } else {
        return None;
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    UtcOffset::from_whole_seconds(sign * (hours * 3600 + minutes * 60)).ok()
}

fn now_local() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    let offset = TIME_OFFSET
        .get()
        .copied()
        .flatten()
        .or_else(|| UtcOffset::local_offset_at(now).ok())
        .unwrap_or(UtcOffset::UTC);
    now.to_offset(offset)
}

fn format_timestamp(time: OffsetDateTime) -> String {
    let seconds = time.offset().whole_seconds();
    let sign = if seconds < 0 { '-' } else { '+' };
    let absolute = seconds.unsigned_abs();
    let hours = absolute / 3600;
    let minutes = (absolute % 3600) / 60;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{hours:02}:{minutes:02}",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    )
}

fn level_style(level: Level) -> (&'static str, u8) {
    match level {
        Level::TRACE => ("TRACE", 37),
        Level::DEBUG => ("DEBUG", 36),
        Level::INFO => ("INFO", 34),
        Level::WARN => ("WARN", 33),
        Level::ERROR => ("ERROR", 31),
    }
}

fn is_unsafe_format_char(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

pub(crate) fn escape_controls(text: &str) -> Cow<'_, str> {
    if !text
        .chars()
        .any(|character| character.is_control() || is_unsafe_format_char(character))
    {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control() {
            for escaped_char in character.escape_default() {
                escaped.push(escaped_char);
            }
        } else if is_unsafe_format_char(character) {
            let _ = write!(escaped, "\\u{{{:x}}}", character as u32);
        } else {
            escaped.push(character);
        }
    }
    Cow::Owned(escaped)
}

fn render_line(
    timestamp: &str,
    level: Level,
    message: &str,
    attrs: &[(String, String)],
    ansi: bool,
) -> String {
    let (label, color) = level_style(level);
    let message = escape_controls(message);
    let mut line = String::new();
    if ansi {
        let _ = write!(
            line,
            "\x1b[{color}m[{timestamp}] [{label}] {message}\x1b[0m"
        );
        for (key, value) in attrs {
            let _ = write!(
                line,
                " \x1b[90m({}: {})\x1b[0m",
                escape_controls(key),
                escape_controls(value)
            );
        }
    } else {
        let _ = write!(line, "[{timestamp}] [{label}] {message}");
        for (key, value) in attrs {
            let _ = write!(
                line,
                " ({}: {})",
                escape_controls(key),
                escape_controls(value)
            );
        }
    }
    line
}

#[derive(Default)]
struct Fields {
    message: String,
    attrs: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = rendered;
        } else {
            self.attrs.push((field.name().to_owned(), rendered));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.attrs.push((field.name().to_owned(), value.to_owned()));
        }
    }
}

struct LineFormat {
    ansi: bool,
}

impl<S, N> FormatEvent<S, N> for LineFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if SUSPENDED.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let timestamp = format_timestamp(now_local());
        let line = render_line(
            &timestamp,
            *event.metadata().level(),
            &fields.message,
            &fields.attrs,
            self.ansi,
        );
        writeln!(writer, "{line}")
    }
}

#[derive(Clone, Copy)]
struct StdoutWriter {
    ansi: bool,
}

enum StdoutInner {
    Plain(io::Stdout),
    Ansi(anstream::AutoStream<io::Stdout>),
}

enum StdoutOutput {
    Null,
    Logged {
        _gate: MutexGuard<'static, ()>,
        inner: StdoutInner,
    },
}

impl io::Write for StdoutOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Null => Ok(buf.len()),
            Self::Logged { inner, .. } => match inner {
                StdoutInner::Plain(stdout) => stdout.write(buf),
                StdoutInner::Ansi(stdout) => stdout.write(buf),
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Null => Ok(()),
            Self::Logged { inner, .. } => match inner {
                StdoutInner::Plain(stdout) => stdout.flush(),
                StdoutInner::Ansi(stdout) => stdout.flush(),
            },
        }
    }
}

impl<'a> MakeWriter<'a> for StdoutWriter {
    type Writer = StdoutOutput;

    fn make_writer(&'a self) -> Self::Writer {
        if SUSPENDED.load(Ordering::Acquire) {
            return StdoutOutput::Null;
        }
        let gate = OUTPUT_GATE.lock().unwrap_or_else(|e| e.into_inner());
        if SUSPENDED.load(Ordering::Acquire) {
            drop(gate);
            return StdoutOutput::Null;
        }
        let inner = if self.ansi {
            // AutoStream enables virtual terminal processing on Windows and
            // falls back to the console API when that is unavailable.
            StdoutInner::Ansi(anstream::AutoStream::always(io::stdout()))
        } else {
            StdoutInner::Plain(io::stdout())
        };
        StdoutOutput::Logged { _gate: gate, inner }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_use_local_offset_and_seconds() {
        let epoch = OffsetDateTime::from_unix_timestamp(0).unwrap();
        let utc = format_timestamp(epoch.to_offset(UtcOffset::UTC));
        assert_eq!(utc, "1970-01-01 00:00:00 +00:00");

        let offset = UtcOffset::from_whole_seconds(8 * 3600).unwrap();
        let local = format_timestamp(epoch.to_offset(offset));
        assert_eq!(local, "1970-01-01 08:00:00 +08:00");

        let west = UtcOffset::from_whole_seconds(-(5 * 3600 + 30 * 60)).unwrap();
        let local = format_timestamp(epoch.to_offset(west));
        assert_eq!(local, "1969-12-31 18:30:00 -05:30");
    }

    #[test]
    fn plain_lines_use_the_compact_layout() {
        let attrs = vec![("low".into(), "20".into()), ("high".into(), "40".into())];
        let line = render_line(
            "2026-12-15 12:34:56 +08:00",
            Level::INFO,
            "Connection manager enabled",
            &attrs,
            false,
        );
        assert_eq!(
            line,
            "[2026-12-15 12:34:56 +08:00] [INFO] Connection manager enabled (low: 20) (high: 40)"
        );
    }

    #[test]
    fn control_characters_cannot_forge_log_lines() {
        let attrs = vec![("reason".into(), "ok\n\u{1b}[31mfake\rline".into())];
        let line = render_line(
            "2026-12-15 12:34:56 +08:00",
            Level::WARN,
            "remote\r\nmessage\u{202e}",
            &attrs,
            false,
        );
        assert!(
            line.chars()
                .all(|character| !character.is_control() && !is_unsafe_format_char(character))
        );
        assert!(line.contains("remote\\r\\nmessage\\u{202e}"));
        assert!(line.contains("ok\\n\\u{1b}[31mfake\\rline"));
    }

    #[test]
    fn terminal_lines_color_levels_and_attributes() {
        let attrs = vec![("error".into(), "boom".into())];
        let line = render_line(
            "2026-12-15 12:34:56 +08:00",
            Level::WARN,
            "NAT detection failed",
            &attrs,
            true,
        );
        assert_eq!(
            line,
            "\x1b[33m[2026-12-15 12:34:56 +08:00] [WARN] NAT detection failed\x1b[0m \x1b[90m(error: boom)\x1b[0m"
        );
    }

    #[test]
    fn parses_common_timezone_offsets() {
        assert_eq!(parse_offset("UTC"), Some(UtcOffset::UTC));
        assert_eq!(
            parse_offset("+08:00").map(UtcOffset::whole_seconds),
            Some(8 * 3600)
        );
        assert_eq!(
            parse_offset("GMT-0530").map(UtcOffset::whole_seconds),
            Some(-(5 * 3600 + 30 * 60))
        );
        assert_eq!(parse_offset("Asia/Shanghai"), None);
        assert_eq!(parse_offset("UTC+99"), None);
        assert_eq!(parse_offset("+\u{20ac}a"), None);
    }

    #[test]
    fn default_filter_only_enables_f2p_targets() {
        let directives = default_filter_directives("warning");
        assert_eq!(
            directives,
            "f2p=warn,f2p_cli=warn,f2p_config=warn,f2p_core=warn,f2p_net=warn,f2p_p2p=warn,f2p_proto=warn,f2p_punch=warn"
        );
        assert!(!directives.contains("libp2p"));
        assert!(!directives.contains("info"));
        assert_eq!(normalize_level("UNKNOWN"), "info");
    }
}
