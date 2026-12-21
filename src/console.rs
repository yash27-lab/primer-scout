use crate::output_file::temporary_sibling;
use crate::update::UpdateInfo;
use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use crossterm::{execute, queue};
use serde::{Deserialize, Serialize};
use std::cmp::min;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

const MAX_HISTORY_ITEMS: usize = 300;
const MAX_CONSOLE_CAPTURE_BYTES: usize = 64 * 1024;
const MAX_HISTORY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_COMMAND_BYTES: usize = 16 * 1024;
const MAX_RENDERED_ITEMS: usize = 120;
const HISTORY_DIR_NAME: &str = ".primer-scout";
const HISTORY_FILE_NAME: &str = "console_history.ndjson";
const UPGRADE_COMMAND: &str =
    "cargo install --git https://github.com/yash27-lab/primer-scout --branch main --force";
const CONSOLE_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show all commands"),
    ("/basics", "beginner quickstart"),
    ("/examples", "more examples"),
    ("/scan", "run scan engine"),
    ("/upgrade", "print upgrade command"),
    ("/version", "show installed version"),
    ("/history", "show session history path"),
    ("/clear", "clear current console"),
    ("/exit", "save and quit"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Role {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    role: Role,
    text: String,
}

pub fn run(command_name: &str, update_info: Option<&UpdateInfo>) -> io::Result<()> {
    let history_path = resolve_history_path();
    let (mut entries, save_enabled) =
        match validate_history_location(&default_history_dir(), &history_path)
            .and_then(|()| load_entries(&history_path))
        {
            Ok(entries) => (entries, true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Vec::new(), true),
            Err(_) => {
                let mut entries = Vec::new();
                push_beginner_banner(&mut entries);
                entries.push(Entry {
                    role: Role::System,
                    text: "Saved history could not be read. This session will not overwrite it."
                        .into(),
                });
                (entries, false)
            }
        };
    if entries.is_empty() {
        push_beginner_banner(&mut entries);
    } else if save_enabled {
        entries.push(Entry {
            role: Role::System,
            text: "Previous session restored.".to_string(),
        });
    }

    let _guard = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    let mut input = String::new();
    let update_line = update_info.map(|u| {
        format!(
            "Update available: v{} | Run: {}",
            u.latest_version, u.install_command
        )
    });

    loop {
        draw(
            &mut stdout,
            command_name,
            &entries,
            &input,
            update_line.as_deref(),
        )?;

        if !event::poll(Duration::from_millis(150))? {
            continue;
        }

        let Event::Key(key) = event::read()? else {
            continue;
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            entries.push(Entry {
                role: Role::System,
                text: if save_enabled {
                    "Session saved. Bye."
                } else {
                    "Existing history kept. Bye."
                }
                .to_string(),
            });
            if save_enabled {
                save_session_history(&history_path, &entries)?;
            }
            break;
        }

        match key.code {
            KeyCode::Char(ch) => {
                if input.len().saturating_add(ch.len_utf8()) <= MAX_COMMAND_BYTES {
                    input.push(ch);
                }
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let submitted = input.trim().to_string();
                input.clear();

                if submitted.is_empty() {
                    continue;
                }

                if submitted == "x" || submitted.eq_ignore_ascii_case("/exit") {
                    entries.push(Entry {
                        role: Role::System,
                        text: if save_enabled {
                            "Session saved. Bye."
                        } else {
                            "Existing history kept. Bye."
                        }
                        .to_string(),
                    });
                    if save_enabled {
                        save_session_history(&history_path, &entries)?;
                    }
                    break;
                }

                handle_message(submitted, &mut entries);
                trim_entries(&mut entries, MAX_HISTORY_ITEMS);
                if save_enabled {
                    save_session_history(&history_path, &entries)?;
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn handle_message(message: String, entries: &mut Vec<Entry>) {
    entries.push(Entry {
        role: Role::User,
        text: message.clone(),
    });

    if message == "/help" {
        push_help(entries);
        return;
    }

    if message == "/basics" || message == "/start" {
        push_basics(entries);
        return;
    }

    if message == "/examples" {
        push_examples(entries);
        return;
    }

    if message == "/upgrade" {
        entries.push(Entry {
            role: Role::Assistant,
            text: format!("Run this command in shell:\n{UPGRADE_COMMAND}"),
        });
        return;
    }

    if message == "/version" {
        entries.push(Entry {
            role: Role::Assistant,
            text: format!("primer-scout version: {}", env!("CARGO_PKG_VERSION")),
        });
        return;
    }

    if message == "/history" {
        entries.push(Entry {
            role: Role::Assistant,
            text: format!("History file: {}", resolve_history_path().display()),
        });
        return;
    }

    if message == "/clear" {
        entries.clear();
        entries.push(Entry {
            role: Role::Assistant,
            text: "Console cleared. Session continues.".to_string(),
        });
        return;
    }

    if message == "primer" || message == "primer --splash" {
        entries.push(Entry {
            role: Role::Assistant,
            text: "You are already inside primer console. Use /scan <args> or /help.".to_string(),
        });
        return;
    }

    if let Some(scan_args) = command_remainder(&message, "/scan") {
        let arg_str = scan_args.trim();
        if arg_str.is_empty() {
            entries.push(Entry {
                role: Role::Assistant,
                text: "Usage: /scan --primers <file.tsv> --reference <ref.fa> [flags]".to_string(),
            });
            return;
        }

        dispatch_scan_args(parse_cli_args(arg_str), entries);
        return;
    }

    if let Some(args) = parse_direct_scan_args(&message) {
        dispatch_scan_args(args, entries);
        return;
    }

    entries.push(Entry {
        role: Role::Assistant,
        text: "Unknown command. Use /help to see available commands.".to_string(),
    });
}

fn push_beginner_banner(entries: &mut Vec<Entry>) {
    entries.push(Entry {
        role: Role::Assistant,
        text: "Welcome to primer console.".to_string(),
    });
    entries.push(Entry {
        role: Role::Assistant,
        text: "Type /basics for beginner quickstart or /help for full command list.".to_string(),
    });
    push_basics(entries);
}

fn push_help(entries: &mut Vec<Entry>) {
    entries.push(Entry {
        role: Role::Assistant,
        text: "Commands:\n/help\n/basics\n/examples\n/scan <args>\n/upgrade\n/version\n/history\n/clear\nx or /exit"
            .to_string(),
    });
    entries.push(Entry {
        role: Role::Assistant,
        text: "You can use /scan ... OR direct command style: `primer-scout --help` or `--primers ... --reference ...`"
            .to_string(),
    });
}

fn push_basics(entries: &mut Vec<Entry>) {
    entries.push(Entry {
        role: Role::Assistant,
        text: "Beginner quickstart:\n1) /scan --primers data/demo_primers.tsv --reference data/demo.fa --count-only\n2) /scan --primers data/demo_primers.tsv --reference data/demo.fa --summary\n3) /scan --primers data/demo_primers.tsv --reference data/demo.fa --max-mismatches 1"
            .to_string(),
    });
    entries.push(Entry {
        role: Role::Assistant,
        text: "Need more? run /examples. Exit with Ctrl+C or x.".to_string(),
    });
}

fn push_examples(entries: &mut Vec<Entry>) {
    entries.push(Entry {
        role: Role::Assistant,
        text: "Examples:\n/scan --primers data/demo_primers.tsv --reference data/demo.fa --json\n/scan --primers data/demo_primers.tsv --reference data/demo.fa --no-revcomp\n/scan --primers data/demo_primers.tsv --reference data/demo.fa --max-mismatches 2 --summary"
            .to_string(),
    });
}

fn parse_cli_args(arg_str: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = arg_str.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else if delimiter == '"' && ch == '\\' && chars.peek() == Some(&'"') {
                current.push(chars.next().unwrap());
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' if chars
                .peek()
                .is_some_and(|next| next.is_whitespace() || *next == '"' || *next == '\'') =>
            {
                current.push(chars.next().unwrap());
                started = true;
            }
            ch if ch.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quoted argument".into());
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

fn dispatch_scan_args(args: Result<Vec<String>, String>, entries: &mut Vec<Entry>) {
    match args {
        Ok(args) => run_scan_with_args(args, entries),
        Err(error) => entries.push(Entry {
            role: Role::Assistant,
            text: format!("Invalid scan arguments: {error}"),
        }),
    }
}

fn command_remainder<'a>(message: &'a str, command: &str) -> Option<&'a str> {
    let rest = message.strip_prefix(command)?;
    (rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
        .then_some(rest.trim_start())
}

fn parse_direct_scan_args(message: &str) -> Option<Result<Vec<String>, String>> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = command_remainder(trimmed, "primer-scout") {
        return Some(parse_cli_args(rest.trim()));
    }

    if let Some(rest) = command_remainder(trimmed, "primer") {
        let rest = rest.trim();
        if rest.starts_with('-') {
            return Some(parse_cli_args(rest));
        }
    }

    if trimmed.starts_with('-') {
        return Some(parse_cli_args(trimmed));
    }

    None
}

fn run_scan_with_args(args: Vec<String>, entries: &mut Vec<Entry>) {
    match capture_process(scanner_command().args(&args)) {
        Ok(output) => {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout.bytes);
                let mut text = summarize_output(stdout.trim(), "Scan completed.");
                if output.stdout.truncated {
                    text.push_str("\n... (capture limit reached)");
                }
                entries.push(Entry {
                    role: Role::Assistant,
                    text,
                });
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr.bytes);
                let mut text = summarize_output(stderr.trim(), "Scan failed.");
                if output.stderr.truncated {
                    text.push_str("\n... (capture limit reached)");
                }
                entries.push(Entry {
                    role: Role::Assistant,
                    text: format!("Scan error: {text}"),
                });
            }
        }
        Err(_) => {
            entries.push(Entry {
                role: Role::Assistant,
                text: "Could not run `primer-scout` from console. Install binary in PATH first."
                    .to_string(),
            });
        }
    }
}

struct CapturedStream {
    bytes: Vec<u8>,
    truncated: bool,
}

struct CapturedProcess {
    status: ExitStatus,
    stdout: CapturedStream,
    stderr: CapturedStream,
}

fn capture_stream(mut input: impl Read, limit: usize) -> io::Result<CapturedStream> {
    let mut captured = CapturedStream {
        bytes: Vec::new(),
        truncated: false,
    };
    let mut buffer = [0u8; 8192];
    loop {
        let count = match input.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        let keep = (limit - captured.bytes.len()).min(count);
        captured.bytes.extend_from_slice(&buffer[..keep]);
        captured.truncated |= keep < count;
    }
    Ok(captured)
}

fn capture_process(command: &mut Command) -> io::Result<CapturedProcess> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("stdout pipe unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("stderr pipe unavailable"))?;
    let stdout_worker =
        std::thread::spawn(move || capture_stream(stdout, MAX_CONSOLE_CAPTURE_BYTES));
    let stderr_worker =
        std::thread::spawn(move || capture_stream(stderr, MAX_CONSOLE_CAPTURE_BYTES));
    let status = child.wait();
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = stdout_worker
        .join()
        .map_err(|_| io::Error::other("stdout reader failed"))??;
    let stderr = stderr_worker
        .join()
        .map_err(|_| io::Error::other("stderr reader failed"))??;
    Ok(CapturedProcess {
        status: status?,
        stdout,
        stderr,
    })
}

fn scanner_command() -> Command {
    // Prefer the `primer-scout` binary installed alongside this executable
    // rather than resolving the bare name through `PATH`. On Windows, `PATH`
    // resolution also searches the current working directory, which would let
    // a planted `primer-scout` binary run instead of the intended one.
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(scanner_binary_name());
        if sibling.is_file() {
            return Command::new(sibling);
        }
    }
    Command::new("primer-scout")
}

fn scanner_binary_name() -> &'static str {
    if cfg!(windows) {
        "primer-scout.exe"
    } else {
        "primer-scout"
    }
}

fn summarize_output(raw: &str, fallback: &str) -> String {
    if raw.is_empty() {
        return fallback.to_string();
    }

    let mut out = String::new();
    for (idx, line) in raw.lines().enumerate() {
        if idx >= 8 {
            out.push_str("\n... (truncated)");
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.extend(
            line.chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch }),
        );
    }
    out
}

