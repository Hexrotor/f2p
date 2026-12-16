//! Full-screen interactive configuration wizard.
//!
//! The wizard collects the role, authentication settings, optional client
//! connection details and an optional first service, then returns a draft for
//! the caller to save. Non-terminal environments fall back to the line-based
//! flow in main.rs.

use std::{
    env,
    io::{self, IsTerminal},
};

use anyhow::{Result, bail};
use f2p_config::{
    MAX_HOST_PORT_CHARS, MAX_PASSWORD_CHARS, MAX_SERVICE_NAME_CHARS, MIN_PASSWORD_CHARS,
    hash_password, host_port_error, service_name_char_allowed, service_name_error,
};
use rand::RngExt;
use zeroize::{Zeroize, Zeroizing};

use crate::terminal::{Frame, Key, Style, Terminal, justify, wizard_size_supported};

const MAX_SERVER_ID_CHARS: usize = 128;
pub(crate) const MAX_SERVICE_PASSWORD_CHARS: usize = 128;
const PASSWORD_LABEL_WIDTH: usize = 17;
const SERVER_ID_LABEL_WIDTH: usize = 19;
const SERVICE_LABEL_WIDTH: usize = 19;
const FIELD_OVERHEAD: usize = 8;
const PASSWORD_FIELD_WIDTH: usize = 20;
const SERVER_ID_FIELD_WIDTH: usize = 27;
const SERVICE_FIELD_WIDTH: usize = 26;

/// First service collected by the wizard. `address` is the server target or
/// the client listen address depending on the role.
#[derive(Clone)]
pub struct ServiceDraft {
    pub name: String,
    pub address: String,
    pub protocols: Vec<String>,
    pub password: Option<Zeroizing<String>>,
}

/// Result of the interactive setup. Password plaintext is hashed before it
/// leaves the password screen; `service` is `None` for "Skip", which keeps
/// the generated disabled example services.
pub struct SetupDraft {
    pub is_server: bool,
    pub password_hash: Option<String>,
    pub generated_password: Option<Zeroizing<String>>,
    pub server_id: Option<String>,
    pub client_password: Option<Zeroizing<String>>,
    pub service: Option<ServiceDraft>,
}

/// Runs the full-screen wizard when both standard streams are terminals and
/// the terminal is not `TERM=dumb`. Returns `Ok(None)` when the caller should
/// use the line-based fallback instead; terminal initialization failures are
/// converted to that fallback rather than aborting configuration.
pub fn try_run(node_peer_id: &str) -> Result<Option<SetupDraft>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(None);
    }
    if env::var("TERM").is_ok_and(|value| value.eq_ignore_ascii_case("dumb")) {
        return Ok(None);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = node_peer_id;
        return Ok(None);
    }
    #[cfg(any(unix, windows))]
    {
        if !wizard_size_supported() {
            return Ok(None);
        }
        let terminal = match Terminal::enter() {
            Ok(terminal) => terminal,
            Err(_) => return Ok(None),
        };
        let wizard = Wizard::new();
        wizard.run(terminal, node_peer_id).map(Some)
    }
}

/// Wizard pages. Role advances to AuthMode for servers and ServerId for
/// clients; AuthMode optionally goes through Password; both paths converge on
/// Service and then Summary. Esc cancels from Role and goes back one page from
/// every other page; Service offers Skip as an explicit button.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Role,
    AuthMode,
    Password,
    ServerId,
    Service,
    Summary,
}

/// Linear focus order inside the service form. Protocol checkboxes share one
/// focus entry; Left/Right selects TCP or UDP and Space toggles it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServiceFocus {
    Name,
    Address,
    Password,
    Protocols,
    Next,
    Skip,
}

impl ServiceFocus {
    fn index(self) -> usize {
        match self {
            ServiceFocus::Name => 0,
            ServiceFocus::Address => 1,
            ServiceFocus::Password => 2,
            ServiceFocus::Protocols => 3,
            ServiceFocus::Next => 4,
            ServiceFocus::Skip => 5,
        }
    }

    fn from_index(index: usize) -> Self {
        match index % 6 {
            0 => ServiceFocus::Name,
            1 => ServiceFocus::Address,
            2 => ServiceFocus::Password,
            3 => ServiceFocus::Protocols,
            4 => ServiceFocus::Next,
            _ => ServiceFocus::Skip,
        }
    }
}

fn char_to_byte(value: &str, char_index: usize) -> usize {
    value
        .char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(value.len())
}

fn text_insert(value: &mut String, cursor: &mut usize, character: char) {
    let byte = char_to_byte(value, *cursor);
    value.insert(byte, character);
    *cursor += 1;
}

fn text_backspace(value: &mut String, cursor: &mut usize) -> bool {
    if *cursor == 0 {
        return false;
    }
    *cursor -= 1;
    let byte = char_to_byte(value, *cursor);
    value.remove(byte);
    true
}

fn text_delete(value: &mut String, cursor: usize) -> bool {
    if cursor >= value.chars().count() {
        return false;
    }
    let byte = char_to_byte(value, cursor);
    value.remove(byte);
    true
}

fn text_left(cursor: &mut usize) {
    *cursor = cursor.saturating_sub(1);
}

fn text_right(value: &str, cursor: &mut usize) {
    if *cursor < value.chars().count() {
        *cursor += 1;
    }
}

fn text_home(cursor: &mut usize) {
    *cursor = 0;
}

fn text_end(value: &str, cursor: &mut usize) {
    *cursor = value.chars().count();
}

/// Single-line editable text with a character-indexed cursor. The buffer is
/// zeroized on clear/drop so password fields do not leave plaintext behind.
struct TextInput {
    value: Zeroizing<String>,
    cursor: usize,
}

