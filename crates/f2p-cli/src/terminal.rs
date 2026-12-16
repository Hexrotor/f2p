//! Terminal rendering and raw keyboard input for the interactive wizard.
//!
//! The UI uses basic ANSI escapes, light box-drawing characters and simple
//! 16-color accents. Terminals with a non-UTF-8 locale get plain ASCII box
//! characters instead; `NO_COLOR` removes the color codes, and `TERM=dumb`
//! makes the wizard fall back to the line-based flow in main.rs. The same
//! fallback applies when the terminal is too small for the dialog at startup;
//! if it becomes too small during the wizard, the wizard pauses and waits for
//! it to grow again while preserving state. On Windows the output code page is
//! switched to UTF-8 and virtual-terminal processing is required, falling back
//! to the line flow when either is unavailable.
//!
//! Raw terminal state is restored on normal exit, handled termination signals
//! and panics. Dialog rows leave at least the final terminal column unused so
//! terminals never receive a write that could trigger automatic wrapping.

use std::{
    env,
    io::{self, Write},
    sync::{Arc, Mutex},
};

const MIN_WIDTH: usize = 64;
const MIN_HEIGHT: usize = 16;
const MAX_BOX_WIDTH: usize = 80;
const RESET: &str = "\x1b[0m";

/// Border characters chosen from the terminal's locale. On Unix, terminals
/// whose locale explicitly names a non-UTF-8 charset get plain ASCII borders
/// so the layout never shows mojibake.
#[derive(Clone, Copy)]
struct Chars {
    top_left: char,
    top_right: char,
    bottom_left: char,
    bottom_right: char,
    horizontal: char,
    vertical: char,
    title_left: char,
    title_right: char,
}

const UNICODE_CHARS: Chars = Chars {
    top_left: '┌',
    top_right: '┐',
    bottom_left: '└',
    bottom_right: '┘',
    horizontal: '─',
    vertical: '│',
    title_left: '┤',
    title_right: '├',
};

#[cfg(not(windows))]
const ASCII_CHARS: Chars = Chars {
    top_left: '+',
    top_right: '+',
    bottom_left: '+',
    bottom_right: '+',
    horizontal: '-',
    vertical: '|',
    title_left: '[',
    title_right: ']',
};

fn terminal_chars() -> Chars {
    #[cfg(unix)]
    {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(|key| env::var(key).ok().filter(|value| !value.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let non_utf8 = locale == "c"
            || locale == "posix"
            || (locale.contains('.') && !locale.contains("utf-8") && !locale.contains("utf8"));
        if non_utf8 { ASCII_CHARS } else { UNICODE_CHARS }
    }
    #[cfg(windows)]
    {
        // RawGuard switches the console output code page to UTF-8 and enables
        // virtual terminal processing before any drawing happens.
        UNICODE_CHARS
    }
    #[cfg(not(any(unix, windows)))]
    {
        ASCII_CHARS
    }
}

/// Visual roles understood by the renderer. Only bold, dim, reverse and the
/// basic 16-color palette are used; everything else is left to the terminal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Style {
    Normal,
    Bold,
    Dim,
    Border,
    BorderFocus,
    Selected,
    Error,
}

fn style_code(style: Style, color: bool) -> &'static str {
    match style {
        Style::Normal => "",
        Style::Bold => "\x1b[1m",
        Style::Dim => "\x1b[2m",
        Style::Border => {
            if color {
                "\x1b[36m"
            } else {
                "\x1b[2m"
            }
        }
        Style::BorderFocus => {
            if color {
                "\x1b[1;36m"
            } else {
                "\x1b[1m"
            }
        }
        Style::Selected => "\x1b[1;7m",
        Style::Error => {
            if color {
                "\x1b[1;31m"
            } else {
                "\x1b[1m"
            }
        }
    }
}

fn apply(text: &str, style: Style, color: bool) -> String {
    if style == Style::Normal || text.is_empty() {
        text.to_string()
    } else {
        format!("{}{}{}", style_code(style, color), text, RESET)
    }
}

fn clip_prefix(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

fn clip_tail(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_string();
    }
    text.chars().skip(count - width).collect()
}