fn draw(
    out: &mut io::Stdout,
    command_name: &str,
    entries: &[Entry],
    input: &str,
    update_line: Option<&str>,
) -> io::Result<()> {
    let (cols, rows) = terminal::size()?;
    let cols_usize = cols as usize;
    let rows_usize = rows as usize;

    queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
    queue!(
        out,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan),
        Print("primer-scout"),
        ResetColor,
        SetAttribute(Attribute::Reset),
        Print("  console"),
        MoveTo(0, 1),
        SetForegroundColor(Color::DarkGrey),
        Print(format!(
            "Type /help. Exit with Ctrl+C or x. History saved in {}",
            resolve_history_path().display()
        )),
        ResetColor
    )?;

    if let Some(line) = update_line {
        queue!(
            out,
            MoveTo(0, 2),
            SetForegroundColor(Color::Yellow),
            Print(line),
            ResetColor
        )?;
    }

    let separator_row = if update_line.is_some() { 3 } else { 2 };
    queue!(
        out,
        MoveTo(0, separator_row),
        SetForegroundColor(Color::DarkGrey),
        Print("─".repeat(cols_usize)),
        ResetColor
    )?;

    let input_row = rows.saturating_sub(1);
    queue!(
        out,
        MoveTo(0, input_row.saturating_sub(1)),
        SetForegroundColor(Color::DarkGrey),
        Print("─".repeat(cols_usize)),
        ResetColor
    )?;

    let message_top = separator_row.saturating_add(1);
    let suggestion_lines = build_suggestion_lines(input, cols_usize.saturating_sub(1));
    let suggestion_rows = suggestion_lines.len() as u16;
    let message_bottom = input_row.saturating_sub(2 + suggestion_rows);
    let available_rows = message_bottom.saturating_sub(message_top).saturating_add(1) as usize;

    let wrapped = flatten_entries(entries, cols_usize.saturating_sub(2));
    let start = wrapped
        .len()
        .saturating_sub(min(available_rows, MAX_RENDERED_ITEMS));
    for (idx, line) in wrapped[start..].iter().enumerate() {
        let y = message_top + idx as u16;
        if y > message_bottom {
            break;
        }
        queue!(out, MoveTo(0, y), Print(line))?;
    }

    if !suggestion_lines.is_empty() {
        let start_row = input_row.saturating_sub(1 + suggestion_rows);
        for (idx, line) in suggestion_lines.iter().enumerate() {
            queue!(
                out,
                MoveTo(0, start_row + idx as u16),
                SetForegroundColor(Color::DarkGrey),
                Print(line),
                ResetColor
            )?;
        }
    }

    let prompt = format!("{command_name}> {input}");
    let clipped = clip_to_width(&prompt, cols_usize.saturating_sub(1));
    queue!(
        out,
        MoveTo(0, input_row),
        SetForegroundColor(Color::Cyan),
        Print(clipped),
        ResetColor
    )?;

    out.flush()?;
    let _ = rows_usize;
    Ok(())
}

