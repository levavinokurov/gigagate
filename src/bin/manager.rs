// gigachat-manager: a small terminal panel for the gigachat-openai server.
//
// It is a separate program from the server: the server keeps running in the background (also under autostart),
// while this panel starts/stops it, shows whether its ports answer, shows the log and lets you set the keys.
// Everything is done with a menu (arrows + Enter); there is no command syntax to remember.
//
// Build:  cargo build --release --features manager
// Run:    target\release\gigachat-manager.exe

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use gigachat_openai::keystore;

const PORT_1: u16 = 8790;
const PORT_2: u16 = 8791;

const MENU: [&str; 9] = [
    "Запустить сервер",
    "Остановить сервер",
    "Перезапустить",
    "Проверить связь",
    "Показать лог",
    "Задать ключ",
    "Открыть папку проекта",
    "Открыть README",
    "Выход",
];

#[derive(Clone)]
enum Screen {
    Main,
    Log { scroll: usize },
    KeyInput { which: usize, buf: String },
}

struct App {
    root: PathBuf,
    server: Option<PathBuf>,
    log: PathBuf,
    screen: Screen,
    sel: usize,
    message: String,
    key1: Option<String>,
    key2: Option<String>,
    store_loaded: bool,
    status1: bool,
    status2: bool,
}

struct Line {
    text: String,
    color: Color,
    bold: bool,
    reverse: bool,
}

impl Line {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: Color::Reset,
            bold: false,
            reverse: false,
        }
    }
    fn colored(text: impl Into<String>, color: Color) -> Self {
        Self {
            text: text.into(),
            color,
            bold: false,
            reverse: false,
        }
    }
    fn title(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: Color::Cyan,
            bold: true,
            reverse: false,
        }
    }
    fn selected(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: Color::Reset,
            bold: false,
            reverse: true,
        }
    }
    fn dim(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: Color::DarkGrey,
            bold: false,
            reverse: false,
        }
    }
}

fn main() -> io::Result<()> {
    set_utf8_console();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let root = project_root(&exe_dir);
    let server = find_server(&exe_dir);
    let log = root.join("target").join("server.log");
    if args.iter().any(|a| a == "--status") {
        print_status(&root, &server, &log);
        return Ok(());
    }
    if args.iter().any(|a| a == "--migrate") {
        let (key1, key2, store_loaded, message) = load_keys();
        println!("Ключ 1 ({}): {}", keystore::KEY1, key_state(&key1));
        println!("Ключ 2 ({}): {}", keystore::KEY2, key_state(&key2));
        println!(
            "Хранилище ключей: {}",
            if store_loaded {
                "зашифровано (DPAPI)"
            } else {
                "не создано"
            }
        );
        if !message.is_empty() {
            println!("{message}");
        }
        return Ok(());
    }
    let mut app = make_app(root, server, log);
    let action = if args.iter().any(|a| a == "--start") {
        Some("start")
    } else if args.iter().any(|a| a == "--stop") {
        Some("stop")
    } else if args.iter().any(|a| a == "--restart") {
        Some("restart")
    } else {
        None
    };
    if let Some(action) = action {
        let message = match action {
            "start" => app.start(),
            "stop" => app.stop(),
            _ => app.restart(),
        };
        println!("{message}");
        return Ok(());
    }
    run(app)
}

fn make_app(root: PathBuf, server: Option<PathBuf>, log: PathBuf) -> App {
    let (key1, key2, store_loaded, message) = load_keys();
    let mut app = App {
        root,
        server,
        log,
        screen: Screen::Main,
        sel: 0,
        message,
        key1,
        key2,
        store_loaded,
        status1: false,
        status2: false,
    };
    app.refresh();
    app
}

fn print_help() {
    println!(
        "gigachat-manager {}\nПанель управления gigachat-openai.\n\nИспользование:\n  gigachat-manager            открыть панель\n  gigachat-manager --status   показать статус и выйти\n  gigachat-manager --start    запустить сервер и выйти\n  gigachat-manager --stop     остановить сервер и выйти\n  gigachat-manager --restart  перезапустить сервер и выйти\n  gigachat-manager --migrate  перенести ключи из переменных в зашифрованное хранилище\n  gigachat-manager --help     эта справка\n\nКлючи хранятся в зашифрованном виде (Windows DPAPI): %LOCALAPPDATA%\\gigachat-openai\\keys.dat.\nПеременные GIGACHAT_AUTH_KEY / GIGACHAT_AUTH_KEY_2 — только запасной вариант.",
        env!("CARGO_PKG_VERSION")
    );
}

