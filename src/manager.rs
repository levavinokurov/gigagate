// The terminal panel of gigagate. It is built into the same executable: run it without arguments to open
// the panel, or with --server to start the server in the background (autostart, and the panel itself).
//
// Everything is done with a menu (arrows/WASD + Enter); there is no command syntax to remember.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::keystore;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};

const PORT_BASE: u16 = 8790;

/// The default port of a key slot (1-based): slot 1 → 8790, slot 2 → 8791, … slot 10 → 8799.
fn port_of(slot: usize) -> u16 {
    PORT_BASE + slot as u16 - 1
}

const MENU: [&str; 10] = [
    "Запустить сервер",
    "Остановить сервер",
    "Перезапустить",
    "Проверить связь",
    "Показать лог",
    "Задать ключ",
    "Автозапуск: включить/выключить",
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
    exe: PathBuf,
    log: PathBuf,
    screen: Screen,
    sel: usize,
    message: String,
    keys: keystore::Keys,
    store_loaded: bool,
    autostart: bool,
    status: Vec<bool>,
}

#[derive(Clone, PartialEq, Eq)]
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

pub fn is_manager_mode(args: &[String]) -> bool {
    args.is_empty()
        || args.iter().any(|a| {
            matches!(
                a.as_str(),
                "--manager"
                    | "--status"
                    | "--start"
                    | "--stop"
                    | "--restart"
                    | "--migrate"
                    | "--autostart-on"
                    | "--autostart-off"
            )
        })
}