fn build_suggestion_lines(input: &str, width: usize) -> Vec<String> {
    if !input.starts_with('/') {
        return Vec::new();
    }

    let typed = input.to_ascii_lowercase();
    let mut matches = CONSOLE_COMMANDS
        .iter()
        .filter(|(cmd, _)| {
            if typed == "/" {
                true
            } else {
                cmd.starts_with(&typed) || cmd.contains(&typed)
            }
        })
        .map(|(cmd, desc)| format!("{cmd:<10} {desc}"))
        .collect::<Vec<_>>();

    if matches.is_empty() {
        return vec![clip_to_width("suggestions: no matching command", width)];
    }

    matches.truncate(3);
    matches
        .into_iter()
        .enumerate()
        .map(|(idx, row)| {
            if idx == 0 {
                clip_to_width(&format!("suggestions: {row}"), width)
            } else {
                clip_to_width(&format!("             {row}"), width)
            }
        })
        .collect()
}

fn flatten_entries(entries: &[Entry], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in entries {
        let prefix = match entry.role {
            Role::User => "you",
            Role::Assistant => "primer",
            Role::System => "system",
        };

        let wrapped = wrap_text(&entry.text, width.saturating_sub(10).max(10));
        for (idx, segment) in wrapped.into_iter().enumerate() {
            if idx == 0 {
                lines.push(format!("{prefix:>6}: {segment}"));
            } else {
                lines.push(format!("{:>6}  {segment}", ""));
            }
        }
    }
    lines
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }

    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.len() <= width {
            out.push(raw_line.to_string());
            continue;
        }

        let mut line = String::new();
        for word in raw_line.split_whitespace() {
            if line.is_empty() {
                line.push_str(word);
                continue;
            }
            if line.len() + 1 + word.len() <= width {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(line);
                line = word.to_string();
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
    }

    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn clip_to_width(text: &str, width: usize) -> String {
    if text.len() <= width {
        text.to_string()
    } else {
        text.chars().take(width).collect()
    }
}

fn resolve_history_path() -> PathBuf {
    let base_dir = default_history_dir();
    let default_path = base_dir.join(HISTORY_FILE_NAME);

    if let Ok(path) = env::var("PRIMER_SCOUT_SESSION_FILE")
        && let Some(safe_path) = sanitize_history_override(&base_dir, &path)
    {
        return safe_path;
    }
    default_path
}

fn default_history_dir() -> PathBuf {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(HISTORY_DIR_NAME)
}

fn sanitize_history_override(base_dir: &Path, raw: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(raw.trim());
    if candidate.as_os_str().is_empty() {
        return None;
    }

    if candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    if candidate.is_absolute() {
        return candidate.starts_with(base_dir).then_some(candidate);
    }

    if candidate.components().any(|part| {
        matches!(
            part,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }

    Some(base_dir.join(candidate))
}

fn validate_history_location(base: &Path, path: &Path) -> io::Result<()> {
    let relative = path.strip_prefix(base).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "history path is outside its directory",
        )
    })?;
    if relative.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "history path must name a file",
        ));
    }
    let mut current = base.to_path_buf();
    reject_symlink(&current)?;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                current.push(name);
                reject_symlink(&current)?;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid history path component",
                ));
            }
        }
    }
    Ok(())
}