/// Merges the encrypted store with the environment fallback, moves plain environment keys into the store and
/// removes the plain copies once the store is known to contain every key.
fn load_keys() -> (Option<String>, Option<String>, bool, String) {
    let stored = keystore::load();
    let env1 = env_key(keystore::KEY1);
    let env2 = env_key(keystore::KEY2);
    let key1 = stored
        .as_ref()
        .and_then(|k| k.key1.clone())
        .or_else(|| env1.clone());
    let key2 = stored
        .as_ref()
        .and_then(|k| k.key2.clone())
        .or_else(|| env2.clone());
    let keys = keystore::Keys {
        key1: key1.clone(),
        key2: key2.clone(),
    };
    let saved_now = keys.any() && keystore::save(&keys).is_ok();
    let store_loaded = stored.is_some() || saved_now;
    let mut message = String::new();
    if saved_now && (env1.is_some() || env2.is_some()) {
        let removed1 = env1.is_some() && delete_user_env(keystore::KEY1);
        let removed2 = env2.is_some() && delete_user_env(keystore::KEY2);
        if removed1 || removed2 {
            message =
                "Ключи перенесены в зашифрованное хранилище и удалены из переменных окружения."
                    .to_string();
        }
    } else if !store_loaded && keys.any() {
        message = "Не удалось сохранить ключи в зашифрованное хранилище — используются переменные окружения."
            .to_string();
    }
    (key1, key2, store_loaded, message)
}

/// Removes a plain-text user environment variable after the key has been moved into the encrypted store.
fn delete_user_env(name: &str) -> bool {
    matches!(
        hidden("reg")
            .args(["delete", "HKCU\\Environment", "/v", name, "/f"])
            .output(),
        Ok(o) if o.status.success()
    )
}

fn print_status(root: &Path, server: &Option<PathBuf>, log: &Path) {
    let stored = keystore::load();
    let key1 = stored
        .as_ref()
        .and_then(|k| k.key1.clone())
        .or_else(|| env_key(keystore::KEY1));
    let key2 = stored
        .as_ref()
        .and_then(|k| k.key2.clone())
        .or_else(|| env_key(keystore::KEY2));
    println!("gigachat-manager {}", env!("CARGO_PKG_VERSION"));
    println!("Проект: {}", root.display());
    match server {
        Some(p) => println!("Сервер: {}", p.display()),
        None => println!("Сервер: не найден (соберите `cargo build --release`)"),
    }
    println!("Порт 8790: {}", dot(health(PORT_1)));
    println!("Порт 8791: {}", dot(health(PORT_2)));
    println!("Ключ 1 (GIGACHAT_AUTH_KEY): {}", key_state(&key1));
    println!("Ключ 2 (GIGACHAT_AUTH_KEY_2): {}", key_state(&key2));
    println!(
        "Хранилище ключей: {}",
        if stored.is_some() {
            "зашифровано (DPAPI)"
        } else {
            "не создано — ключи из переменных окружения"
        }
    );
    println!("Лог: {}", log.display());
}

