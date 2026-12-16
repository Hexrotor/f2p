//! Cancellable password input for terminals and piped stdin.

use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use zeroize::{Zeroize, Zeroizing};

#[cfg(unix)]
use std::sync::atomic::AtomicI32;

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Requests cancellation of an active prompt. Set when the process receives a
/// shutdown signal or a console interrupt.
pub fn request_cancel() {
    CANCEL_REQUESTED.store(true, Ordering::Release);
}

fn cancel_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::Acquire)
}

pub enum PasswordInput {
    Value(String),
    Cancelled,
}

pub fn read_password(prompt: &str) -> io::Result<PasswordInput> {
    read_password_with_limit(prompt, f2p_config::MAX_PASSWORD_CHARS)
}

pub fn read_password_with_limit(prompt: &str, max_chars: usize) -> io::Result<PasswordInput> {
    let _suspended = crate::logging::suspend();
    if cancel_requested() {
        return Ok(PasswordInput::Cancelled);
    }
    let input = if io::stdin().is_terminal() {
        read_terminal_password(prompt, max_chars)?
    } else {
        read_piped_password(prompt, max_chars)?
    };
    match input {
        PasswordInput::Value(mut password) => {
            if password.chars().count() > max_chars {
                password.zeroize();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("password must be at most {max_chars} characters"),
                ));
            }
            if !password.chars().all(f2p_config::password_char_allowed) {
                password.zeroize();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "password may contain only printable ASCII characters",
                ));
            }
            Ok(PasswordInput::Value(password))
        }
        PasswordInput::Cancelled => Ok(PasswordInput::Cancelled),
    }
}

/// Reads one line from a pipe without blocking the async runtime or ignoring
/// shutdown requests. The read is bounded so an unterminated pipe cannot grow
/// memory without limit. A detached reader thread stays blocked on stdin if
/// the process is cancelled; the process exits once the main thread returns.
fn read_piped_password(prompt: &str, max_chars: usize) -> io::Result<PasswordInput> {
    print!("{prompt}");
    io::stdout().flush()?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> io::Result<PasswordInput> {
            let mut bytes = Zeroizing::new(Vec::with_capacity(max_chars + 3));
            let limit = (max_chars + 3) as u64;
            let mut stdin = io::stdin().lock();
            let read = (&mut stdin).take(limit).read_until(b'\n', &mut bytes)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "no password provided",
                ));
            }
            let end = if bytes.ends_with(b"\n") {
                let mut end = bytes.len() - 1;
                if end > 0 && bytes[end - 1] == b'\r' {
                    end -= 1;
                }
                end
            } else {
                bytes.len()
            };
            if end > max_chars {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("password must be at most {max_chars} characters"),
                ));
            }
            let password = std::str::from_utf8(&bytes[..end])
                .map(str::to_owned)
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "password is not valid UTF-8")
                })?;
            Ok(PasswordInput::Value(password))
        })();
        let _ = sender.send(result);
    });
    let result = loop {
        if cancel_requested() {
            break Ok(PasswordInput::Cancelled);
        }
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "no password provided",
                ));
            }
        }
    };
    let _ = writeln!(io::stdout());
    let _ = io::stdout().flush();
    result
}

#[cfg(unix)]
fn pop_utf8_char(bytes: &mut Vec<u8>) {
    while bytes.last().is_some_and(|byte| byte & 0xC0 == 0x80) {
        bytes.pop();
    }
    bytes.pop();
}

#[cfg(windows)]
fn pop_utf16_char(units: &mut Vec<u16>) {
    if let Some(unit) = units.pop()
        && (0xDC00..=0xDFFF).contains(&unit)
        && units
            .last()
            .is_some_and(|high| (0xD800..=0xDBFF).contains(high))
    {
        units.pop();
    }
}

#[cfg(unix)]
fn utf8_password(mut bytes: Zeroizing<Vec<u8>>) -> io::Result<PasswordInput> {
    match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(password) => Ok(PasswordInput::Value(password)),
        Err(error) => {
            let mut invalid = error.into_bytes();
            invalid.zeroize();
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "password is not valid UTF-8",
            ))
        }
    }
}