impl TextInput {
    fn new(value: impl Into<String>) -> Self {
        let value = Zeroizing::new(value.into());
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    fn text(&self) -> &str {
        self.value.as_str()
    }

    fn chars(&self) -> usize {
        self.value.chars().count()
    }

    fn insert(&mut self, character: char) {
        text_insert(&mut self.value, &mut self.cursor, character);
    }

    fn backspace(&mut self) {
        text_backspace(&mut self.value, &mut self.cursor);
    }

    fn delete(&mut self) {
        text_delete(&mut self.value, self.cursor);
    }

    fn left(&mut self) {
        text_left(&mut self.cursor);
    }

    fn right(&mut self) {
        text_right(&self.value, &mut self.cursor);
    }

    fn home(&mut self) {
        text_home(&mut self.cursor);
    }

    fn end(&mut self) {
        text_end(&self.value, &mut self.cursor);
    }

    fn clear(&mut self) {
        self.value.zeroize();
        self.cursor = 0;
    }
}

/// Plaintext password entry stays zeroized in memory and is cleared once
/// hashed. `focus` 0 is the password field, 1 the confirmation field.
struct PasswordState {
    password: TextInput,
    confirm: TextInput,
    focus: usize,
    error: Option<String>,
    notice: Option<String>,
}

impl PasswordState {
    fn new() -> Self {
        Self {
            password: TextInput::new(""),
            confirm: TextInput::new(""),
            focus: 0,
            error: None,
            notice: None,
        }
    }

    fn active(&self) -> &TextInput {
        if self.focus == 0 {
            &self.password
        } else {
            &self.confirm
        }
    }

    fn active_mut(&mut self) -> &mut TextInput {
        if self.focus == 0 {
            &mut self.password
        } else {
            &mut self.confirm
        }
    }

    fn clear(&mut self) {
        self.password.clear();
        self.confirm.clear();
        self.focus = 0;
        self.error = None;
        self.notice = None;
    }
}

fn address_char_allowed(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ':' | '[' | ']')
}

/// Editable state for the service form. `initialized` records whether the
/// role-specific address default has been filled at least once.
struct ServiceState {
    name: TextInput,
    address: TextInput,
    password: TextInput,
    tcp: bool,
    udp: bool,
    focus: ServiceFocus,
    protocol_cursor: usize,
    error: Option<String>,
    notice: Option<String>,
    initialized: bool,
}

impl ServiceState {
    fn new(is_server: bool) -> Self {
        Self {
            name: TextInput::new(""),
            address: TextInput::new(if is_server {
                "127.0.0.1:22"
            } else {
                "127.0.0.1:2222"
            }),
            password: TextInput::new(""),
            tcp: true,
            udp: false,
            focus: ServiceFocus::Name,
            protocol_cursor: 0,
            error: None,
            notice: None,
            initialized: true,
        }
    }
}

struct Wizard {
    is_server: bool,
    role_cursor: usize,
    auth_cursor: usize,
    password_hash: Option<String>,
    generated_password: Option<Zeroizing<String>>,
    password: PasswordState,
    server_id: TextInput,
    server_id_error: Option<String>,
    server_id_notice: Option<String>,
    client_password: TextInput,
    client_password_error: Option<String>,
    client_password_notice: Option<String>,
    connection_focus: usize,
    service: ServiceState,
    service_result: Option<ServiceDraft>,
    screen: Screen,
}

impl Wizard {
    fn new() -> Self {
        Self {
            is_server: true,
            role_cursor: 0,
            auth_cursor: 0,
            password_hash: None,
            generated_password: None,
            password: PasswordState::new(),
            server_id: TextInput::new(""),
            server_id_error: None,
            server_id_notice: None,
            client_password: TextInput::new(""),
            client_password_error: None,
            client_password_notice: None,
            connection_focus: 0,
            service: ServiceState {
                name: TextInput::new(""),
                address: TextInput::new(""),
                password: TextInput::new(""),
                tcp: true,
                udp: false,
                focus: ServiceFocus::Name,
                protocol_cursor: 0,
                error: None,
                notice: None,
                initialized: false,
            },
            service_result: None,
            screen: Screen::Role,
        }
    }