fn env_key(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The project directory when the manager sits in target\release or target\debug.
fn project_root(exe_dir: &Path) -> PathBuf {
    let profile = exe_dir.file_name().and_then(|n| n.to_str());
    if matches!(profile, Some("release") | Some("debug")) {
        if let Some(target) = exe_dir.parent() {
            if target.file_name().and_then(|n| n.to_str()) == Some("target") {
                if let Some(root) = target.parent() {
                    return root.to_path_buf();
                }
            }
        }
    }
    exe_dir.to_path_buf()
}

fn find_server(exe_dir: &Path) -> Option<PathBuf> {
    let name = "gigachat-openai.exe";
    let mut candidates = vec![exe_dir.join(name)];
    if let Some(parent) = exe_dir.parent() {
        candidates.push(parent.join("release").join(name));
        candidates.push(parent.join("debug").join(name));
    }
    candidates.into_iter().find(|p| p.exists())
}

/// A console window must not flash for helper processes (or for the server itself).
fn hidden<P: AsRef<std::ffi::OsStr>>(program: P) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

#[cfg(windows)]
fn set_utf8_console() {
    extern "system" {
        fn SetConsoleOutputCP(cp: u32) -> i32;
        fn SetConsoleCP(cp: u32) -> i32;
    }
    // So Russian labels are not turned into mojibake by the OEM code page.
    unsafe {
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
    }
}

#[cfg(not(windows))]
fn set_utf8_console() {}

impl App {
    fn refresh(&mut self) {
        self.status1 = health(PORT_1);
        self.status2 = health(PORT_2);
    }

    fn tick(&mut self) -> bool {
        let (a, b) = (self.status1, self.status2);
        self.refresh();
        a != self.status1 || b != self.status2
    }

    fn start(&mut self) -> String {
        if self.status1 || self.status2 {
            return "Сервер уже запущен.".to_string();
        }
        let Some(server) = self.server.clone() else {
            return "Сервер не найден: соберите `cargo build --release --features manager`."
                .to_string();
        };
        if self.key1.is_none() && self.key2.is_none() {
            return "Нет ключей: сначала «Задать ключ».".to_string();
        }
        if let Some(dir) = self.log.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let log = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.log)
        {
            Ok(f) => f,
            Err(e) => return format!("Не удалось открыть лог {}: {e}", self.log.display()),
        };
        let log_err = match log.try_clone() {
            Ok(f) => f,
            Err(e) => return format!("Лог: {e}"),
        };
        let mut cmd = hidden(&server);
        cmd.current_dir(&self.root)
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        if let Some(k) = &self.key1 {
            cmd.env("GIGACHAT_AUTH_KEY", k);
        }
        if let Some(k) = &self.key2 {
            cmd.env("GIGACHAT_AUTH_KEY_2", k);
        }
        if let Err(e) = cmd.spawn() {
            return format!("Не удалось запустить {}: {e}", server.display());
        }
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh();
            if self.status1 || self.status2 {
                break;
            }
        }
        if self.status1 || self.status2 {
            "Сервер запущен.".to_string()
        } else {
            "Процесс запущен, но порты не отвечают — откройте лог.".to_string()
        }
    }

    fn stop(&mut self) -> String {
        let killed = matches!(
            hidden("taskkill").args(["/IM", "gigachat-openai.exe", "/F"]).output(),
            Ok(o) if o.status.success()
        );
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh();
            if !self.status1 && !self.status2 {
                break;
            }
        }
        if killed || (!self.status1 && !self.status2) {
            "Сервер остановлен.".to_string()
        } else {
            "Не удалось остановить сервер: проверьте процесс gigachat-openai.exe.".to_string()
        }
    }

    fn restart(&mut self) -> String {
        self.stop();
        std::thread::sleep(Duration::from_millis(300));
        self.start()
    }

    fn test(&mut self) -> String {
        self.refresh();
        let s1 = if self.status1 {
            "8790: OK"
        } else {
            "8790: нет ответа"
        };
        let s2 = if self.status2 {
            "8791: OK"
        } else {
            "8791: нет ответа"
        };
        format!("Связь: {s1}; {s2}")
    }

    fn act(&mut self) -> bool {
        match self.sel {
            0 => self.message = self.start(),
            1 => self.message = self.stop(),
            2 => self.message = self.restart(),
            3 => self.message = self.test(),
            4 => {
                self.screen = Screen::Log { scroll: 0 };
                self.message.clear();
            }
            5 => {
                self.screen = Screen::KeyInput {
                    which: 1,
                    buf: String::new(),
                };
                self.message.clear();
            }
            6 => {
                open_path(&self.root);
                self.message = "Открываю папку проекта.".to_string();
            }
            7 => {
                open_path(&self.root.join("README.md"));
                self.message = "Открываю README.".to_string();
            }
            8 => return true,
            _ => {}
        }
        false
    }

    fn save_key(&mut self, which: usize, key: &str) -> String {
        let name = if which == 1 {
            keystore::KEY1
        } else {
            keystore::KEY2
        };
        let previous = if which == 1 {
            self.key1.clone()
        } else {
            self.key2.clone()
        };
        if which == 1 {
            self.key1 = Some(key.to_string());
        } else {
            self.key2 = Some(key.to_string());
        }
        let keys = keystore::Keys {
            key1: self.key1.clone(),
            key2: self.key2.clone(),
        };
        match keystore::save(&keys) {
            Ok(()) => {
                self.store_loaded = true;
                format!("{name} сохранён в зашифрованное хранилище (DPAPI).")
            }
            Err(e) => {
                if which == 1 {
                    self.key1 = previous;
                } else {
                    self.key2 = previous;
                }
                format!("Не удалось сохранить {name}: {e}")
            }
        }
    }

    fn read_log(&self) -> Vec<String> {
        let Ok(f) = File::open(&self.log) else {
            return vec!["(лог пуст: сервер ещё не запускался этой панелью)".to_string()];
        };
        let mut reader = BufReader::new(f);
        let mut lines = Vec::new();
        let mut buf = Vec::new();
        // Bytes + lossy conversion: a log line that is not UTF-8 must not hide the rest of the log.
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => lines.push(
                    String::from_utf8_lossy(&buf)
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                ),
            }
        }
        lines
    }

    fn log_len(&self) -> usize {
        self.read_log().len()
    }
}