pub(crate) fn justify(text: &str, width: usize) -> String {
    let mut out = clip_prefix(text, width);
    let used = out.chars().count();
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

fn full_row(text: &str, width: usize, style: Style, color: bool) -> String {
    let text = justify(text, width);
    apply(&text, style, color)
}

fn segments_row(segments: &[(Style, String)], width: usize, color: bool) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for (style, text) in segments {
        if used >= width {
            break;
        }
        let clipped = clip_prefix(text, width - used);
        used += clipped.chars().count();
        out.push_str(&apply(&clipped, *style, color));
    }
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

fn center_plain(text: &str, width: usize, style: Style, color: bool) -> String {
    let clipped = clip_prefix(text, width);
    let len = clipped.chars().count();
    let left = width.saturating_sub(len) / 2;
    let right = width.saturating_sub(left + len);
    let mut out = " ".repeat(left);
    out.push_str(&apply(&clipped, style, color));
    out.push_str(&" ".repeat(right));
    out
}

fn size_fits(columns: usize, rows: usize) -> bool {
    columns >= MIN_WIDTH && rows >= MIN_HEIGHT
}

/// Reports whether the attached terminal can host the full-screen wizard.
/// `try_run` checks this before entering raw mode so small terminals go
/// straight to the line-based flow without an alternate-screen flash.
pub(crate) fn wizard_size_supported() -> bool {
    let (columns, rows) = platform::size();
    size_fits(columns, rows)
}

/// Text layout helper for one wizard screen. Every returned row is padded to
/// `inner` columns so the surrounding frame stays aligned after resizing.
pub(crate) struct Frame {
    inner: usize,
    color: bool,
}

impl Frame {
    pub(crate) fn blank(&self) -> String {
        " ".repeat(self.inner)
    }

    pub(crate) fn full(&self, text: &str, style: Style) -> String {
        full_row(text, self.inner, style, self.color)
    }

    pub(crate) fn centered(&self, text: &str, style: Style) -> String {
        let clipped = clip_prefix(text, self.inner);
        let length = clipped.chars().count();
        let left = self.inner.saturating_sub(length) / 2;
        let right = self.inner.saturating_sub(length + left);
        let row = format!("{}{clipped}{}", " ".repeat(left), " ".repeat(right));
        self.full(&row, style)
    }

    pub(crate) fn segs(&self, segments: &[(Style, String)]) -> String {
        segments_row(segments, self.inner, self.color)
    }

    pub(crate) fn right_segs(&self, segments: &[(Style, String)]) -> String {
        let total: usize = segments.iter().map(|(_, text)| text.chars().count()).sum();
        if total >= self.inner {
            return self.segs(segments);
        }
        let mut all = vec![(Style::Normal, " ".repeat(self.inner - total))];
        all.extend(segments.iter().cloned());
        self.segs(&all)
    }

    pub(crate) fn message_lines(&self, error: Option<&str>, hint: &str) -> Vec<String> {
        let (style, text) = match error {
            Some(error) => (Style::Error, error),
            None => (Style::Dim, hint),
        };
        let width = self.inner.max(1);
        let mut lines = Vec::new();
        let mut current = String::new();
        for word in text.split_whitespace() {
            let word = clip_prefix(word, width);
            if current.is_empty() {
                current = word;
            } else if current.chars().count() + 1 + word.chars().count() <= width {
                current.push(' ');
                current.push_str(&word);
            } else {
                lines.push(std::mem::take(&mut current));
                current = word;
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
            .into_iter()
            .map(|line| self.segs(&[(style, line)]))
            .collect()
    }

    pub(crate) fn field_row(
        &self,
        label: &str,
        label_width: usize,
        value: &str,
        placeholder: &str,
        cursor: Option<usize>,
    ) -> String {
        let field_width = self.inner.saturating_sub(8 + label_width).max(8);
        let focused = cursor.is_some();
        let bracket = if focused {
            Style::BorderFocus
        } else {
            Style::Border
        };
        let mut segments = vec![
            (
                if focused { Style::Bold } else { Style::Normal },
                format!("{} ", if focused { ">" } else { " " }),
            ),
            (
                if focused { Style::Bold } else { Style::Normal },
                justify(&clip_prefix(label, label_width), label_width),
            ),
            (Style::Normal, "  ".to_string()),
            (bracket, "[ ".to_string()),
        ];
        let chars: Vec<char> = value.chars().collect();
        let length = chars.len();
        let mut used = 0usize;
        if length == 0 {
            if focused {
                segments.push((Style::Selected, " ".to_string()));
                used += 1;
            }
            let shown = clip_prefix(placeholder, field_width.saturating_sub(used));
            used += shown.chars().count();
            if !shown.is_empty() {
                segments.push((Style::Dim, shown));
            }
        } else if let Some(cursor) = cursor {
            let cursor = cursor.min(length);
            if cursor == length {
                let visible = field_width.saturating_sub(1).max(1);
                let start = length.saturating_sub(visible);
                let shown: String = chars[start..].iter().collect();
                used += shown.chars().count();
                segments.push((Style::Normal, shown));
                if used < field_width {
                    segments.push((Style::Selected, " ".to_string()));
                    used += 1;
                }
            } else {
                let window = field_width.max(1);
                let start = if length <= window {
                    0
                } else {
                    let mut start = cursor.saturating_sub(window / 2);
                    if start + window > length {
                        start = length - window;
                    }
                    start
                };
                let end = (start + window).min(length);
                if cursor > start {
                    segments.push((Style::Normal, chars[start..cursor].iter().collect()));
                    used += cursor - start;
                }
                segments.push((Style::Selected, chars[cursor].to_string()));
                used += 1;
                if cursor + 1 < end {
                    segments.push((Style::Normal, chars[cursor + 1..end].iter().collect()));
                    used += end - cursor - 1;
                }
            }
        } else {
            let shown = clip_tail(value, field_width);
            used += shown.chars().count();
            segments.push((Style::Normal, shown));
        }
        if used < field_width {
            segments.push((Style::Normal, " ".repeat(field_width - used)));
        }
        segments.push((bracket, " ]".to_string()));
        self.segs(&segments)
    }

    pub(crate) fn summary_line(&self, label: &str, value: &str) -> Vec<String> {
        // A value that fits on a full row moves whole to the next row so it
        // stays copyable in one piece. Longer values use the remaining columns
        // beside the label, then continue on indented rows.
        let label_width = 14usize.min(self.inner.saturating_sub(4));
        let prefix = justify(&clip_prefix(label, label_width), label_width);
        let chars: Vec<char> = value.chars().collect();
        let first_width = self.inner.saturating_sub(prefix.chars().count() + 2);
        if chars.len() <= first_width {
            return vec![self.segs(&[
                (Style::Normal, prefix),
                (Style::Normal, "  ".to_string()),
                (Style::Bold, value.to_string()),
            ])];
        }
        if chars.len() <= self.inner {
            return vec![
                self.segs(&[(Style::Normal, prefix)]),
                self.segs(&[(Style::Normal, value.to_string())]),
            ];
        }
        let mut lines = Vec::new();
        let width = self.inner.saturating_sub(2).max(1);
        if first_width > 0 {
            let first: String = chars[..first_width].iter().collect();
            lines.push(self.segs(&[
                (Style::Normal, prefix),
                (Style::Normal, "  ".to_string()),
                (Style::Bold, first),
            ]));
            for chunk in chars[first_width..].chunks(width) {
                let text: String = chunk.iter().collect();
                lines.push(self.segs(&[(Style::Normal, "  ".to_string()), (Style::Normal, text)]));
            }
        } else {
            lines.push(self.segs(&[(Style::Bold, prefix)]));
            for chunk in chars.chunks(width) {
                let text: String = chunk.iter().collect();
                lines.push(self.segs(&[(Style::Normal, "  ".to_string()), (Style::Normal, text)]));
            }
        }
        lines
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Restores the screen and terminal modes before the previous panic hook
/// prints the panic message. Release builds abort on panic, so destructors do
/// not run; the hook is the only cleanup path there.
struct PanicGuard {
    previous: Arc<Mutex<Option<PanicHook>>>,
}

impl PanicGuard {
    fn install(restore: platform::RestoreState) -> Self {
        let previous = Arc::new(Mutex::new(Some(std::panic::take_hook())));
        let hook_previous = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            {
                let mut stdout = io::stdout().lock();
                let _ = write!(stdout, "{RESET}\x1b[?25h\x1b[?1049l");
                let _ = stdout.flush();
            }
            restore.restore();
            let guard = hook_previous.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(previous) = guard.as_ref() {
                previous(info);
            }
        }));
        Self { previous }
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        let previous = self
            .previous
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(previous) = previous {
            let _ = std::panic::take_hook();
            std::panic::set_hook(previous);
        }
    }
}

/// Owns the terminal for one wizard session: alternate screen, hidden cursor
/// and raw keyboard input. Dropping it restores all three before the platform
/// guard restores the input/console modes.
pub(crate) struct Terminal {
    raw: platform::RawGuard,
    color: bool,
    chars: Chars,
    _panic: PanicGuard,
    last_size: Option<(usize, usize)>,
    previous: Vec<String>,
}

impl Terminal {
    pub(crate) fn enter() -> io::Result<Self> {
        let raw = platform::RawGuard::enter()?;
        let panic_guard = PanicGuard::install(raw.restore_state());
        let color = env::var_os("NO_COLOR")
            .map(|value| value.is_empty())
            .unwrap_or(true);
        let terminal = Self {
            raw,
            color,
            chars: terminal_chars(),
            _panic: panic_guard,
            last_size: None,
            previous: Vec::new(),
        };
        let mut stdout = io::stdout().lock();
        write!(stdout, "\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
        stdout.flush()?;
        Ok(terminal)
    }

    /// Redraws changed screen rows and waits for one key. A resize arrives as
    /// `Key::Resize` so the caller can redraw without disturbing input state.
    /// If the window becomes too small mid-session, a short message is shown
    /// and the wizard waits for the window to grow back, preserving all state.
    pub(crate) fn draw_and_read<F>(
        &mut self,
        wizard_title: &str,
        footer: &str,
        preferred_inner: usize,
        build: F,
    ) -> io::Result<Key>
    where
        F: Fn(&Frame) -> Vec<String>,
    {
        loop {
            let (columns, rows) = platform::size();
            if size_fits(columns, rows)
                && let Some(lines) =
                    self.render(columns, rows, wizard_title, footer, preferred_inner, &build)
            {
                let update = self.compose_update(columns, rows, lines);
                if !update.is_empty() {
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(update.as_bytes())?;
                    stdout.flush()?;
                }
                return self.raw.read_key();
            }
            self.write_too_small(columns, rows)?;
            match self.raw.wait_for_resize((columns, rows))? {
                Key::Resize => {}
                other => return Ok(other),
            }
        }
    }

    /// Produces the minimal escape sequence that updates changed rows in
    /// place. Unchanged rows, including box borders, are left untouched so
    /// typing does not repaint the whole dialog. A full clear is emitted only
    /// when the terminal size changes or the cached screen is invalidated.
    fn compose_update(&mut self, columns: usize, rows: usize, lines: Vec<String>) -> String {
        let width = columns.saturating_sub(1).max(1);
        let blank = " ".repeat(width);
        let mut out = String::new();
        if self.last_size != Some((columns, rows)) || self.previous.len() != rows {
            out.push_str("\x1b[2J\x1b[H");
            self.previous = vec![blank; rows];
            self.last_size = Some((columns, rows));
        }
        for (index, line) in lines.iter().enumerate() {
            if self.previous.get(index) != Some(line) {
                out.push_str(&format!("\x1b[{};1H", index + 1));
                out.push_str(line);
                self.previous[index] = line.clone();
            }
        }
        out
    }

    fn write_too_small(&mut self, columns: usize, rows: usize) -> io::Result<()> {
        self.last_size = None;
        self.previous.clear();
        let width = columns.saturating_sub(1).max(1);
        let mut lines = vec![
            "Terminal is too small".to_string(),
            format!("Enlarge the window to continue (now {columns}x{rows})"),
        ];
        if !size_fits(columns, rows) {
            lines.push(format!("Minimum size: {MIN_WIDTH}x{MIN_HEIGHT}"));
        }
        lines.push("Esc: back   Ctrl+C: cancel".to_string());
        let mut out = String::from("\x1b[2J\x1b[H");
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                out.push_str("\r\n");
            }
            let style = if index == 0 { Style::Bold } else { Style::Dim };
            out.push_str(&center_plain(line, width, style, self.color));
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(out.as_bytes())?;
        stdout.flush()
    }

    fn render<F>(
        &self,
        columns: usize,
        rows: usize,
        wizard_title: &str,
        footer: &str,
        preferred_inner: usize,
        build: &F,
    ) -> Option<Vec<String>>
    where
        F: Fn(&Frame) -> Vec<String>,
    {
        let max_inner = columns
            .saturating_sub(4)
            .min(MAX_BOX_WIDTH)
            .saturating_sub(6);
        let inner = preferred_inner.min(max_inner);
        let box_width = inner + 6;
        let frame = Frame {
            inner,
            color: self.color,
        };
        let mut body = build(&frame);
        let footer_line = center_plain(footer.trim(), inner, Style::Dim, self.color);
        let mut interior = Vec::with_capacity(body.len() + 3);
        interior.push(" ".repeat(inner));
        interior.extend(body.iter().cloned());
        interior.push(" ".repeat(inner));
        interior.push(footer_line.clone());
        let mut box_height = interior.len() + 2;
        if box_height > rows {
            // Compact spacing keeps a content-heavy screen visible at the
            // minimum height before asking the user to enlarge the terminal.
            interior.clear();
            interior.append(&mut body);
            interior.push(footer_line);
            box_height = interior.len() + 2;
        }
        if box_height > rows {
            return None;
        }

        let chars = self.chars;
        let title = format!(" F2P Setup - {wizard_title} ");
        let title_width = title.chars().count();
        let dashes = box_width.saturating_sub(4 + title_width);
        let left = dashes / 2;
        let right = dashes - left;
        let text = |character: char| character.to_string();
        let top = format!(
            "{}{}{}{}{}{}{}",
            apply(&text(chars.top_left), Style::Border, self.color),
            apply(
                &chars.horizontal.to_string().repeat(left),
                Style::Border,
                self.color
            ),
            apply(&text(chars.title_left), Style::Border, self.color),
            apply(&title, Style::Bold, self.color),
            apply(&text(chars.title_right), Style::Border, self.color),
            apply(
                &chars.horizontal.to_string().repeat(right),
                Style::Border,
                self.color
            ),
            apply(&text(chars.top_right), Style::Border, self.color),
        );
        let bottom = format!(
            "{}{}{}",
            apply(&text(chars.bottom_left), Style::Border, self.color),
            apply(
                &chars
                    .horizontal
                    .to_string()
                    .repeat(box_width.saturating_sub(2)),
                Style::Border,
                self.color,
            ),
            apply(&text(chars.bottom_right), Style::Border, self.color),
        );
        let side = apply(&text(chars.vertical), Style::Border, self.color);
        let margin_len = (columns - box_width) / 2;
        let margin = " ".repeat(margin_len);
        let width = columns.saturating_sub(1).max(1);
        let pad_right = width.saturating_sub(margin_len + box_width);
        let right_margin = " ".repeat(pad_right);
        let mut lines = Vec::with_capacity(box_height);
        lines.push((margin.clone(), top));
        for line in interior {
            lines.push((margin.clone(), format!("{side}  {line}  {side}")));
        }
        lines.push((margin, bottom));

        let top_margin = (rows - box_height) / 2;
        let mut screen = vec![" ".repeat(width); rows];
        for (offset, (margin, line)) in lines.into_iter().enumerate() {
            screen[top_margin + offset] = format!("{margin}{line}{right_margin}");
        }
        Some(screen)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let mut stdout = io::stdout().lock();
        let _ = write!(stdout, "{RESET}\x1b[?25h\x1b[?1049l");
        let _ = stdout.flush();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Backspace,
    ClearLine,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    Tab,
    ShiftTab,
    Enter,
    Escape,
    Interrupt,
    Resize,
}

#[cfg(unix)]
mod platform {
    use super::Key;
    use std::{
        collections::VecDeque,
        io,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicI32, Ordering},
        },
    };

    static TERMINATE_SIGNAL: AtomicI32 = AtomicI32::new(0);
    static RESIZED: AtomicBool = AtomicBool::new(false);

    struct TermiosRestore {
        fd: libc::c_int,
        original: libc::termios,
    }

    /// Shared snapshot used by the panic hook to leave raw mode before the
    /// process aborts. Restoring is idempotent.
    #[derive(Clone)]
    pub(super) struct RestoreState(Arc<TermiosRestore>);

    impl RestoreState {
        pub(super) fn restore(&self) {
            unsafe {
                libc::tcsetattr(self.0.fd, libc::TCSANOW, &self.0.original);
            }
        }
    }

    extern "C" fn mark_signal(signal: libc::c_int) {
        if signal == libc::SIGWINCH {
            RESIZED.store(true, Ordering::Release);
        } else {
            TERMINATE_SIGNAL.store(signal, Ordering::Release);
        }
    }

    struct SignalGuard {
        previous: Vec<(libc::c_int, libc::sigaction)>,
    }
    impl Drop for SignalGuard {
        fn drop(&mut self) {
            for (signal, old) in self.previous.iter().rev() {
                unsafe {
                    libc::sigaction(*signal, old, std::ptr::null_mut());
                }
            }
        }
    }
    struct TermiosGuard {
        state: RestoreState,
    }
    impl Drop for TermiosGuard {
        fn drop(&mut self) {
            self.state.restore();
        }
    }

    /// Holds the terminal in raw mode until dropped. Signal flags are cleared
    /// before handlers are installed so a signal arriving during setup is not
    /// lost. A terminating signal is re-raised only after the termios state and
    /// handlers are restored (`RaiseGuard` drops last).
    pub(super) struct RawGuard {
        fd: libc::c_int,
        _termios: TermiosGuard,
        _signals: SignalGuard,
        pending: VecDeque<u8>,
        last_size: (usize, usize),
        _raise: RaiseGuard,
    }

    struct RaiseGuard;
    impl Drop for RaiseGuard {
        fn drop(&mut self) {
            let signal = TERMINATE_SIGNAL.swap(0, Ordering::AcqRel);
            if signal != 0 {
                unsafe {
                    libc::raise(signal);
                }
            }
        }
    }

    impl RawGuard {
        pub(super) fn enter() -> io::Result<Self> {
            use std::mem;
            TERMINATE_SIGNAL.store(0, Ordering::Release);
            RESIZED.store(false, Ordering::Release);
            let fd = libc::STDIN_FILENO;
            let mut original: libc::termios = unsafe { mem::zeroed() };
            if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ECHONL | libc::ISIG | libc::IEXTEN);
            raw.c_iflag &= !libc::IXON;
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;

            let mut action: libc::sigaction = unsafe { mem::zeroed() };
            action.sa_sigaction = mark_signal as *const () as libc::sighandler_t;
            action.sa_flags = 0;
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            let mut signals = SignalGuard {
                previous: Vec::with_capacity(5),
            };
            for signal in [
                libc::SIGINT,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGQUIT,
                libc::SIGWINCH,
            ] {
                let mut old: libc::sigaction = unsafe { mem::zeroed() };
                if unsafe { libc::sigaction(signal, &action, &mut old) } != 0 {
                    let error = io::Error::last_os_error();
                    drop(signals);
                    return Err(error);
                }
                signals.previous.push((signal, old));
            }
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
                let error = io::Error::last_os_error();
                drop(signals);
                let pending = TERMINATE_SIGNAL.swap(0, Ordering::AcqRel);
                if pending != 0 {
                    unsafe {
                        libc::raise(pending);
                    }
                }
                return Err(error);
            }
            let state = RestoreState(Arc::new(TermiosRestore { fd, original }));
            Ok(Self {
                fd,
                _termios: TermiosGuard { state },
                _signals: signals,
                pending: VecDeque::new(),
                last_size: size(),
                _raise: RaiseGuard,
            })
        }

        pub(super) fn restore_state(&self) -> RestoreState {
            self._termios.state.clone()
        }

        pub(super) fn wait_for_resize(&mut self, initial: (usize, usize)) -> io::Result<Key> {
            loop {
                if TERMINATE_SIGNAL.load(Ordering::Acquire) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "terminated by signal",
                    ));
                }
                if RESIZED.swap(false, Ordering::AcqRel) {
                    self.last_size = size();
                    return Ok(Key::Resize);
                }
                if size() != initial {
                    self.last_size = size();
                    return Ok(Key::Resize);
                }
                if !poll_ready(self.fd, 100)? {
                    continue;
                }
                let byte = self.next_byte()?;
                if matches!(byte, 0x03 | 0x04) {
                    return Ok(Key::Interrupt);
                }
                if byte == 0x1b {
                    match read_escape(self)? {
                        Some(Key::Escape) => return Ok(Key::Escape),
                        Some(Key::Interrupt) => return Ok(Key::Interrupt),
                        _ => {}
                    }
                }
            }
        }

        pub(super) fn read_key(&mut self) -> io::Result<Key> {
            loop {
                if let Some(key) = self.read_key_once()? {
                    return Ok(key);
                }
            }
        }

        fn read_key_once(&mut self) -> io::Result<Option<Key>> {
            loop {
                if TERMINATE_SIGNAL.load(Ordering::Acquire) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "terminated by signal",
                    ));
                }
                if RESIZED.swap(false, Ordering::AcqRel) {
                    self.last_size = size();
                    return Ok(Some(Key::Resize));
                }
                let current_size = size();
                if current_size != self.last_size {
                    self.last_size = current_size;
                    return Ok(Some(Key::Resize));
                }
                if !poll_ready(self.fd, 100)? {
                    continue;
                }
                let byte = self.next_byte()?;
                match byte {
                    0x03 | 0x04 => return Ok(Some(Key::Interrupt)),
                    0x09 => return Ok(Some(Key::Tab)),
                    0x7f | 0x08 => return Ok(Some(Key::Backspace)),
                    0x15 => return Ok(Some(Key::ClearLine)),
                    b'\r' | b'\n' => return Ok(Some(Key::Enter)),
                    0x1b => return read_escape(self),
                    0x20..=0x7e => return Ok(Some(Key::Char(byte as char))),
                    // UTF-8 sequences may be truncated or corrupted by paste.
                    // Never wait indefinitely for continuation bytes: a
                    // non-continuation byte is pushed back so a following Esc or
                    // Ctrl+C still gets processed normally.
                    0x80..=0xf7 => {
                        let length = if byte & 0xE0 == 0xC0 {
                            2
                        } else if byte & 0xF0 == 0xE0 {
                            3
                        } else if byte & 0xF8 == 0xF0 {
                            4
                        } else {
                            return Ok(None);
                        };
                        let mut bytes = [0u8; 4];
                        bytes[0] = byte;
                        for slot in bytes.iter_mut().take(length).skip(1) {
                            if !poll_ready(self.fd, 20)? {
                                return Ok(None);
                            }
                            let continuation = self.next_byte()?;
                            if continuation & 0xC0 != 0x80 {
                                self.pending.push_front(continuation);
                                return Ok(None);
                            }
                            *slot = continuation;
                        }
                        if let Ok(text) = std::str::from_utf8(&bytes[..length])
                            && let Some(character) = text.chars().next()
                        {
                            return Ok(Some(Key::Char(character)));
                        }
                    }
                    _ => {}
                }
            }
        }

        fn next_byte(&mut self) -> io::Result<u8> {
            if let Some(byte) = self.pending.pop_front() {
                return Ok(byte);
            }
            loop {
                let mut byte = 0u8;
                let read =
                    unsafe { libc::read(self.fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if read < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        if TERMINATE_SIGNAL.load(Ordering::Acquire) != 0 {
                            return Err(error);
                        }
                        continue;
                    }
                    return Err(error);
                }
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected end of file",
                    ));
                }
                return Ok(byte);
            }
        }
    }

    pub(super) fn size() -> (usize, usize) {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
        if result == 0 && size.ws_col > 0 && size.ws_row > 0 {
            (usize::from(size.ws_col), usize::from(size.ws_row))
        } else {
            (80, 24)
        }
    }

    fn poll_ready(fd: libc::c_int, timeout_ms: i32) -> io::Result<bool> {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let polled = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(polled > 0)
    }

    /// ESC is both a standalone key and the prefix of cursor/function-key
    /// sequences and Alt/Option combinations. A short poll separates a
    /// standalone ESC from longer input. Unknown Alt combinations are consumed
    /// instead of cancelling the wizard; Alt+Backspace maps to Backspace.
    fn read_escape(raw: &mut RawGuard) -> io::Result<Option<Key>> {
        if !poll_ready(raw.fd, 20)? {
            return Ok(Some(Key::Escape));
        }
        let next = raw.next_byte()?;
        if next == 0x1b {
            raw.pending.push_front(next);
            return Ok(Some(Key::Escape));
        }
        if next != b'[' && next != b'O' {
            return Ok(match next {
                0x03 | 0x04 => Some(Key::Interrupt),
                0x7f | 0x08 => Some(Key::Backspace),
                _ => None,
            });
        }
        let mut sequence = String::new();
        for _ in 0..8 {
            if !poll_ready(raw.fd, 20)? {
                return Ok(None);
            }
            let byte = raw.next_byte()?;
            sequence.push(byte as char);
            if (0x40..=0x7e).contains(&byte) {
                break;
            }
        }
        Ok(match sequence.as_str() {
            "A" => Some(Key::Up),
            "B" => Some(Key::Down),
            "C" => Some(Key::Right),
            "D" => Some(Key::Left),
            "H" | "1~" | "7~" => Some(Key::Home),
            "F" | "4~" | "8~" => Some(Key::End),
            "3~" => Some(Key::Delete),
            "Z" => Some(Key::ShiftTab),
            _ => None,
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::Key;
    use std::{
        collections::VecDeque,
        io,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT,
        ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_PROCESSED_OUTPUT, ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        ENABLE_WINDOW_INPUT, GetConsoleMode, GetConsoleOutputCP, GetConsoleScreenBufferInfo,
        GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
        SetConsoleOutputCP,
    };

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    struct ConsoleRestore {
        input: usize,
        output: usize,
        input_mode: u32,
        output_mode: u32,
        code_page: u32,
    }

    #[derive(Clone)]
    pub(super) struct RestoreState(Arc<ConsoleRestore>);

    impl RestoreState {
        pub(super) fn restore(&self) {
            unsafe {
                SetConsoleMode(self.0.input as HANDLE, self.0.input_mode);
                SetConsoleMode(self.0.output as HANDLE, self.0.output_mode);
                SetConsoleOutputCP(self.0.code_page);
            }
        }
    }

    unsafe extern "system" fn mark_cancel(ctrl_type: u32) -> windows_sys::core::BOOL {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            INTERRUPTED.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }

    struct CtrlGuard;
    impl Drop for CtrlGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleCtrlHandler(Some(mark_cancel), 0);
            }
        }
    }
    struct ModeGuard {
        handle: HANDLE,
        mode: u32,
    }
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.mode);
            }
        }
    }
    struct CodePageGuard {
        original: u32,
    }
    impl Drop for CodePageGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleOutputCP(self.original);
            }
        }
    }

    pub(super) struct RawGuard {
        input: HANDLE,
        _input_guard: ModeGuard,
        _output_guard: ModeGuard,
        _ctrl: CtrlGuard,
        _code_page: CodePageGuard,
        restore: RestoreState,
        pending: VecDeque<Key>,
        pending_high: Option<u16>,
        last_size: (usize, usize),
    }

    pub(super) fn size() -> (usize, usize) {
        let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if output.is_null() || output as usize == usize::MAX {
            return (80, 24);
        }
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if unsafe { GetConsoleScreenBufferInfo(output, &mut info) } == 0 {
            return (80, 24);
        }
        let width = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
        let height = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
        if width > 0 && height > 0 {
            (width as usize, height as usize)
        } else {
            (80, 24)
        }
    }

    // Pseudo-console and console VT behavior differ between Windows releases.
    // Enabling virtual-terminal output is a hard prerequisite: if it fails,
    // enter returns an error and the wizard falls back to line prompts instead
    // of printing escape sequences to a console that would show them literally.

    impl RawGuard {
        pub(super) fn enter() -> io::Result<Self> {
            INTERRUPTED.store(false, Ordering::Release);
            let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            if input.is_null() || input as usize == usize::MAX {
                return Err(io::Error::other("missing console input handle"));
            }
            let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            if output.is_null() || output as usize == usize::MAX {
                return Err(io::Error::other("missing console output handle"));
            }
            let original_code_page = unsafe { GetConsoleOutputCP() };
            if original_code_page != 65001 && unsafe { SetConsoleOutputCP(65001) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let code_page_guard = CodePageGuard {
                original: original_code_page,
            };
            let mut input_mode = 0u32;
            if unsafe { GetConsoleMode(input, &mut input_mode) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut output_mode = 0u32;
            if unsafe { GetConsoleMode(output, &mut output_mode) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let new_output =
                output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if unsafe { SetConsoleMode(output, new_output) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let output_guard = ModeGuard {
                handle: output,
                mode: output_mode,
            };
            let raw_mode = (input_mode
                & !(ENABLE_ECHO_INPUT
                    | ENABLE_LINE_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_MOUSE_INPUT
                    | ENABLE_QUICK_EDIT_MODE))
                | ENABLE_WINDOW_INPUT
                | ENABLE_EXTENDED_FLAGS;
            if unsafe { SetConsoleMode(input, raw_mode) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let input_guard = ModeGuard {
                handle: input,
                mode: input_mode,
            };
            if unsafe { SetConsoleCtrlHandler(Some(mark_cancel), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let restore = RestoreState(Arc::new(ConsoleRestore {
                input: input as usize,
                output: output as usize,
                input_mode,
                output_mode,
                code_page: original_code_page,
            }));
            Ok(Self {
                input,
                _input_guard: input_guard,
                _output_guard: output_guard,
                _ctrl: CtrlGuard,
                _code_page: code_page_guard,
                restore,
                pending: VecDeque::new(),
                pending_high: None,
                last_size: size(),
            })
        }

        pub(super) fn restore_state(&self) -> RestoreState {
            self.restore.clone()
        }

        pub(super) fn wait_for_resize(&mut self, initial: (usize, usize)) -> io::Result<Key> {
            const WINDOW_BUFFER_SIZE_EVENT: u32 = 4;
            self.pending.clear();
            self.pending_high = None;
            loop {
                if INTERRUPTED.load(Ordering::Acquire) {
                    return Ok(Key::Interrupt);
                }
                if size() != initial {
                    self.last_size = size();
                    return Ok(Key::Resize);
                }
                let mut events = 0u32;
                if unsafe { GetNumberOfConsoleInputEvents(self.input, &mut events) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if events == 0 {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                let mut record = INPUT_RECORD::default();
                let mut read = 0u32;
                if unsafe { ReadConsoleInputW(self.input, &mut record, 1, &mut read) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if read == 0 {
                    continue;
                }
                if u32::from(record.EventType) == WINDOW_BUFFER_SIZE_EVENT {
                    self.last_size = size();
                    return Ok(Key::Resize);
                }
                if u32::from(record.EventType) != KEY_EVENT {
                    continue;
                }
                let key = unsafe { record.Event.KeyEvent };
                if key.bKeyDown != 0 {
                    const VK_ESCAPE: u16 = 0x1B;
                    if key.wVirtualKeyCode == VK_ESCAPE {
                        return Ok(Key::Escape);
                    }
                    let character = unsafe { key.uChar.UnicodeChar };
                    if matches!(character, 0x03 | 0x04) {
                        return Ok(Key::Interrupt);
                    }
                }
            }
        }

        /// Console input is event based. Polling with a short sleep lets the
        /// loop notice Ctrl+C handling and window-size events without
        /// blocking; only key-down events represent input. Repeated events and
        /// UTF-16 surrogate pairs are queued in arrival order.
        pub(super) fn read_key(&mut self) -> io::Result<Key> {
            const VK_BACK: u16 = 0x08;
            const VK_TAB: u16 = 0x09;
            const VK_RETURN: u16 = 0x0D;
            const VK_ESCAPE: u16 = 0x1B;
            const VK_LEFT: u16 = 0x25;
            const VK_UP: u16 = 0x26;
            const VK_RIGHT: u16 = 0x27;
            const VK_DOWN: u16 = 0x28;
            const VK_HOME: u16 = 0x24;
            const VK_END: u16 = 0x23;
            const VK_DELETE: u16 = 0x2E;
            const SHIFT_PRESSED: u32 = 0x0010;
            const WINDOW_BUFFER_SIZE_EVENT: u32 = 4;
            const MAX_REPEAT: u16 = 256;

            loop {
                if INTERRUPTED.load(Ordering::Acquire) {
                    return Ok(Key::Interrupt);
                }
                if let Some(key) = self.pending.pop_front() {
                    return Ok(key);
                }
                let current_size = size();
                if current_size != self.last_size {
                    self.last_size = current_size;
                    return Ok(Key::Resize);
                }
                let mut events = 0u32;
                if unsafe { GetNumberOfConsoleInputEvents(self.input, &mut events) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if events == 0 {
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                let mut record = INPUT_RECORD::default();
                let mut read = 0u32;
                if unsafe { ReadConsoleInputW(self.input, &mut record, 1, &mut read) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if read == 0 {
                    continue;
                }
                if u32::from(record.EventType) == WINDOW_BUFFER_SIZE_EVENT {
                    self.pending_high = None;
                    self.last_size = size();
                    return Ok(Key::Resize);
                }
                if u32::from(record.EventType) != KEY_EVENT {
                    continue;
                }
                let key = unsafe { record.Event.KeyEvent };
                if key.bKeyDown == 0 {
                    continue;
                }
                let repeat = key.wRepeatCount.clamp(1, MAX_REPEAT) as usize;
                let special = match key.wVirtualKeyCode {
                    VK_BACK => Some(Key::Backspace),
                    VK_TAB => Some(if key.dwControlKeyState & SHIFT_PRESSED != 0 {
                        Key::ShiftTab
                    } else {
                        Key::Tab
                    }),
                    VK_RETURN => Some(Key::Enter),
                    VK_ESCAPE => Some(Key::Escape),
                    VK_UP => Some(Key::Up),
                    VK_DOWN => Some(Key::Down),
                    VK_LEFT => Some(Key::Left),
                    VK_RIGHT => Some(Key::Right),
                    VK_HOME => Some(Key::Home),
                    VK_END => Some(Key::End),
                    VK_DELETE => Some(Key::Delete),
                    _ => None,
                };
                if let Some(key) = special {
                    self.pending_high = None;
                    for _ in 0..repeat {
                        self.pending.push_back(key);
                    }
                    continue;
                }
                let unit = unsafe { key.uChar.UnicodeChar };
                let Some(character) = decode_utf16_unit(unit, &mut self.pending_high) else {
                    continue;
                };
                match character {
                    '\x03' | '\x04' => return Ok(Key::Interrupt),
                    '\x15' => {
                        for _ in 0..repeat {
                            self.pending.push_back(Key::ClearLine);
                        }
                    }
                    '\x08' | '\x7f' => {
                        for _ in 0..repeat {
                            self.pending.push_back(Key::Backspace);
                        }
                    }
                    '\t' => {
                        for _ in 0..repeat {
                            self.pending.push_back(Key::Tab);
                        }
                    }
                    '\r' | '\n' => {
                        for _ in 0..repeat {
                            self.pending.push_back(Key::Enter);
                        }
                    }
                    '\0'..='\x1f' => {}
                    character => {
                        for _ in 0..repeat {
                            self.pending.push_back(Key::Char(character));
                        }
                    }
                }
            }
        }
    }

    /// Decodes one UTF-16 code unit from a console key event. A high surrogate
    /// is held until the matching low surrogate arrives; other units clear it.
    fn decode_utf16_unit(unit: u16, pending_high: &mut Option<u16>) -> Option<char> {
        if (0xD800..=0xDBFF).contains(&unit) {
            *pending_high = Some(unit);
            return None;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            let high = pending_high.take()?;
            let code = 0x10000 + (((u32::from(high) - 0xD800) << 10) | (u32::from(unit) - 0xDC00));
            return char::from_u32(code);
        }
        *pending_high = None;
        char::from_u32(u32::from(unit))
    }

    #[cfg(test)]
    mod tests {
        use super::decode_utf16_unit;

        #[test]
        fn surrogate_pairs_decode_to_one_character() {
            let mut pending = None;
            assert_eq!(decode_utf16_unit(0xD83D, &mut pending), None);
            assert_eq!(decode_utf16_unit(0xDE00, &mut pending), Some('\u{1f600}'));
            assert_eq!(pending, None);
        }

        #[test]
        fn lone_or_interrupted_surrogates_are_dropped() {
            let mut pending = None;
            assert_eq!(decode_utf16_unit(0xDE00, &mut pending), None);
            assert_eq!(decode_utf16_unit(0xD83D, &mut pending), None);
            assert_eq!(decode_utf16_unit(u16::from(b'a'), &mut pending), Some('a'));
            assert_eq!(pending, None);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::Key;
    use std::io;

    #[derive(Clone)]
    pub(super) struct RestoreState;

    impl RestoreState {
        pub(super) fn restore(&self) {}
    }

    pub(super) struct RawGuard;

    impl RawGuard {
        pub(super) fn enter() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "interactive terminal is not supported",
            ))
        }
        pub(super) fn restore_state(&self) -> RestoreState {
            RestoreState
        }
        pub(super) fn wait_for_resize(&mut self, _initial: (usize, usize)) -> io::Result<Key> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "interactive terminal is not supported",
            ))
        }
        pub(super) fn read_key(&mut self) -> io::Result<Key> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "interactive terminal is not supported",
            ))
        }
    }

    pub(super) fn size() -> (usize, usize) {
        (80, 24)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_text_is_padded_on_both_sides() {
        let frame = Frame {
            inner: 11,
            color: false,
        };
        assert_eq!(frame.centered("abc", Style::Normal), "    abc    ");
        assert_eq!(frame.centered("abcdef", Style::Normal), "  abcdef   ");
    }

    #[test]
    fn summary_values_wrap_without_truncation() {
        let frame = Frame {
            inner: 54,
            color: false,
        };
        let value = "a".repeat(100);
        let lines = frame.summary_line("Server Peer ID", &value);
        assert_eq!(lines.len(), 3);
        let characters: usize = lines.iter().map(|line| line.matches('a').count()).sum();
        assert_eq!(characters, 100);
    }

    #[test]
    fn maximum_summary_fits_the_minimum_terminal_height() {
        let frame = Frame {
            inner: 54,
            color: false,
        };
        let peer = frame.summary_line("Server Peer ID", &"p".repeat(52));
        let service = frame.summary_line("Service", &"s".repeat(64));
        let address = frame.summary_line("Address", &format!("{}.22", "a".repeat(124)));
        assert_eq!(peer.len(), 2);
        assert_eq!(service.len(), 2);
        assert_eq!(address.len(), 3);
        let characters = |lines: &[String], marker: char| -> usize {
            lines.iter().map(|line| line.matches(marker).count()).sum()
        };
        assert_eq!(characters(&peer, 'p'), 52);
        assert_eq!(peer[1].matches('p').count(), 52);
        assert_eq!(characters(&service, 's'), 64);
        assert_eq!(characters(&address, 'a'), 124);
        let body_lines = 1 + 1 + peer.len() + service.len() + address.len() + 1 + 1;
        assert_eq!(body_lines, 11);
    }
}