pub fn run(args: &[String]) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
    let root = project_root(&exe_dir);
    let log = root.join("target").join("server.log");
    if args.iter().any(|a| a == "--status") {
        print_status(&root, &exe, &log);
        return Ok(());
    }
    if args.iter().any(|a| a == "--migrate") {
        let (keys, store_loaded, message) = load_keys();
        for slot in 1..=keystore::MAX_KEYS {
            if keys.get(slot).is_some() {
                println!(
                    "Ключ {slot} ({}): {}",
                    keystore::env_name(slot),
                    key_state(keys.get(slot))
                );
            }
        }
        println!("Ключей: {} из {}", keys.count(), keystore::MAX_KEYS);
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
    if args
        .iter()
        .any(|a| a == "--autostart-on" || a == "--autostart-off")
    {
        let enable = args.iter().any(|a| a == "--autostart-on");
        match set_autostart(enable, &exe) {
            Ok(()) => println!(
                "Автозапуск {}.",
                if enable {
                    "включён"
                } else {
                    "выключен"
                }
            ),
            Err(e) => {
                eprintln!("Автозапуск: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    let mut app = make_app(root, exe, log);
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
    run_tui(app)
}

fn make_app(root: PathBuf, exe: PathBuf, log: PathBuf) -> App {
    let (keys, store_loaded, message) = load_keys();
    // First run on a new device: no keys and no message from the store — put the cursor on «Задать ключ»
    // so the program is usable at once, without hunting through the menu.
    let fresh = !keys.any() && message.is_empty();
    App {
        root,
        exe,
        log,
        screen: Screen::Main,
        sel: if fresh { 5 } else { 0 },
        message: if fresh {
            "Ключей пока нет — выберите «Задать ключ» и вставьте ключ из личного кабинета GigaChat."
                .to_string()
        } else {
            message
        },
        keys,
        store_loaded,
        autostart: autostart_enabled(),
        // Ports are probed by the panel's background thread after the first frame is on screen, so
        // the interface appears at once instead of waiting for ten connection timeouts.
        status: vec![false; keystore::MAX_KEYS],
    }
}

const RUN_KEY: &str = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_NAME: &str = "gigagate";

fn autostart_enabled() -> bool {
    matches!(
        hidden("reg").args(["query", RUN_KEY, "/v", RUN_NAME]).output(),
        Ok(o) if o.status.success()
    )
}

fn set_autostart(enabled: bool, exe: &Path) -> Result<(), String> {
    if enabled {
        // The path goes into a PowerShell single-quoted string: a quote in it must be doubled.
        let exe_ps = exe.display().to_string().replace('\'', "''");
        let value = format!(
            "powershell.exe -WindowStyle Hidden -Command \"Start-Process '{exe_ps}' -ArgumentList '--server' -WindowStyle Hidden\""
        );
        let out = hidden("reg")
            .args([
                "add",
                RUN_KEY,
                "/v",
                RUN_NAME,
                "/t",
                "REG_SZ",
                "/d",
                value.as_str(),
                "/f",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err("reg add не сработал".to_string())
        }
    } else {
        let out = hidden("reg")
            .args(["delete", RUN_KEY, "/v", RUN_NAME, "/f"])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() || !autostart_enabled() {
            Ok(())
        } else {
            Err("reg delete не сработал".to_string())
        }
    }
}

/// Merges the encrypted store with the environment keys: a variable that is set is the user's latest word, so it
/// replaces the stored value of its slot, is saved into the store and then removed from the environment.
fn load_keys() -> (keystore::Keys, bool, String) {
    let stored = keystore::load();
    let mut keys = stored.clone().unwrap_or_default();
    let mut from_env: Vec<String> = Vec::new();
    for slot in 1..=keystore::MAX_KEYS {
        let name = keystore::env_name(slot);
        if let Some(v) = env_key(&name) {
            keys.set(slot, Some(v));
            from_env.push(name);
        }
    }
    let saved_now = keys.any() && keystore::save(&keys).is_ok();
    let store_loaded = stored.is_some() || saved_now;
    let mut message = String::new();
    if saved_now && !from_env.is_empty() {
        let mut removed = false;
        for name in &from_env {
            removed |= delete_user_env(name);
        }
        if removed {
            message =
                "Ключи перенесены в зашифрованное хранилище и удалены из переменных окружения."
                    .to_string();
        }
    } else if !store_loaded && keys.any() {
        message = "Не удалось сохранить ключи в зашифрованное хранилище — используются переменные окружения."
            .to_string();
    }
    (keys, store_loaded, message)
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

fn print_status(root: &Path, exe: &Path, log: &Path) {
    let stored = keystore::load();
    let mut keys = stored.clone().unwrap_or_default();
    for slot in 1..=keystore::MAX_KEYS {
        if keys.get(slot).is_none() {
            if let Some(v) = env_key(&keystore::env_name(slot)) {
                keys.set(slot, Some(v));
            }
        }
    }
    println!("gigagate {}", env!("CARGO_PKG_VERSION"));
    println!("Проект: {}", root.display());
    println!("Программа: {}", exe.display());
    let alive = probe_all();
    for slot in 1..=keystore::MAX_KEYS {
        let alive = alive[slot - 1];
        if keys.get(slot).is_some() || alive || slot <= 2 {
            println!("Порт {}: {}", port_of(slot), dot(alive));
        }
    }
    for slot in 1..=keystore::MAX_KEYS {
        if keys.get(slot).is_some() {
            println!(
                "Ключ {slot} ({}): {}",
                keystore::env_name(slot),
                key_state(keys.get(slot))
            );
        }
    }
    println!("Ключей: {} из {}", keys.count(), keystore::MAX_KEYS);
    println!(
        "Хранилище ключей: {}",
        if stored.is_some() {
            "зашифровано (DPAPI)"
        } else {
            "не создано — ключи из переменных окружения"
        }
    );
    println!(
        "Автозапуск: {}",
        if autostart_enabled() {
            "включён"
        } else {
            "выключен"
        }
    );
    println!("Лог: {}", log.display());
}

fn env_key(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The project directory when the program sits in target\release, target\debug or dist.
///
/// `dist` is only treated as a build folder when its parent really looks like the project root
/// (has Cargo.toml or README.md): a standalone copy of the exe in some arbitrary dist\ keeps
/// working next to its own files.
pub(crate) fn project_root(exe_dir: &Path) -> PathBuf {
    let dir_name = exe_dir.file_name().and_then(|n| n.to_str());
    let candidate = match dir_name {
        Some("release") | Some("debug") => exe_dir
            .parent()
            .filter(|t| t.file_name().and_then(|n| n.to_str()) == Some("target"))
            .and_then(|t| t.parent()),
        Some("dist") => exe_dir.parent(),
        _ => None,
    };
    if let Some(root) = candidate {
        if root.join("Cargo.toml").is_file() || root.join("README.md").is_file() {
            return root.to_path_buf();
        }
    }
    exe_dir.to_path_buf()
}

/// The file where the server writes its PID, so the panel can stop exactly that process.
pub(crate) fn pid_path(root: &Path) -> PathBuf {
    root.join("target").join("server.pid")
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
pub(crate) fn set_utf8_console() {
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
pub(crate) fn set_utf8_console() {}

impl App {
    /// Synchronous probe of all ports (used by the start/stop/test actions). Checks run in parallel:
    /// on Windows a connection to a closed localhost port waits for the timeout, so ten ports one after
    /// another took up to 4 seconds.
    fn refresh(&mut self) {
        self.status = probe_all();
    }

    fn any_running(&self) -> bool {
        self.status.iter().any(|s| *s)
    }

    fn start(&mut self) -> String {
        if self.any_running() {
            return "Сервер уже запущен.".to_string();
        }
        if !self.keys.any() {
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
        let mut cmd = hidden(&self.exe);
        cmd.arg("--server")
            .current_dir(&self.root)
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        // All configured keys go to the server as its plain environment fallback; the server reads its store too.
        for slot in 1..=keystore::MAX_KEYS {
            if let Some(k) = self.keys.get(slot) {
                cmd.env(keystore::env_name(slot), k);
            }
        }
        if let Err(e) = cmd.spawn() {
            return format!("Не удалось запустить {}: {e}", self.exe.display());
        }
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh();
            if self.any_running() {
                break;
            }
        }
        if self.any_running() {
            "Сервер запущен.".to_string()
        } else {
            "Процесс запущен, но порты не отвечают — откройте лог.".to_string()
        }
    }

    fn stop(&mut self) -> String {
        self.refresh();
        if !self.any_running() {
            let _ = fs::remove_file(pid_path(&self.root));
            return "Сервер уже остановлен.".to_string();
        }
        let Some(pid) = self.read_pid() else {
            return "Не удалось найти PID сервера (нет target\\server.pid).".to_string();
        };
        let pid_s = pid.to_string();
        let killed = matches!(
            hidden("taskkill")
                .args(["/PID", pid_s.as_str(), "/F"])
                .output(),
            Ok(o) if o.status.success()
        );
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh();
            if !self.any_running() {
                break;
            }
        }
        if !self.any_running() {
            let _ = fs::remove_file(pid_path(&self.root));
            "Сервер остановлен.".to_string()
        } else if killed {
            "Сервер остановлен, но порты ещё отвечают.".to_string()
        } else {
            format!("Не удалось остановить сервер (PID {pid}).")
        }
    }

    fn read_pid(&self) -> Option<u32> {
        std::fs::read_to_string(pid_path(&self.root))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn restart(&mut self) -> String {
        self.stop();
        std::thread::sleep(Duration::from_millis(300));
        self.start()
    }

    fn test(&mut self) -> String {
        self.refresh();
        let mut parts = Vec::new();
        for slot in 1..=keystore::MAX_KEYS {
            if self.keys.get(slot).is_some() || self.status[slot - 1] {
                parts.push(format!(
                    "{}: {}",
                    port_of(slot),
                    if self.status[slot - 1] {
                        "OK"
                    } else {
                        "нет ответа"
                    }
                ));
            }
        }
        if parts.is_empty() {
            return "Связь: ключей нет, порты не отвечают".to_string();
        }
        format!("Связь: {}", parts.join("; "))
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
                let enable = !self.autostart;
                match set_autostart(enable, &self.exe) {
                    Ok(()) => {
                        self.autostart = autostart_enabled();
                        self.message = if self.autostart {
                            "Автозапуск включён.".to_string()
                        } else {
                            "Автозапуск выключен.".to_string()
                        };
                    }
                    Err(e) => self.message = format!("Автозапуск: {e}"),
                }
            }
            7 => {
                self.message = if open_path(&self.root) {
                    "Открываю папку проекта.".to_string()
                } else {
                    format!("Папка не найдена: {}", self.root.display())
                };
            }
            8 => {
                // The README lives in the project folder, or next to the exe when the program is copied
                // alone to another device; a missing file must not pop up a Windows error.
                let readme = readme_path(&self.root, &self.exe);
                self.message = match readme {
                    Some(p) if open_path(&p) => "Открываю README.".to_string(),
                    _ => {
                        open_path(&self.root);
                        "README.md не найден — открыл папку программы.".to_string()
                    }
                };
            }
            9 => return true,
            _ => {}
        }
        false
    }

    fn save_key(&mut self, which: usize, key: &str) -> String {
        let name = keystore::env_name(which);
        let previous = self.keys.get(which).map(String::from);
        self.keys.set(which, Some(key.to_string()));
        match keystore::save(&self.keys) {
            Ok(()) => {
                self.store_loaded = true;
                format!("Ключ {which} ({name}) сохранён в зашифрованное хранилище (DPAPI).")
            }
            Err(e) => {
                self.keys.set(which, previous);
                format!("Не удалось сохранить {name}: {e}")
            }
        }
    }

    /// Removes the key of a slot from the encrypted store (Delete in the key input screen).
    fn delete_key(&mut self, which: usize) -> String {
        let name = keystore::env_name(which);
        if self.keys.get(which).is_none() {
            return format!("Ключ {which} и так не задан.");
        }
        let previous = self.keys.get(which).map(String::from);
        self.keys.set(which, None);
        match keystore::save(&self.keys) {
            Ok(()) => {
                self.store_loaded = true;
                format!("Ключ {which} ({name}) удалён из хранилища.")
            }
            Err(e) => {
                self.keys.set(which, previous);
                format!("Не удалось удалить {name}: {e}")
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

/// Probes all key ports at once, so the slowest check (a closed port on Windows waits for its timeout)
/// sets the total time instead of the sum of ten checks.
fn probe_all() -> Vec<bool> {
    let handles: Vec<_> = (1..=keystore::MAX_KEYS)
        .map(|slot| std::thread::spawn(move || health(port_of(slot))))
        .collect();
    handles
        .into_iter()
        .map(|h| h.join().unwrap_or(false))
        .collect()
}

fn health(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    // Localhost answers in under a millisecond; a short timeout keeps a closed port cheap.
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(150)) else {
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

/// The README to open: in the project folder first, then next to the exe (a copy on another device).
fn readme_path(root: &Path, exe: &Path) -> Option<PathBuf> {
    let exe_dir = exe.parent().unwrap_or(root);
    [root.join("README.md"), exe_dir.join("README.md")]
        .into_iter()
        .find(|p| p.is_file())
}

/// Opens a file or a folder with the shell. Returns false when the path does not exist (nothing is spawned, so
/// Windows does not show its own «cannot find…» dialog).
fn open_path(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    if path.is_dir() {
        let _ = hidden("explorer").arg(path).spawn();
    } else {
        let _ = hidden("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn();
    }
    true
}

fn run_tui(mut app: App) -> io::Result<()> {
    let mut out = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(
        out,
        EnterAlternateScreen,
        Clear(ClearType::All),
        Hide,
        EnableBracketedPaste
    )?;
    // The last frame on screen: the next frame redraws only the lines that changed, so moving the
    // selection does not clear and repaint the whole screen (that was the flicker).
    let mut shown: Vec<Line> = Vec::new();
    let mut shown_width = 0u16;
    // Port status is probed in the background: the UI loop never blocks on a TCP timeout, so keys
    // pressed right after launch are handled and drawn at once.
    let (probe_tx, probe_rx) = std::sync::mpsc::channel::<Vec<bool>>();
    std::thread::spawn(move || loop {
        if probe_tx.send(probe_all()).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(700));
    });
    let mut dirty = true;
    let result = loop {
        let mut latest = None;
        while let Ok(status) = probe_rx.try_recv() {
            latest = Some(status);
        }
        if let Some(status) = latest {
            if status != app.status {
                app.status = status;
                dirty = true;
            }
        }
        if dirty {
            if let Err(e) = draw(&app, &mut out, &mut shown, &mut shown_width) {
                break Err(e);
            }
            dirty = false;
        }
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if handle_key(&mut app, k) {
                        break Ok(());
                    }
                    // An action (start/stop/test) refreshes the status itself; drop probes that were
                    // taken before it so they cannot flash the old state back.
                    while probe_rx.try_recv().is_ok() {}
                    dirty = true;
                }
                Event::Paste(text) => {
                    handle_paste(&mut app, &text);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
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
        Screen::Main => {
            let key = match k.code {
                KeyCode::Char(c) => KeyCode::Char(canonical(c)),
                other => other,
            };
            match key {
                // Only `q` quits: a stray Esc (for example, the first byte of an arrow-key sequence) must not
                // close the panel by accident.
                KeyCode::Char('q') => return true,
                KeyCode::Up | KeyCode::Char('w') | KeyCode::Char('k') => {
                    app.sel = app.sel.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('s') | KeyCode::Char('j') => {
                    app.sel = (app.sel + 1).min(MENU.len() - 1)
                }
                KeyCode::Char('r') => {
                    app.refresh();
                    app.message = app.test();
                }
                KeyCode::Enter | KeyCode::Char('d') => return app.act(),
                KeyCode::Char('a') | KeyCode::Esc => {}
                _ => {}
            }
        }
        Screen::Log { scroll } => {
            let page = terminal::size()
                .map(|(_, h)| (h as usize).saturating_sub(4))
                .unwrap_or(20);
            let max = app.log_len().saturating_sub(page);
            let mut sc = scroll.min(max);
            let key = match k.code {
                KeyCode::Char(c) => KeyCode::Char(canonical(c)),
                other => other,
            };
            match key {
                KeyCode::Up | KeyCode::Char('w') | KeyCode::Char('k') => sc = sc.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('s') | KeyCode::Char('j') => sc = (sc + 1).min(max),
                KeyCode::PageUp => sc = sc.saturating_sub(page),
                KeyCode::PageDown | KeyCode::Char('d') => sc = (sc + page).min(max),
                // A goes back like Esc everywhere (the main menu promises "A or Esc — back");
                // page-up stays on PgUp.
                KeyCode::Esc | KeyCode::Char('a') | KeyCode::Char('q') | KeyCode::Backspace => {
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
                KeyCode::Delete => {
                    let msg = app.delete_key(which);
                    app.screen = Screen::Main;
                    app.message = msg;
                    return false;
                }
                KeyCode::Tab => {
                    which = if which >= keystore::MAX_KEYS {
                        1
                    } else {
                        which + 1
                    }
                }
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

fn draw(
    app: &App,
    out: &mut impl Write,
    shown: &mut Vec<Line>,
    shown_width: &mut u16,
) -> io::Result<()> {
    let (w, h) = terminal::size()?;
    let lines = match app.screen {
        Screen::Main => main_lines(app, w),
        Screen::Log { scroll } => log_lines(app, w, h, scroll),
        Screen::KeyInput { which, ref buf } => key_lines(app, w, which, buf),
    };
    let rows = h as usize;
    // A new width (or the first frame) invalidates every line: the saved text may be cut differently.
    if w != *shown_width {
        shown.clear();
        *shown_width = w;
    }
    // Everything goes into one buffer and is written at once: the terminal never shows a half-drawn frame.
    let mut buf: Vec<u8> = Vec::new();
    for i in 0..rows {
        let new = lines.get(i);
        if new == shown.get(i) {
            continue;
        }
        queue!(buf, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
        if let Some(line) = new {
            if line.reverse {
                queue!(buf, SetAttribute(Attribute::Reverse))?;
            }
            if line.bold {
                queue!(buf, SetAttribute(Attribute::Bold))?;
            }
            queue!(
                buf,
                SetForegroundColor(line.color),
                Print(fit(&line.text, w)),
                ResetColor,
                SetAttribute(Attribute::Reset)
            )?;
        }
    }
    *shown = lines.into_iter().take(rows).collect();
    out.write_all(&buf)?;
    out.flush()
}

fn main_lines(app: &App, w: u16) -> Vec<Line> {
    let mut v = Vec::new();
    v.push(Line::title(format!(
        " gigagate · панель управления {}",
        env!("CARGO_PKG_VERSION")
    )));
    v.push(Line::plain(format!(" Проект: {}", app.root.display())));
    v.push(Line::plain(sep(w)));
    let running: Vec<String> = (1..=keystore::MAX_KEYS)
        .filter(|&slot| app.status[slot - 1])
        .map(|slot| port_of(slot).to_string())
        .collect();
    if running.is_empty() {
        v.push(Line::colored(" Сервер: ○ остановлен", Color::DarkGrey));
    } else {
        v.push(Line::colored(
            format!(" Сервер: ● работает (порты {})", running.join(", ")),
            Color::Green,
        ));
    }
    if app.keys.any() {
        v.push(Line::plain(format!(
            " Ключи ({} из {}):",
            app.keys.count(),
            keystore::MAX_KEYS
        )));
        for slot in 1..=keystore::MAX_KEYS {
            if app.keys.get(slot).is_some() {
                v.push(Line::plain(format!(
                    "  Ключ {slot} ({}): {}",
                    keystore::env_name(slot),
                    key_state(app.keys.get(slot))
                )));
            }
        }
    } else {
        v.push(Line::colored(
            " Ключи не заданы — сервер не запустится.",
            Color::Yellow,
        ));
    }
    v.push(Line::plain(format!(
        " Хранилище ключей: {}",
        if app.store_loaded {
            "зашифровано (DPAPI)"
        } else {
            "не создано — ключи из переменных окружения"
        }
    )));
    v.push(Line::colored(
        format!(
            " Автозапуск: {}",
            if app.autostart {
                "включён"
            } else {
                "выключен"
            }
        ),
        if app.autostart {
            Color::Green
        } else {
            Color::DarkGrey
        },
    ));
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
        " W/S или ↑/↓ — выбор   D или Enter — выполнить   A или Esc — назад   q — выход",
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
        " {} строк · W/S или ↑/↓ — прокрутка · PgUp/PgDn — страница · A или Esc — назад",
        all.len()
    )));
    v
}

fn key_lines(app: &App, w: u16, which: usize, buf: &str) -> Vec<Line> {
    let name = keystore::env_name(which);
    let mut v = Vec::new();
    v.push(Line::title(format!(" Задать ключ {which}: {name}")));
    v.push(Line::plain(sep(w)));
    v.push(Line::plain(format!(
        " Сейчас: {}",
        key_state(app.keys.get(which))
    )));
    v.push(Line::plain(""));
    v.push(Line::plain(" Вставьте или введите ключ (ввод скрыт):"));
    v.push(Line::plain(format!(" {}", "*".repeat(buf.chars().count()))));
    v.push(Line::plain(""));
    v.push(Line::dim(format!(
        " Enter — сохранить · Tab — следующий ключ (1–{}) · Delete — удалить этот ключ · Esc — отмена",
        keystore::MAX_KEYS
    )));
    v
}

fn dot(ok: bool) -> &'static str {
    if ok {
        "● работает"
    } else {
        "○ остановлен"
    }
}

fn key_state(k: Option<&str>) -> String {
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

/// Maps the physical WASD keys to the same control letters in the Russian layout: W→ц, A→ф, S→ы, D→в
/// (also Q→й and R→к). Without this, WASD does nothing when the keyboard is switched to Russian.
fn canonical(c: char) -> char {
    let lower = c.to_lowercase().next().unwrap_or(c);
    match lower {
        'ц' => 'w',
        'ф' => 'a',
        'ы' => 's',
        'в' => 'd',
        'й' => 'q',
        'к' => 'r',
        'о' => 'j',
        'л' => 'k',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical, project_root, readme_path};
    use std::fs;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gigagate-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn project_root_skips_build_folders() {
        let base = temp_dir("root");
        fs::write(base.join("Cargo.toml"), "").unwrap();
        let dist = base.join("dist");
        let release = base.join("target").join("release");
        let debug = base.join("target").join("debug");
        fs::create_dir_all(&dist).unwrap();
        fs::create_dir_all(&release).unwrap();
        fs::create_dir_all(&debug).unwrap();
        assert_eq!(project_root(&dist), base);
        assert_eq!(project_root(&release), base);
        assert_eq!(project_root(&debug), base);
        // A plain folder next to the exe stays the project folder.
        assert_eq!(project_root(&base), base);
        // A standalone dist\ without a project (no Cargo.toml / README.md) next to it is used as is.
        let lone_base = temp_dir("lone");
        let lone = lone_base.join("dist");
        fs::create_dir_all(&lone).unwrap();
        assert_eq!(project_root(&lone), lone);
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&lone_base);
    }

    #[test]
    fn readme_is_found_in_project_or_next_to_exe() {
        let base = temp_dir("readme");
        let exe_dir = base.join("dist");
        fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.join("gigagate.exe");
        // Nothing anywhere → None (the panel opens the folder instead of spawning a missing file).
        assert_eq!(readme_path(&base, &exe), None);
        // README next to the exe only (a copy on another device without the project layout).
        fs::write(exe_dir.join("README.md"), "").unwrap();
        assert_eq!(readme_path(&base, &exe), Some(exe_dir.join("README.md")));
        // README in the project folder wins.
        fs::write(base.join("README.md"), "").unwrap();
        assert_eq!(readme_path(&base, &exe), Some(base.join("README.md")));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wasd_works_in_both_layouts() {
        for (latin, cyr) in [('w', 'ц'), ('a', 'ф'), ('s', 'ы'), ('d', 'в')] {
            assert_eq!(canonical(latin), latin);
            assert_eq!(canonical(cyr), latin);
            assert_eq!(canonical(cyr.to_uppercase().next().unwrap()), latin);
        }
        assert_eq!(canonical('й'), 'q');
        assert_eq!(canonical('к'), 'r');
        assert_eq!(canonical('x'), 'x');
    }
}