fn health(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(600)));
    if s.write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 512];
    let n = s.read(&mut buf).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    text.starts_with("HTTP/1.1 200") && text.contains("\"ok\":true")
}

fn open_path(path: &Path) {
    if path.is_dir() {
        let _ = hidden("explorer").arg(path).spawn();
    } else {
        let _ = hidden("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn();
    }
}

fn run(mut app: App) -> io::Result<()> {
    let mut out = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(out, EnterAlternateScreen, Hide, EnableBracketedPaste)?;
    let mut dirty = true;
    let result = loop {
        if dirty {
            if let Err(e) = draw(&app, &mut out) {
                break Err(e);
            }
            dirty = false;
        }
        if event::poll(Duration::from_millis(800))? {
            match event::read()? {
                Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if handle_key(&mut app, k) {
                        break Ok(());
                    }
                    dirty = true;
                }
                Event::Paste(text) => {
                    handle_paste(&mut app, &text);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        } else if matches!(app.screen, Screen::Main) && app.tick() {
            dirty = true;
        }
    };
    execute!(out, DisableBracketedPaste, LeaveAlternateScreen, Show)?;
    terminal::disable_raw_mode()?;
    result
}

fn handle_key(app: &mut App, k: KeyEvent) -> bool {
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        return true;
    }
    let screen = app.screen.clone();
    match screen {
        Screen::Main => match k.code {
            // Only `q` quits: a stray Esc (for example, the first byte of an arrow-key sequence) must not close
            // the panel by accident.
            KeyCode::Char('q') => return true,
            KeyCode::Up | KeyCode::Char('k') => app.sel = app.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => app.sel = (app.sel + 1).min(MENU.len() - 1),
            KeyCode::Char('r') => {
                app.refresh();
                app.message = app.test();
            }
            KeyCode::Enter => return app.act(),
            _ => {}
        },
        Screen::Log { scroll } => {
            let page = terminal::size()
                .map(|(_, h)| (h as usize).saturating_sub(4))
                .unwrap_or(20);
            let max = app.log_len().saturating_sub(page);
            let mut sc = scroll.min(max);
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => sc = sc.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => sc = (sc + 1).min(max),
                KeyCode::PageUp => sc = sc.saturating_sub(page),
                KeyCode::PageDown => sc = (sc + page).min(max),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => {
                    app.screen = Screen::Main;
                    return false;
                }
                _ => {}
            }
            app.screen = Screen::Log { scroll: sc };
        }
        Screen::KeyInput { which, buf } => {
            let mut which = which;
            let mut buf = buf;
            match k.code {
                KeyCode::Esc => {
                    app.screen = Screen::Main;
                    app.message = "Ввод ключа отменён.".to_string();
                    return false;
                }
                KeyCode::Tab => which = if which == 1 { 2 } else { 1 },
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Enter => {
                    if buf.trim().is_empty() {
                        app.screen = Screen::Main;
                        app.message = "Ключ не задан.".to_string();
                    } else {
                        let msg = app.save_key(which, buf.trim());
                        app.screen = Screen::Main;
                        app.message = msg;
                    }
                    return false;
                }
                KeyCode::Char(c) if !c.is_control() => buf.push(c),
                _ => {}
            }
            app.screen = Screen::KeyInput { which, buf };
        }
    }
    false
}

fn handle_paste(app: &mut App, text: &str) {
    if let Screen::KeyInput { which, buf } = app.screen.clone() {
        let mut buf = buf;
        buf.extend(
            text.chars()
                .filter(|c| !c.is_control() && !c.is_whitespace()),
        );
        app.screen = Screen::KeyInput { which, buf };
    }
}