fn save_session_history(path: &Path, entries: &[Entry]) -> io::Result<()> {
    validate_history_location(&default_history_dir(), path)?;
    save_entries(path, entries)
}

fn load_entries(path: &Path) -> io::Result<Vec<Entry>> {
    reject_symlink(path)?;
    let meta = fs::metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session history is not a regular bounded file",
        ));
    }
    let mut content = String::new();
    fs::File::open(path)?
        .take(MAX_HISTORY_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session history exceeds the size limit",
        ));
    }
    let mut entries = Vec::new();
    for (index, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry = serde_json::from_str::<Entry>(line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid history at line {}: {error}", index + 1),
            )
        })?;
        entries.push(entry);
    }
    trim_entries(&mut entries, MAX_HISTORY_ITEMS);
    Ok(entries)
}

fn history_rows(entries: &[Entry], byte_limit: u64) -> io::Result<Vec<String>> {
    let mut rows = Vec::new();
    let mut written = 0u64;
    for entry in entries.iter().rev().take(MAX_HISTORY_ITEMS) {
        let line = serde_json::to_string(entry)
            .map_err(|error| io::Error::other(format!("serialize history failed: {error}")))?;
        let size = line.len() as u64 + 1;
        if written.saturating_add(size) > byte_limit {
            if rows.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "latest history entry exceeds size limit",
                ));
            }
            break;
        }
        written += size;
        rows.push(line);
    }
    rows.reverse();
    Ok(rows)
}