#[cfg(unix)]
fn read_terminal_password(prompt: &str, max_chars: usize) -> io::Result<PasswordInput> {
    use std::mem;

    extern "C" fn mark_cancel(signal: libc::c_int) {
        PENDING_SIGNAL.store(signal, Ordering::Release);
        CANCEL_REQUESTED.store(true, Ordering::Release);
    }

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

    print!("{prompt}");
    io::stdout().flush()?;

    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = mark_cancel as *const () as libc::sighandler_t;
    action.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
    }
    let signals = UnixSignalGuard::install(&action)?;

    let mut termios = TermiosGuard {
        fd,
        original,
        restored: false,
    };
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
        let error = io::Error::last_os_error();
        let _ = termios.restore();
        drop(signals);
        let signal = PENDING_SIGNAL.swap(0, Ordering::AcqRel);
        if signal != 0 {
            unsafe {
                libc::raise(signal);
            }
        }
        return Err(error);
    }

    let outcome: io::Result<PasswordInput> = (|| {
        let mut password = Zeroizing::new(Vec::new());
        let mut pending: Option<u8> = None;
        let mut overflow = false;
        loop {
            if cancel_requested() {
                return Ok(PasswordInput::Cancelled);
            }
            let byte = if let Some(byte) = pending.take() {
                byte
            } else {
                let mut pollfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let polled = unsafe { libc::poll(&mut pollfd, 1, 100) };
                if polled < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if polled == 0 {
                    continue;
                }
                let mut byte = 0u8;
                let read = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if read < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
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
                byte
            };
            match byte {
                b'\r' | b'\n' => {
                    if overflow {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("password must be at most {max_chars} characters"),
                        ));
                    }
                    return utf8_password(password);
                }
                0x03 => return Ok(PasswordInput::Cancelled),
                0x04 if password.is_empty() && !overflow => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected end of file",
                    ));
                }
                0x04 => {}
                0x7f | 0x08 => {
                    pop_utf8_char(&mut password);
                    if password.len() < max_chars {
                        overflow = false;
                    }
                }
                0x15 => {
                    password.clear();
                    overflow = false;
                }
                0x17 => {
                    while password.last().is_some_and(|b| b.is_ascii_whitespace()) {
                        pop_utf8_char(&mut password);
                    }
                    while !password.is_empty()
                        && !password.last().is_some_and(|b| b.is_ascii_whitespace())
                    {
                        pop_utf8_char(&mut password);
                    }
                    if password.len() < max_chars {
                        overflow = false;
                    }
                }
                0x1b => pending = skip_terminal_escape(fd),
                byte if byte < 0x20 => {}
                _ if password.len() >= max_chars => {
                    overflow = true;
                }
                byte => password.push(byte),
            }
        }
    })();

    let _ = termios.restore();
    drop(signals);
    let _ = writeln!(io::stdout());
    let _ = io::stdout().flush();
    let signal = PENDING_SIGNAL.swap(0, Ordering::AcqRel);
    if signal != 0 {
        unsafe {
            libc::raise(signal);
        }
    }
    outcome
}

#[cfg(unix)]
fn skip_terminal_escape(fd: libc::c_int) -> Option<u8> {
    let poll_input = |timeout: i32| -> bool {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let polled = unsafe { libc::poll(&mut pollfd, 1, timeout) };
            if polled < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return polled > 0;
        }
    };
    let read_byte = || -> Option<u8> {
        let mut byte = 0u8;
        let read = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        (read == 1).then_some(byte)
    };
    if !poll_input(20) {
        return None;
    }
    let first = read_byte()?;
    if first != b'[' && first != b'O' {
        return Some(first);
    }
    for _ in 0..8 {
        if !poll_input(20) {
            return None;
        }
        match read_byte() {
            Some(byte) if (0x40..=0x7e).contains(&byte) => return None,
            Some(_) => {}
            None => return None,
        }
    }
    None
}

#[cfg(unix)]
struct UnixSignalGuard {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
impl UnixSignalGuard {
    fn install(action: &libc::sigaction) -> io::Result<Self> {
        let mut previous = Vec::with_capacity(4);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(signal, action, &mut old) } != 0 {
                let error = io::Error::last_os_error();
                for (installed, old) in previous.into_iter().rev() {
                    unsafe {
                        libc::sigaction(installed, &old, std::ptr::null_mut());
                    }
                }
                return Err(error);
            }
            previous.push((signal, old));
        }
        Ok(Self { previous })
    }
}