fn draw(app: &App, out: &mut impl Write) -> io::Result<()> {
    let (w, h) = terminal::size()?;
    let lines = match app.screen {
        Screen::Main => main_lines(app, w),
        Screen::Log { scroll } => log_lines(app, w, h, scroll),
        Screen::KeyInput { which, ref buf } => key_lines(app, w, which, buf),
    };
    queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
    for (i, line) in lines.iter().take(h as usize).enumerate() {
        queue!(out, MoveTo(0, i as u16))?;
        if line.reverse {
            queue!(out, SetAttribute(Attribute::Reverse))?;
        }
        if line.bold {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        queue!(
            out,
            SetForegroundColor(line.color),
            Print(fit(&line.text, w)),
            ResetColor,
            SetAttribute(Attribute::Reset)
        )?;
    }
    out.flush()
}

fn main_lines(app: &App, w: u16) -> Vec<Line> {
    let mut v = Vec::new();
    v.push(Line::title(format!(
        " gigachat-openai · панель управления {}",
        env!("CARGO_PKG_VERSION")
    )));
    v.push(Line::plain(format!(" Проект: {}", app.root.display())));
    v.push(Line::plain(sep(w)));
    v.push(Line::colored(
        format!(" Порт 8790: {}", dot(app.status1)),
        if app.status1 {
            Color::Green
        } else {
            Color::DarkGrey
        },
    ));
    v.push(Line::colored(
        format!(" Порт 8791: {}", dot(app.status2)),
        if app.status2 {
            Color::Green
        } else {
            Color::DarkGrey
        },
    ));
    v.push(Line::plain(format!(
        " Ключ 1 (GIGACHAT_AUTH_KEY): {}",
        key_state(&app.key1)
    )));
    v.push(Line::plain(format!(
        " Ключ 2 (GIGACHAT_AUTH_KEY_2): {}",
        key_state(&app.key2)
    )));
    v.push(Line::plain(format!(
        " Хранилище ключей: {}",
        if app.store_loaded {
            "зашифровано (DPAPI)"
        } else {
            "не создано — ключи из переменных окружения"
        }
    )));
    if app.server.is_none() {
        v.push(Line::colored(
            " Сервер не найден: соберите `cargo build --release --features manager`.",
            Color::Red,
        ));
    } else if app.key1.is_none() && app.key2.is_none() {
        v.push(Line::colored(
            " Ключи не заданы — сервер не запустится.",
            Color::Yellow,
        ));
    }
    v.push(Line::plain(sep(w)));
    for (i, label) in MENU.iter().enumerate() {
        let text = format!(" {} {}", if i == app.sel { "▶" } else { " " }, label);
        v.push(if i == app.sel {
            Line::selected(text)
        } else {
            Line::plain(text)
        });
    }
    v.push(Line::plain(sep(w)));
    if app.message.is_empty() {
        v.push(Line::plain(""));
    } else {
        v.push(Line::colored(format!(" {}", app.message), Color::Yellow));
    }
    v.push(Line::dim(
        " ↑/↓ — выбор   Enter — выполнить   r — обновить   q — выход",
    ));
    v
}

fn log_lines(app: &App, w: u16, h: u16, scroll: usize) -> Vec<Line> {
    let mut v = Vec::new();
    v.push(Line::title(" Лог сервера"));
    v.push(Line::plain(format!(" {}", app.log.display())));
    v.push(Line::plain(sep(w)));
    let all = app.read_log();
    let visible = (h as usize).saturating_sub(4);
    let start = scroll.min(all.len().saturating_sub(visible));
    for line in all.iter().skip(start).take(visible) {
        v.push(Line::plain(format!(" {}", line)));
    }
    v.push(Line::plain(sep(w)));
    v.push(Line::dim(format!(
        " {} строк · ↑/↓/PgUp/PgDn — прокрутка · Esc — назад",
        all.len()
    )));
    v
}

fn key_lines(app: &App, w: u16, which: usize, buf: &str) -> Vec<Line> {
    let name = if which == 1 {
        "GIGACHAT_AUTH_KEY"
    } else {
        "GIGACHAT_AUTH_KEY_2"
    };
    let mut v = Vec::new();
    v.push(Line::title(format!(" Задать ключ: {name}")));
    v.push(Line::plain(sep(w)));
    v.push(Line::plain(format!(
        " Сейчас: {}",
        key_state(if which == 1 { &app.key1 } else { &app.key2 })
    )));
    v.push(Line::plain(""));
    v.push(Line::plain(" Вставьте или введите ключ (ввод скрыт):"));
    v.push(Line::plain(format!(" {}", "*".repeat(buf.chars().count()))));
    v.push(Line::plain(""));
    v.push(Line::dim(
        " Enter — сохранить · Tab — другой ключ · Esc — отмена",
    ));
    v
}

fn dot(ok: bool) -> &'static str {
    if ok {
        "● работает"
    } else {
        "○ остановлен"
    }
}

fn key_state(k: &Option<String>) -> String {
    match k {
        Some(s) => format!("задан ({} симв.)", s.chars().count()),
        None => "не задан".to_string(),
    }
}

fn sep(w: u16) -> String {
    "─".repeat(w as usize)
}

fn fit(s: &str, w: u16) -> String {
    let max = w as usize;
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}