fn save_entries(path: &Path, entries: &[Entry]) -> io::Result<()> {
    let rows = history_rows(entries, MAX_HISTORY_BYTES)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        secure_directory_permissions(parent)?;
    }
    reject_symlink(path)?;
    let (temporary, mut file) = temporary_sibling(path)?;
    for line in rows {
        writeln!(file, "{line}")?;
    }
    file.flush()?;
    file.sync_all()?;
    drop(file);
    reject_symlink(path)?;
    fs::rename(temporary.path(), path)?;
    secure_file_permissions(path)?;
    Ok(())
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to use symlink for session history: '{}'",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn secure_directory_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn secure_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn trim_entries(entries: &mut Vec<Entry>, max_items: usize) {
    if entries.len() > max_items {
        let drop_count = entries.len() - max_items;
        entries.drain(0..drop_count);
    }
}

fn enter_terminal(
    enable: impl FnOnce() -> io::Result<()>,
    enter_screen: impl FnOnce() -> io::Result<()>,
    restore: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    enable()?;
    if let Err(error) = enter_screen() {
        let _ = restore();
        return Err(error);
    }
    Ok(())
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enter_terminal(
            enable_raw_mode,
            || execute!(io::stdout(), EnterAlternateScreen),
            disable_raw_mode,
        )?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_alternate_screen_entry_restores_terminal_mode() {
        let restored = std::cell::Cell::new(false);
        let result = enter_terminal(
            || Ok(()),
            || Err(io::Error::other("screen unavailable")),
            || {
                restored.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(restored.get());
    }

    #[test]
    fn console_arguments_preserve_quoted_spaces_and_windows_paths() {
        let args=parse_cli_args(r#"--primers "C:\Users\Demo\panel.tsv" --reference 'folder name/ref.fa' --output report\ file.tsv"#).unwrap();
        assert_eq!(
            args,
            vec![
                "--primers",
                r"C:\Users\Demo\panel.tsv",
                "--reference",
                "folder name/ref.fa",
                "--output",
                "report file.tsv"
            ]
        );
        assert_eq!(parse_cli_args(r#""" "a\"b""#).unwrap(), vec!["", "a\"b"]);
        assert!(parse_cli_args("'unfinished").is_err());
    }

    #[test]
    fn console_capture_drains_the_stream_but_keeps_only_a_bounded_prefix() {
        let mut input = std::io::Cursor::new(vec![b'x'; 100_000]);
        let result = capture_stream(&mut input, 32).unwrap();
        assert_eq!(result.bytes, vec![b'x'; 32]);
        assert!(result.truncated);
        assert_eq!(input.position(), 100_000);
        assert!(!summarize_output("escaped\u{1b}[0m", "empty").contains('\u{1b}'));
    }

    #[test]
    fn console_recognizes_commands_only_at_token_boundaries() {
        assert!(command_remainder("/scanner", "/scan").is_none());
        assert!(parse_direct_scan_args("primer-scout-helper --reference fixture.fa").is_none());
        assert!(parse_direct_scan_args("text mentioning --reference").is_none());
        assert_eq!(
            parse_direct_scan_args("primer-scout --count-only")
                .unwrap()
                .unwrap(),
            vec!["--count-only"]
        );
    }

    #[test]
    fn history_serialization_keeps_the_newest_rows_within_the_byte_budget() {
        let entries = [
            Entry {
                role: Role::User,
                text: "first".into(),
            },
            Entry {
                role: Role::Assistant,
                text: "second".into(),
            },
        ];
        let newest = serde_json::to_string(&entries[1]).unwrap();
        assert_eq!(
            history_rows(&entries, newest.len() as u64 + 1).unwrap(),
            vec![newest]
        );
    }

    #[test]
    fn atomic_history_replacement_leaves_only_the_complete_snapshot() {
        let root =
            std::env::temp_dir().join(format!("primer_atomic_history_{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("history.ndjson");
        save_entries(
            &file,
            &[Entry {
                role: Role::User,
                text: "old".into(),
            }],
        )
        .unwrap();
        save_entries(
            &file,
            &[Entry {
                role: Role::Assistant,
                text: "new".into(),
            }],
        )
        .unwrap();
        assert_eq!(load_entries(&file).unwrap()[0].text, "new");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_file(file).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn corrupt_history_is_rejected_instead_of_silently_discarding_records() {
        let path =
            std::env::temp_dir().join(format!("primer_corrupt_history_{}", std::process::id()));
        let contents = b"{\"role\":\"User\",\"text\":\"example\"}\n{invalid";
        fs::write(&path, contents).unwrap();
        let error = load_entries(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), contents);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn session_override_relative_stays_under_history_dir() {
        let base = PathBuf::from("/tmp/user/.primer-scout");
        let path = sanitize_history_override(&base, "alt.ndjson").expect("valid relative override");
        assert_eq!(path, base.join("alt.ndjson"));
    }

    #[test]
    fn session_override_rejects_parent_traversal() {
        let base = PathBuf::from("/tmp/user/.primer-scout");
        let path = sanitize_history_override(&base, "../secrets.txt");
        assert!(path.is_none());
    }

    #[test]
    fn absolute_session_override_cannot_escape_with_parent_components() {
        let base = PathBuf::from("/tmp/user/.primer-scout");
        assert!(sanitize_history_override(&base, "/tmp/user/.primer-scout/../notes.txt").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn nested_history_symlinks_are_rejected_before_reads_or_writes() {
        let root =
            std::env::temp_dir().join(format!("primer_history_symlink_{}", std::process::id()));
        let base = root.join("history");
        let outside = root.join("outside");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir(&outside).unwrap();
        let link = base.join("redirect");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(validate_history_location(&base, &link.join("notes.ndjson")).is_err());
        fs::remove_file(link).unwrap();
        fs::remove_dir(base).unwrap();
        fs::remove_dir(outside).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn session_override_rejects_absolute_outside_base_dir() {
        let base = PathBuf::from("/tmp/user/.primer-scout");
        let path = sanitize_history_override(&base, "/tmp/user/notes.txt");
        assert!(path.is_none());
    }
}