#[cfg(unix)]
impl Drop for UnixSignalGuard {
    fn drop(&mut self) {
        for (signal, old) in self.previous.iter().rev() {
            unsafe {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(unix)]
struct TermiosGuard {
    fd: libc::c_int,
    original: libc::termios,
    restored: bool,
}

#[cfg(unix)]
impl TermiosGuard {
    fn restore(&mut self) -> io::Result<()> {
        if !self.restored {
            if unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.restored = true;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for TermiosGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(windows)]
fn read_terminal_password(prompt: &str, max_chars: usize) -> io::Result<PasswordInput> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS,
        ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE,
        ENABLE_WINDOW_INPUT, GetConsoleMode, GetNumberOfConsoleInputEvents, GetStdHandle,
        INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE, SetConsoleCtrlHandler,
        SetConsoleMode,
    };

    unsafe extern "system" fn mark_cancel(ctrl_type: u32) -> windows_sys::core::BOOL {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            CANCEL_REQUESTED.store(true, Ordering::Release);
            1
        } else {
            0
        }
    }

    struct ConsoleModeGuard {
        handle: HANDLE,
        mode: u32,
    }
    impl Drop for ConsoleModeGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.mode);
            }
        }
    }
    struct CtrlHandlerGuard;
    impl Drop for CtrlHandlerGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleCtrlHandler(Some(mark_cancel), 0);
            }
        }
    }

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle as usize == usize::MAX {
        return Err(io::Error::other("missing console input handle"));
    }
    let mut original_mode = 0u32;
    if unsafe { GetConsoleMode(handle, &mut original_mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    print!("{prompt}");
    io::stdout().flush()?;
    if unsafe { SetConsoleCtrlHandler(Some(mark_cancel), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _ctrl = CtrlHandlerGuard;
    let raw_mode = (original_mode
        & !(ENABLE_ECHO_INPUT
            | ENABLE_LINE_INPUT
            | ENABLE_PROCESSED_INPUT
            | ENABLE_MOUSE_INPUT
            | ENABLE_QUICK_EDIT_MODE))
        | ENABLE_WINDOW_INPUT
        | ENABLE_EXTENDED_FLAGS;
    if unsafe { SetConsoleMode(handle, raw_mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _console = ConsoleModeGuard {
        handle,
        mode: original_mode,
    };

    let outcome: io::Result<PasswordInput> = (|| {
        let mut units = Zeroizing::new(Vec::new());
        let mut overflow = false;
        loop {
            if cancel_requested() {
                return Ok(PasswordInput::Cancelled);
            }
            let mut events = 0u32;
            if unsafe { GetNumberOfConsoleInputEvents(handle, &mut events) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if events == 0 {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            let mut record = INPUT_RECORD::default();
            let mut read = 0u32;
            if unsafe { ReadConsoleInputW(handle, &mut record, 1, &mut read) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if read == 0 || u32::from(record.EventType) != KEY_EVENT {
                continue;
            }
            let key = unsafe { record.Event.KeyEvent };
            if key.bKeyDown == 0 {
                continue;
            }
            let character = unsafe { key.uChar.UnicodeChar };
            if character == 0 {
                continue;
            }
            for _ in 0..key.wRepeatCount.max(1) {
                match character {
                    0x0D | 0x0A => {
                        if overflow {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("password must be at most {max_chars} characters"),
                            ));
                        }
                        let password = String::from_utf16(units.as_slice()).map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "password is not valid UTF-16",
                            )
                        })?;
                        return Ok(PasswordInput::Value(password));
                    }
                    0x03 => return Ok(PasswordInput::Cancelled),
                    0x04 if units.is_empty() && !overflow => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected end of file",
                        ));
                    }
                    0x04 => {}
                    0x08 | 0x7F => {
                        pop_utf16_char(&mut units);
                        if units.len() < max_chars {
                            overflow = false;
                        }
                    }
                    0x15 => {
                        units.clear();
                        overflow = false;
                    }
                    0x17 => {
                        while units.last().is_some_and(|unit| {
                            char::from_u32(u32::from(*unit)).is_some_and(char::is_whitespace)
                        }) {
                            pop_utf16_char(&mut units);
                        }
                        while let Some(unit) = units.last().copied() {
                            if char::from_u32(u32::from(unit)).is_some_and(char::is_whitespace) {
                                break;
                            }
                            pop_utf16_char(&mut units);
                        }
                        if units.len() < max_chars {
                            overflow = false;
                        }
                    }
                    character if character >= 0x20 => {
                        if units.len() >= max_chars {
                            overflow = true;
                        } else {
                            units.push(character);
                        }
                    }
                    _ => {}
                }
            }
        }
    })();

    let _ = writeln!(io::stdout());
    let _ = io::stdout().flush();
    outcome
}

#[cfg(not(any(unix, windows)))]
fn read_terminal_password(_prompt: &str, _max_chars: usize) -> io::Result<PasswordInput> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "interactive password input is not supported on this platform",
    ))
}