    fn title(&self) -> &'static str {
        match self.screen {
            Screen::Role => "Role",
            Screen::AuthMode => "Authentication",
            Screen::Password => "Connection password",
            Screen::ServerId => "Connection",
            Screen::Service => "Service",
            Screen::Summary => "Summary",
        }
    }

    fn footer(&self) -> &'static str {
        match self.screen {
            Screen::Role => "Up/Down: select   Enter: confirm   Esc: cancel",
            Screen::AuthMode => "Up/Down: select   Enter: confirm   Esc: back",
            Screen::Password | Screen::Service => "Tab: field   Enter: next/toggle   Esc: back",
            Screen::ServerId => "Tab: field   Enter: continue   Esc: back",
            Screen::Summary => "Enter: save and exit   Esc: back",
        }
    }

    fn preferred_inner(&self, node_peer_id: &str) -> usize {
        match self.screen {
            Screen::Role => 49,
            Screen::AuthMode => 47,
            Screen::Password => FIELD_OVERHEAD + PASSWORD_LABEL_WIDTH + PASSWORD_FIELD_WIDTH,
            Screen::ServerId => FIELD_OVERHEAD + SERVER_ID_LABEL_WIDTH + SERVER_ID_FIELD_WIDTH,
            Screen::Service => FIELD_OVERHEAD + SERVICE_LABEL_WIDTH + SERVICE_FIELD_WIDTH,
            Screen::Summary => self.summary_inner(node_peer_id),
        }
    }

    fn summary_inner(&self, node_peer_id: &str) -> usize {
        let line = |value: &str| 14 + 2 + value.chars().count();
        let mut width = line(if self.is_server { "Server" } else { "Client" });
        if self.is_server {
            let password = match (&self.generated_password, self.password_hash.is_some()) {
                (Some(password), _) => format!("Generated: {}", password.as_str()),
                (None, true) => "Set".to_string(),
                (None, false) => "None".to_string(),
            };
            width = width.max(line(&password));
            width = width.max(line(node_peer_id));
        } else {
            width = width.max(line(self.server_id.text()));
            let password = if self.client_password.text().is_empty() {
                "None"
            } else {
                "Set"
            };
            width = width.max(line(password));
        }
        match &self.service_result {
            Some(service) => {
                width = width.max(line(&service.name));
                width = width.max(line(&service.address));
                width = width.max(line(&service.protocols.join(", ")));
                let state = if service.password.is_some() {
                    "Enabled (password set)"
                } else {
                    "Enabled"
                };
                width = width.max(line(state));
            }
            None => width = width.max(line("Not configured")),
        }
        width
    }

    fn init_service(&mut self) {
        if !self.service.initialized {
            self.service.address = TextInput::new(if self.is_server {
                "127.0.0.1:22"
            } else {
                "127.0.0.1:2222"
            });
            self.service.initialized = true;
        }
        self.service.focus = ServiceFocus::Name;
        self.service.error = None;
        self.service.notice = None;
    }

    fn build(&self, frame: &Frame, node_peer_id: &str) -> Vec<String> {
        match self.screen {
            Screen::Role => self.build_role(frame),
            Screen::AuthMode => self.build_auth(frame),
            Screen::Password => self.build_password(frame),
            Screen::ServerId => self.build_server_id(frame),
            Screen::Service => self.build_service(frame),
            Screen::Summary => self.build_summary(frame, node_peer_id),
        }
    }

    fn build_role(&self, frame: &Frame) -> Vec<String> {
        let mut body = vec![
            frame.centered("Choose this machine's role", Style::Bold),
            frame.blank(),
        ];
        let options = [
            ("Server", "Shares services with clients"),
            ("Client", "Uses services from a server"),
        ];
        let width = options
            .iter()
            .map(|(name, _)| name.chars().count())
            .max()
            .unwrap_or(0);
        for (index, (name, _)) in options.iter().enumerate() {
            let selected = index == self.role_cursor;
            let text = format!("{} {:<width$}", if selected { ">" } else { " " }, name);
            body.push(frame.centered(
                &text,
                if selected {
                    Style::Selected
                } else {
                    Style::Normal
                },
            ));
        }
        body.push(frame.blank());
        let description = options.get(self.role_cursor).map_or("", |option| option.1);
        body.push(frame.centered(description, Style::Dim));
        body
    }

    fn auth_options(&self) -> Vec<(&'static str, &'static str)> {
        let mut options = Vec::with_capacity(4);
        if self.password_hash.is_some() {
            options.push(("Keep password", "Keep the current password"));
        }
        options.push(("Set a password", "Require clients to authenticate"));
        options.push(("Generate random", "Create a random password"));
        options.push(("No password", "Anyone with the Peer ID can connect"));
        options
    }

    fn build_auth(&self, frame: &Frame) -> Vec<String> {
        let mut body = vec![
            frame.centered("Server authentication", Style::Bold),
            frame.blank(),
        ];
        let options = self.auth_options();
        let width = options
            .iter()
            .map(|(name, _)| name.chars().count())
            .max()
            .unwrap_or(0);
        for (index, (name, _)) in options.iter().enumerate() {
            let selected = index == self.auth_cursor;
            let text = format!("{} {:<width$}", if selected { ">" } else { " " }, name);
            body.push(frame.centered(
                &text,
                if selected {
                    Style::Selected
                } else {
                    Style::Normal
                },
            ));
        }
        body.push(frame.blank());
        let description = options.get(self.auth_cursor).map_or("", |option| option.1);
        body.push(frame.centered(description, Style::Dim));
        body
    }

    fn build_password(&self, frame: &Frame) -> Vec<String> {
        let label_width = PASSWORD_LABEL_WIDTH;
        let password_display = "*".repeat(self.password.password.chars());
        let confirm_display = "*".repeat(self.password.confirm.chars());
        let hint = if self.password.focus == 0 {
            format!("{MIN_PASSWORD_CHARS} to {MAX_PASSWORD_CHARS} characters")
        } else {
            String::new()
        };
        let mut body = vec![
            frame.field_row(
                "Password*",
                label_width,
                &password_display,
                "",
                (self.password.focus == 0).then_some(self.password.password.cursor),
            ),
            frame.field_row(
                "Confirm password*",
                label_width,
                &confirm_display,
                "",
                (self.password.focus == 1).then_some(self.password.confirm.cursor),
            ),
            frame.blank(),
        ];
        body.extend(
            frame.message_lines(
                self.password
                    .error
                    .as_deref()
                    .or(self.password.notice.as_deref()),
                &hint,
            ),
        );
        body
    }

    fn build_server_id(&self, frame: &Frame) -> Vec<String> {
        let label_width = SERVER_ID_LABEL_WIDTH;
        let password_display = "*".repeat(self.client_password.chars());
        let server_focused = self.connection_focus == 0;
        let mut body = vec![
            frame.segs(&[(
                Style::Dim,
                "Paste the full Peer ID printed by the server.".to_string(),
            )]),
            frame.blank(),
            frame.field_row(
                "Server Peer ID*",
                label_width,
                self.server_id.text(),
                "12D3KooW...",
                server_focused.then_some(self.server_id.cursor),
            ),
            frame.field_row(
                "Password (optional)",
                label_width,
                &password_display,
                "",
                (!server_focused).then_some(self.client_password.cursor),
            ),
            frame.blank(),
        ];
        let (message, hint) = if server_focused {
            (
                self.server_id_error
                    .as_deref()
                    .or(self.server_id_notice.as_deref()),
                "Peer IDs are case-sensitive.",
            )
        } else {
            (
                self.client_password_error
                    .as_deref()
                    .or(self.client_password_notice.as_deref()),
                "Optional; leave empty to be prompted when connecting.",
            )
        };
        body.extend(frame.message_lines(message, hint));
        body
    }

    fn service_hint(&self) -> &'static str {
        match self.service.focus {
            ServiceFocus::Name => "Starts with A-Z/a-z; only A-Z a-z 0-9 . _ -",
            ServiceFocus::Address => {
                if self.is_server {
                    "IPv4, [IPv6] or hostname; e.g. 127.0.0.1:22"
                } else {
                    "IPv4, [IPv6] or hostname; e.g. 127.0.0.1:2222"
                }
            }
            ServiceFocus::Password => "Optional; leave empty for no extra password",
            ServiceFocus::Protocols => "Space toggles; Left/Right selects",
            ServiceFocus::Next => "Use this service",
            ServiceFocus::Skip => "Continue without a service",
        }
    }

    fn build_service(&self, frame: &Frame) -> Vec<String> {
        let label_width = SERVICE_LABEL_WIDTH;
        let address_label = if self.is_server {
            "Target address*"
        } else {
            "Local address*"
        };
        let password_display = "*".repeat(self.service.password.chars());
        let mut body = vec![
            frame.field_row(
                "Service name*",
                label_width,
                self.service.name.text(),
                "e.g. ssh",
                (self.service.focus == ServiceFocus::Name).then_some(self.service.name.cursor),
            ),
            frame.field_row(
                address_label,
                label_width,
                self.service.address.text(),
                "",
                (self.service.focus == ServiceFocus::Address)
                    .then_some(self.service.address.cursor),
            ),
            frame.field_row(
                "Password (optional)",
                label_width,
                &password_display,
                "",
                (self.service.focus == ServiceFocus::Password)
                    .then_some(self.service.password.cursor),
            ),
        ];
        let protocol_focused = self.service.focus == ServiceFocus::Protocols;
        let tcp_style = if protocol_focused && self.service.protocol_cursor == 0 {
            Style::Selected
        } else {
            Style::Normal
        };
        let udp_style = if protocol_focused && self.service.protocol_cursor == 1 {
            Style::Selected
        } else {
            Style::Normal
        };
        body.push(frame.segs(&[
            (
                if protocol_focused {
                    Style::Bold
                } else {
                    Style::Normal
                },
                format!(
                    "{}{}",
                    if protocol_focused { "> " } else { "  " },
                    justify("Protocols*", label_width)
                ),
            ),
            (Style::Normal, "  ".to_string()),
            (
                tcp_style,
                format!("[{}] TCP", if self.service.tcp { "x" } else { " " }),
            ),
            (Style::Normal, "   ".to_string()),
            (
                udp_style,
                format!("[{}] UDP", if self.service.udp { "x" } else { " " }),
            ),
        ]));
        body.push(frame.blank());
        body.extend(
            frame.message_lines(
                self.service
                    .error
                    .as_deref()
                    .or(self.service.notice.as_deref()),
                self.service_hint(),
            ),
        );
        let next_style = if self.service.focus == ServiceFocus::Next {
            Style::Selected
        } else {
            Style::Bold
        };
        let skip_style = if self.service.focus == ServiceFocus::Skip {
            Style::Selected
        } else {
            Style::Bold
        };
        body.push(frame.right_segs(&[
            (next_style, "[ Next ]".to_string()),
            (Style::Normal, "   ".to_string()),
            (skip_style, "[ Skip ]".to_string()),
        ]));
        body
    }

    fn build_summary(&self, frame: &Frame, node_peer_id: &str) -> Vec<String> {
        let mut body = Vec::new();
        body.extend(frame.summary_line("Role", if self.is_server { "Server" } else { "Client" }));
        if self.is_server {
            let password = match (&self.generated_password, self.password_hash.is_some()) {
                (Some(password), _) => format!("Generated: {}", password.as_str()),
                (None, true) => "Set".to_string(),
                (None, false) => "None".to_string(),
            };
            body.extend(frame.summary_line("Password", &password));
            body.extend(frame.summary_line("Server Peer ID", node_peer_id));
        } else {
            body.extend(frame.summary_line("Server Peer ID", self.server_id.text()));
            let password = if self.client_password.text().is_empty() {
                "None"
            } else {
                "Set"
            };
            body.extend(frame.summary_line("Password", password));
        }
        match &self.service_result {
            Some(service) => {
                body.extend(frame.summary_line("Service", &service.name));
                body.extend(frame.summary_line("Address", &service.address));
                body.extend(frame.summary_line("Protocols", &service.protocols.join(", ")));
                let state = if service.password.is_some() {
                    "Enabled (password set)"
                } else {
                    "Enabled"
                };
                body.extend(frame.summary_line("State", state));
            }
            None => {
                body.extend(frame.summary_line("Service", "Not configured"));
            }
        }
        body
    }

    fn handle(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match self.screen {
            Screen::Role => self.handle_role(key),
            Screen::AuthMode => self.handle_auth(key),
            Screen::Password => self.handle_password(key),
            Screen::ServerId => self.handle_server_id(key),
            Screen::Service => self.handle_service(key),
            Screen::Summary => self.handle_summary(key),
        }
    }

    fn handle_role(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match key {
            Key::Up | Key::ShiftTab | Key::Left => {
                self.role_cursor = if self.role_cursor == 0 { 1 } else { 0 };
            }
            Key::Down | Key::Tab | Key::Right => {
                self.role_cursor = (self.role_cursor + 1) % 2;
            }
            Key::Enter => {
                let next_is_server = self.role_cursor == 0;
                if self.is_server != next_is_server {
                    self.is_server = next_is_server;
                    self.password_hash = None;
                    self.generated_password = None;
                    self.password.clear();
                    self.auth_cursor = 0;
                    self.server_id.clear();
                    self.server_id_error = None;
                    self.server_id_notice = None;
                    self.client_password.clear();
                    self.client_password_error = None;
                    self.client_password_notice = None;
                    self.connection_focus = 0;
                    self.service = ServiceState::new(next_is_server);
                    self.service_result = None;
                }
                if self.is_server {
                    self.auth_cursor = 0;
                    self.screen = Screen::AuthMode;
                } else {
                    self.server_id_error = None;
                    self.server_id_notice = None;
                    self.screen = Screen::ServerId;
                }
            }
            Key::Escape | Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn handle_auth(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        let count = self.auth_options().len();
        match key {
            Key::Up | Key::ShiftTab | Key::Left => {
                self.auth_cursor = (self.auth_cursor + count - 1) % count;
            }
            Key::Down | Key::Tab | Key::Right => {
                self.auth_cursor = (self.auth_cursor + 1) % count;
            }
            Key::Enter => match self.auth_options()[self.auth_cursor].0 {
                "Keep password" => {
                    self.init_service();
                    self.screen = Screen::Service;
                }
                "Set a password" => {
                    self.password.clear();
                    self.screen = Screen::Password;
                }
                "Generate random" => {
                    let password = generate_random_password();
                    let hash = hash_password(&password)?;
                    self.password_hash = Some(hash);
                    self.generated_password = Some(Zeroizing::new(password));
                    self.password.clear();
                    self.init_service();
                    self.screen = Screen::Service;
                }
                _ => {
                    self.password_hash = None;
                    self.generated_password = None;
                    self.password.clear();
                    self.init_service();
                    self.screen = Screen::Service;
                }
            },
            Key::Escape => self.screen = Screen::Role,
            Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn handle_password(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match key {
            Key::Tab | Key::Down | Key::Up | Key::ShiftTab => {
                self.password.focus = if self.password.focus == 0 { 1 } else { 0 };
                self.password.error = None;
                self.password.notice = None;
            }
            Key::Left => self.password.active_mut().left(),
            Key::Right => self.password.active_mut().right(),
            Key::Home => self.password.active_mut().home(),
            Key::End => self.password.active_mut().end(),
            Key::Delete => {
                self.password.active_mut().delete();
                self.password.error = None;
                self.password.notice = None;
            }
            Key::Char(character) if !character.is_control() => {
                if !f2p_config::password_char_allowed(character) {
                    self.password.error = None;
                    self.password.notice = Some(
                        "Character ignored: only A-Z, a-z, 0-9, space and symbols are allowed."
                            .to_string(),
                    );
                } else {
                    let too_long = self.password.active().chars() + 1 > MAX_PASSWORD_CHARS;
                    if too_long {
                        self.password.error = None;
                        self.password.notice = Some(format!(
                            "Character ignored: password is limited to {MAX_PASSWORD_CHARS} characters."
                        ));
                    } else {
                        self.password.active_mut().insert(character);
                        self.password.error = None;
                    }
                }
            }
            Key::Backspace => {
                self.password.active_mut().backspace();
                self.password.error = None;
                self.password.notice = None;
            }
            Key::ClearLine => {
                self.password.active_mut().clear();
                self.password.error = None;
                self.password.notice = None;
            }
            Key::Enter => {
                self.password.notice = None;
                if self.password.focus == 0 {
                    if self.password.password.text().is_empty() {
                        self.password.error = Some("Password cannot be empty.".to_string());
                    } else if self.password.password.chars() < MIN_PASSWORD_CHARS {
                        self.password.error = Some(format!(
                            "Password must be at least {MIN_PASSWORD_CHARS} characters."
                        ));
                    } else {
                        self.password.focus = 1;
                        self.password.error = None;
                    }
                } else if self.password.password.text().is_empty() {
                    self.password.focus = 0;
                    self.password.error = Some("Password cannot be empty.".to_string());
                } else if self.password.password.text() != self.password.confirm.text() {
                    self.password.focus = 1;
                    self.password.error = Some("Passwords do not match.".to_string());
                } else {
                    match hash_password(self.password.password.text()) {
                        Ok(hash) => {
                            self.password_hash = Some(hash);
                            self.generated_password = None;
                            self.password.clear();
                            self.init_service();
                            self.screen = Screen::Service;
                        }
                        Err(error) => {
                            self.password.error = Some(error.to_string());
                        }
                    }
                }
            }
            Key::Escape => {
                self.password.clear();
                self.screen = Screen::AuthMode;
            }
            Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn toggle_connection_focus(&mut self) {
        self.connection_focus = if self.connection_focus == 0 { 1 } else { 0 };
        self.server_id_error = None;
        self.server_id_notice = None;
        self.client_password_error = None;
        self.client_password_notice = None;
    }

    fn handle_server_id(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match key {
            Key::Tab | Key::Up | Key::Down | Key::ShiftTab => self.toggle_connection_focus(),
            Key::Left => {
                if self.connection_focus == 0 {
                    self.server_id.left();
                } else {
                    self.client_password.left();
                }
            }
            Key::Right => {
                if self.connection_focus == 0 {
                    self.server_id.right();
                } else {
                    self.client_password.right();
                }
            }
            Key::Home => {
                if self.connection_focus == 0 {
                    self.server_id.home();
                } else {
                    self.client_password.home();
                }
            }
            Key::End => {
                if self.connection_focus == 0 {
                    self.server_id.end();
                } else {
                    self.client_password.end();
                }
            }
            Key::Delete => {
                if self.connection_focus == 0 {
                    self.server_id.delete();
                    self.server_id_error = None;
                    self.server_id_notice = None;
                } else {
                    self.client_password.delete();
                    self.client_password_error = None;
                    self.client_password_notice = None;
                }
            }
            Key::Char(character) if character.is_control() => {}
            Key::Char(character) if self.connection_focus == 0 => {
                if character.is_ascii_alphanumeric() {
                    if self.server_id.chars() < MAX_SERVER_ID_CHARS {
                        self.server_id.insert(character);
                        self.server_id_error = None;
                    } else {
                        self.server_id_error = None;
                        self.server_id_notice = Some(format!(
                            "Character ignored: Peer ID is limited to {MAX_SERVER_ID_CHARS} characters."
                        ));
                    }
                } else {
                    self.server_id_error = None;
                    self.server_id_notice = Some(
                        "Character ignored: Peer ID may contain only A-Z, a-z and 0-9.".to_string(),
                    );
                }
            }
            Key::Char(character) => {
                if !f2p_config::password_char_allowed(character) {
                    self.client_password_error = None;
                    self.client_password_notice = Some(
                        "Character ignored: only A-Z, a-z, 0-9, space and symbols are allowed."
                            .to_string(),
                    );
                } else if self.client_password.chars() >= MAX_PASSWORD_CHARS {
                    self.client_password_error = None;
                    self.client_password_notice = Some(format!(
                        "Character ignored: password is limited to {MAX_PASSWORD_CHARS} characters."
                    ));
                } else {
                    self.client_password.insert(character);
                    self.client_password_error = None;
                    self.client_password_notice = None;
                }
            }
            Key::Backspace => {
                if self.connection_focus == 0 {
                    self.server_id.backspace();
                    self.server_id_error = None;
                    self.server_id_notice = None;
                } else {
                    self.client_password.backspace();
                    self.client_password_error = None;
                    self.client_password_notice = None;
                }
            }
            Key::ClearLine => {
                if self.connection_focus == 0 {
                    self.server_id.clear();
                    self.server_id_error = None;
                    self.server_id_notice = None;
                } else {
                    self.client_password.clear();
                    self.client_password_error = None;
                    self.client_password_notice = None;
                }
            }
            Key::Enter => {
                self.server_id_notice = None;
                self.client_password_notice = None;
                let value = self.server_id.text().trim().to_string();
                let mut valid = true;
                if value.is_empty() {
                    self.server_id_error = Some("Server Peer ID is required.".to_string());
                    valid = false;
                } else if value.len() < 10 {
                    self.server_id_error = Some("Peer ID is too short.".to_string());
                    valid = false;
                } else if value.parse::<f2p_net::PeerId>().is_err() {
                    self.server_id_error = Some("That is not a valid Peer ID.".to_string());
                    valid = false;
                } else {
                    self.server_id_error = None;
                }
                if !valid {
                    self.connection_focus = 0;
                    return Ok(None);
                }
                self.client_password_error = None;
                self.server_id = TextInput::new(value);
                self.init_service();
                self.screen = Screen::Service;
            }
            Key::Escape => {
                self.server_id_error = None;
                self.server_id_notice = None;
                self.client_password_error = None;
                self.client_password_notice = None;
                self.screen = Screen::Role;
            }
            Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn move_service_focus(&mut self, delta: i32) {
        let next = (self.service.focus.index() as i32 + delta).rem_euclid(6) as usize;
        self.service.focus = ServiceFocus::from_index(next);
        self.service.error = None;
        self.service.notice = None;
    }

    fn refresh_name_error(&mut self) {
        self.service.error = if self.service.name.text().is_empty() {
            None
        } else {
            service_name_error(self.service.name.text()).map(capitalize)
        };
    }

    fn handle_service(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match key {
            Key::Up | Key::ShiftTab => self.move_service_focus(-1),
            Key::Down | Key::Tab => self.move_service_focus(1),
            Key::Left => match self.service.focus {
                ServiceFocus::Name => self.service.name.left(),
                ServiceFocus::Address => self.service.address.left(),
                ServiceFocus::Password => self.service.password.left(),
                ServiceFocus::Protocols => {
                    self.service.protocol_cursor = 0;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Next => {
                    self.service.focus = ServiceFocus::Skip;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Skip => {
                    self.service.focus = ServiceFocus::Next;
                    self.service.error = None;
                    self.service.notice = None;
                }
            },
            Key::Right => match self.service.focus {
                ServiceFocus::Name => self.service.name.right(),
                ServiceFocus::Address => self.service.address.right(),
                ServiceFocus::Password => self.service.password.right(),
                ServiceFocus::Protocols => {
                    self.service.protocol_cursor = 1;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Next => {
                    self.service.focus = ServiceFocus::Skip;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Skip => {
                    self.service.focus = ServiceFocus::Next;
                    self.service.error = None;
                    self.service.notice = None;
                }
            },
            Key::Home => match self.service.focus {
                ServiceFocus::Name => self.service.name.home(),
                ServiceFocus::Address => self.service.address.home(),
                ServiceFocus::Password => self.service.password.home(),
                ServiceFocus::Protocols => {
                    self.service.protocol_cursor = 0;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Next | ServiceFocus::Skip => {
                    self.service.focus = ServiceFocus::Next;
                    self.service.error = None;
                    self.service.notice = None;
                }
            },
            Key::End => match self.service.focus {
                ServiceFocus::Name => self.service.name.end(),
                ServiceFocus::Address => self.service.address.end(),
                ServiceFocus::Password => self.service.password.end(),
                ServiceFocus::Protocols => {
                    self.service.protocol_cursor = 1;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Next | ServiceFocus::Skip => {
                    self.service.focus = ServiceFocus::Skip;
                    self.service.error = None;
                    self.service.notice = None;
                }
            },
            Key::Delete => match self.service.focus {
                ServiceFocus::Name => {
                    self.service.name.delete();
                    self.service.notice = None;
                    self.service_result = None;
                    self.refresh_name_error();
                }
                ServiceFocus::Address => {
                    self.service.address.delete();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                ServiceFocus::Password => {
                    self.service.password.delete();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                _ => {}
            },
            Key::Char(' ') if self.service.focus == ServiceFocus::Protocols => {
                if self.service.protocol_cursor == 0 {
                    self.service.tcp = !self.service.tcp;
                } else {
                    self.service.udp = !self.service.udp;
                }
                self.service.error = None;
                self.service.notice = None;
                self.service_result = None;
            }
            Key::Char(character) => match self.service.focus {
                ServiceFocus::Name => {
                    if !service_name_char_allowed(character) {
                        self.service.error = None;
                        self.service.notice = Some(
                            "Character ignored: only A-Z, a-z, 0-9, '.', '_' and '-' are allowed."
                                .to_string(),
                        );
                    } else if self.service.name.cursor == 0 && !character.is_ascii_alphabetic() {
                        self.service.error = None;
                        self.service.notice =
                            Some("Character ignored: start with A-Z or a-z.".to_string());
                    } else if self.service.name.chars() >= MAX_SERVICE_NAME_CHARS {
                        self.service.error = None;
                        self.service.notice = Some(format!(
                            "Character ignored: service name is limited to {MAX_SERVICE_NAME_CHARS} characters."
                        ));
                    } else {
                        self.service.name.insert(character);
                        self.service_result = None;
                        self.refresh_name_error();
                    }
                }
                ServiceFocus::Address => {
                    if !address_char_allowed(character) {
                        self.service.error = None;
                        self.service.notice = Some(
                            "Character ignored: allowed characters are A-Z, a-z, 0-9, '.', '-', '_', ':' and '[' ']'."
                                .to_string(),
                        );
                    } else if self.service.address.chars() >= MAX_HOST_PORT_CHARS {
                        self.service.error = None;
                        self.service.notice = Some(format!(
                            "Character ignored: address is limited to {MAX_HOST_PORT_CHARS} characters."
                        ));
                    } else {
                        self.service.address.insert(character);
                        self.service.error = None;
                        self.service_result = None;
                    }
                }
                ServiceFocus::Password => {
                    if !f2p_config::password_char_allowed(character) {
                        self.service.error = None;
                        self.service.notice = Some(
                            "Character ignored: password may contain only printable ASCII characters."
                                .to_string(),
                        );
                    } else if self.service.password.chars() >= MAX_SERVICE_PASSWORD_CHARS {
                        self.service.error = None;
                        self.service.notice = Some(format!(
                            "Character ignored: password is limited to {MAX_SERVICE_PASSWORD_CHARS} characters."
                        ));
                    } else {
                        self.service.password.insert(character);
                        self.service.error = None;
                        self.service.notice = None;
                        self.service_result = None;
                    }
                }
                ServiceFocus::Protocols | ServiceFocus::Next | ServiceFocus::Skip => {}
            },
            Key::Backspace => match self.service.focus {
                ServiceFocus::Name => {
                    self.service.name.backspace();
                    self.service.notice = None;
                    self.service_result = None;
                    self.refresh_name_error();
                }
                ServiceFocus::Address => {
                    self.service.address.backspace();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                ServiceFocus::Password => {
                    self.service.password.backspace();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                _ => {}
            },
            Key::ClearLine => match self.service.focus {
                ServiceFocus::Name => {
                    self.service.name.clear();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                ServiceFocus::Address => {
                    self.service.address.clear();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                ServiceFocus::Password => {
                    self.service.password.clear();
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                _ => {}
            },
            Key::Enter => match self.service.focus {
                ServiceFocus::Name => {
                    self.service.focus = ServiceFocus::Address;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Address => {
                    self.service.focus = ServiceFocus::Password;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Password => {
                    self.service.focus = ServiceFocus::Protocols;
                    self.service.error = None;
                    self.service.notice = None;
                }
                ServiceFocus::Protocols => {
                    if self.service.protocol_cursor == 0 {
                        self.service.tcp = !self.service.tcp;
                    } else {
                        self.service.udp = !self.service.udp;
                    }
                    self.service.error = None;
                    self.service.notice = None;
                    self.service_result = None;
                }
                ServiceFocus::Next => {
                    self.service.notice = None;
                    if let Some(reason) = service_name_error(self.service.name.text()) {
                        self.service.focus = ServiceFocus::Name;
                        self.service.error = Some(capitalize(reason));
                    } else if let Some(reason) = host_port_error(self.service.address.text()) {
                        self.service.focus = ServiceFocus::Address;
                        self.service.error = Some(capitalize(reason));
                    } else if !self.service.tcp && !self.service.udp {
                        self.service.focus = ServiceFocus::Protocols;
                        self.service.error = Some("Select at least one protocol.".to_string());
                    } else {
                        let mut protocols = Vec::new();
                        if self.service.tcp {
                            protocols.push("tcp".to_string());
                        }
                        if self.service.udp {
                            protocols.push("udp".to_string());
                        }
                        self.service_result = Some(ServiceDraft {
                            name: self.service.name.text().to_string(),
                            address: self.service.address.text().to_string(),
                            protocols,
                            password: (!self.service.password.text().is_empty())
                                .then(|| Zeroizing::new(self.service.password.text().to_owned())),
                        });
                        self.service.error = None;
                        self.screen = Screen::Summary;
                    }
                }
                ServiceFocus::Skip => {
                    self.service_result = None;
                    self.service.error = None;
                    self.service.notice = None;
                    self.screen = Screen::Summary;
                }
            },
            Key::Escape => {
                self.service.error = None;
                self.service.notice = None;
                if !self.is_server {
                    self.server_id_error = None;
                    self.server_id_notice = None;
                    self.client_password_error = None;
                    self.client_password_notice = None;
                    self.connection_focus = 0;
                    self.screen = Screen::ServerId;
                } else if self.password_hash.is_some() {
                    self.auth_cursor = 0;
                    self.screen = Screen::AuthMode;
                } else {
                    self.auth_cursor = self.auth_options().len() - 1;
                    self.screen = Screen::AuthMode;
                }
            }
            Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn handle_summary(&mut self, key: Key) -> Result<Option<SetupDraft>> {
        match key {
            Key::Enter => {
                return Ok(Some(SetupDraft {
                    is_server: self.is_server,
                    password_hash: self.password_hash.clone(),
                    generated_password: self.generated_password.clone(),
                    server_id: if self.is_server {
                        None
                    } else {
                        Some(self.server_id.text().to_string())
                    },
                    client_password: if !self.is_server && !self.client_password.text().is_empty() {
                        Some(Zeroizing::new(self.client_password.text().to_owned()))
                    } else {
                        None
                    },
                    service: self.service_result.clone(),
                }));
            }
            Key::Escape => {
                self.service.focus = if self.service_result.is_some() {
                    ServiceFocus::Next
                } else {
                    ServiceFocus::Skip
                };
                self.service.error = None;
                self.service.notice = None;
                self.screen = Screen::Service;
            }
            Key::Interrupt => bail!("Configuration cancelled by user"),
            _ => {}
        }
        Ok(None)
    }

    fn run(mut self, mut terminal: Terminal, node_peer_id: &str) -> Result<SetupDraft> {
        loop {
            let preferred_inner = self.preferred_inner(node_peer_id);
            let key =
                terminal.draw_and_read(self.title(), self.footer(), preferred_inner, |frame| {
                    self.build(frame, node_peer_id)
                })?;
            if let Some(draft) = self.handle(key)? {
                return Ok(draft);
            }
        }
    }
}

/// Generates a random connection password from an unambiguous alphanumeric
/// alphabet. The result is long enough to exceed the minimum length and is
/// displayed once on the summary screen.
fn generate_random_password() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut rng = rand::rng();
    (0..16)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Uppercases the first letter of shared config validation messages for the
/// UI without changing the canonical text used in config diagnostics.
fn capitalize(reason: &str) -> String {
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(wizard: &mut Wizard, key: Key) -> Option<SetupDraft> {
        wizard.handle(key).unwrap()
    }

    fn type_text(wizard: &mut Wizard, text: &str) {
        for character in text.chars() {
            press(wizard, Key::Char(character));
        }
    }

    #[test]
    fn server_wizard_collects_service_and_protocols() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Password));
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        type_text(&mut wizard, "ssh");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "127.0.0.1:9000");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Right);
        press(&mut wizard, Key::Char(' '));
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert!(draft.is_server);
        assert!(draft.password_hash.is_some());
        let service = draft.service.expect("service");
        assert_eq!(service.name, "ssh");
        assert_eq!(service.address, "127.0.0.1:9000");
        assert_eq!(service.protocols, ["tcp", "udp"]);
    }

    #[test]
    fn connection_password_enforces_the_minimum_length() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Password));
        type_text(&mut wizard, "short");
        press(&mut wizard, Key::Enter);
        assert!(
            wizard
                .password
                .error
                .as_deref()
                .is_some_and(|error| error.contains("at least 8 characters"))
        );
        assert!(matches!(wizard.screen, Screen::Password));
        type_text(&mut wizard, "123");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "short123");
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        assert!(wizard.password_hash.is_some());
    }

    #[test]
    fn auth_can_generate_a_random_password() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        let generated = wizard
            .generated_password
            .as_deref()
            .expect("generated password");
        assert_eq!(generated.len(), 16);
        assert!(f2p_config::verify_password(
            generated,
            wizard.password_hash.as_deref().expect("password hash")
        ));
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert!(draft.generated_password.is_some());
        assert!(draft.password_hash.is_some());
    }

    #[test]
    fn client_wizard_validates_server_id_and_service_name() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::ServerId));
        type_text(&mut wizard, "abc");
        press(&mut wizard, Key::Enter);
        assert!(wizard.server_id_error.is_some());
        assert!(matches!(wizard.screen, Screen::ServerId));
        press(&mut wizard, Key::ClearLine);
        let peer_id = f2p_config::GeneratedIdentity::generate().unwrap().peer_id;
        type_text(&mut wizard, &peer_id);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        type_text(&mut wizard, "1");
        assert!(
            wizard
                .service
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("start with A-Z or a-z"))
        );
        assert_eq!(wizard.service.name.text(), "");
        for _ in 0..4 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.service.focus, ServiceFocus::Name));
        assert!(wizard.service.error.is_some());
        type_text(&mut wizard, "bad/");
        assert_eq!(wizard.service.name.text(), "bad");
        assert!(wizard.service.error.is_none());
        assert!(wizard.service.notice.is_some());
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "web_1");
        assert!(wizard.service.error.is_none());
        assert!(wizard.service.notice.is_none());
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert!(!draft.is_server);
        assert!(draft.service.is_none());
        assert_eq!(draft.server_id.as_deref(), Some(peer_id.as_str()));
    }

    #[test]
    fn service_fields_edit_at_the_cursor_and_filter_input() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ssxh");
        press(&mut wizard, Key::Left);
        press(&mut wizard, Key::Left);
        press(&mut wizard, Key::Delete);
        assert_eq!(wizard.service.name.text(), "ssh");
        press(&mut wizard, Key::Home);
        press(&mut wizard, Key::Char('a'));
        press(&mut wizard, Key::End);
        press(&mut wizard, Key::Backspace);
        assert_eq!(wizard.service.name.text(), "ass");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "127.0.0.1:9000");
        press(&mut wizard, Key::Char('/'));
        assert_eq!(wizard.service.address.text(), "127.0.0.1:9000");
        assert!(wizard.service.notice.is_some());
        press(&mut wizard, Key::Char('x'));
        assert_eq!(wizard.service.address.text(), "127.0.0.1:9000x");
        assert!(wizard.service.notice.is_some());
    }

    #[test]
    fn service_limits_match_the_configuration_validator() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        for _ in 0..64 {
            press(&mut wizard, Key::Char('a'));
        }
        press(&mut wizard, Key::Char('b'));
        assert_eq!(wizard.service.name.chars(), 64);
        assert!(wizard.service.notice.is_some());
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        for _ in 0..128 {
            press(&mut wizard, Key::Char('a'));
        }
        press(&mut wizard, Key::Char('b'));
        assert_eq!(wizard.service.address.chars(), 128);
        assert!(wizard.service.notice.is_some());
    }

    #[test]
    fn service_escape_goes_back_and_preserves_the_draft() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ssh");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "127.0.0.1:9000");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        press(&mut wizard, Key::Escape);
        assert!(matches!(wizard.screen, Screen::Service));
        assert_eq!(wizard.service.name.text(), "ssh");
        press(&mut wizard, Key::Escape);
        assert!(matches!(wizard.screen, Screen::AuthMode));
        assert_eq!(wizard.auth_cursor, 2);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        assert_eq!(wizard.service.name.text(), "ssh");
        for _ in 0..4 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        let service = draft.service.expect("service");
        assert_eq!(service.name, "ssh");
    }

    #[test]
    fn server_id_filters_input_and_keeps_the_rejection_notice() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ab-c");
        assert_eq!(wizard.server_id.text(), "abc");
        assert!(
            wizard
                .server_id_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("A-Z, a-z and 0-9"))
        );
        press(&mut wizard, Key::ClearLine);
        assert!(wizard.server_id.text().is_empty());
        assert!(wizard.server_id_notice.is_none());
    }

    #[test]
    fn service_skip_button_skips_the_first_service() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        assert!(matches!(wizard.service.focus, ServiceFocus::Skip));
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Summary));
        assert!(wizard.service_result.is_none());
    }

    #[test]
    fn changing_role_resets_role_specific_state() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ssh");
        press(&mut wizard, Key::Escape);
        assert!(matches!(wizard.screen, Screen::AuthMode));
        press(&mut wizard, Key::Tab);
        assert_eq!(wizard.auth_cursor, 1);
        press(&mut wizard, Key::Escape);
        assert!(matches!(wizard.screen, Screen::Role));
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::ServerId));
        assert!(wizard.password_hash.is_none());
        assert!(wizard.service.name.text().is_empty());
    }

    #[test]
    fn server_password_must_match_and_be_cleared_on_escape() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Enter);
        assert!(wizard.password.error.is_some());
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "other");
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Password));
        assert!(
            wizard
                .password
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("match")
        );
        press(&mut wizard, Key::Escape);
        assert!(matches!(wizard.screen, Screen::AuthMode));
        assert!(wizard.password.password.text().is_empty());
        assert!(wizard.password.confirm.text().is_empty());
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        assert!(wizard.password_hash.is_none());
    }

    #[test]
    fn service_next_requires_address_and_protocols() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ssh");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "bad/host");
        assert_eq!(wizard.service.address.text(), "badhost");
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.service.focus, ServiceFocus::Address));
        assert!(wizard.service.error.is_some());
    }
    #[test]
    fn client_connection_password_is_optional() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        let peer_id = f2p_config::GeneratedIdentity::generate().unwrap().peer_id;
        type_text(&mut wizard, &peer_id);
        press(&mut wizard, Key::Tab);
        assert_eq!(wizard.connection_focus, 1);
        type_text(&mut wizard, "short");
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert_eq!(draft.server_id.as_deref(), Some(peer_id.as_str()));
        assert_eq!(
            draft.client_password.as_ref().map(|value| value.as_str()),
            Some("short")
        );
        assert!(draft.service.is_none());

        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, &peer_id);
        press(&mut wizard, Key::Tab);
        type_text(&mut wizard, "secret12");
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert_eq!(
            draft.client_password.as_ref().map(|value| value.as_str()),
            Some("secret12")
        );
        assert!(draft.service.is_none());

        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, &peer_id);
        press(&mut wizard, Key::Enter);
        assert!(matches!(wizard.screen, Screen::Service));
        for _ in 0..5 {
            press(&mut wizard, Key::Tab);
        }
        press(&mut wizard, Key::Enter);
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        assert!(draft.client_password.is_none());
    }

    #[test]
    fn service_password_is_optional() {
        let mut wizard = Wizard::new();
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Down);
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "ssh");
        press(&mut wizard, Key::Enter);
        press(&mut wizard, Key::ClearLine);
        type_text(&mut wizard, "127.0.0.1:9000");
        press(&mut wizard, Key::Enter);
        type_text(&mut wizard, "svcpass");
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Tab);
        press(&mut wizard, Key::Enter);
        let draft = press(&mut wizard, Key::Enter).expect("draft");
        let service = draft.service.expect("service");
        assert_eq!(
            service.password.as_ref().map(|value| value.as_str()),
            Some("svcpass")
        );
        assert_eq!(service.protocols, ["tcp"]);
    }
}
