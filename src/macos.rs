//! DeskHand for macOS.
//!
//! Same command protocol as Windows. Screenshot uses `screencapture`,
//! mouse/keyboard use CoreGraphics events (needs Accessibility permission),
//! clipboard uses pbcopy/pbpaste, and the optional HTTP transport binds only
//! to the Tailscale address. Data folder: ~/Library/Application Support/DeskHand

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ------------------------------------------------------------ CoreGraphics ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

type CGEventRef = *mut core::ffi::c_void;
type CGEventSourceRef = *mut core::ffi::c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        position: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        ...
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, keycode: u16, key_down: bool) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, len: usize, chars: *const u16);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGWarpMouseCursorPosition(position: CGPoint) -> i32;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CFRelease(cf: *const core::ffi::c_void);
    fn CGMainDisplayID() -> u32;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
}

const TAP_HID: u32 = 0;
const MOUSE_MOVED: u32 = 5;
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const LEFT_DRAGGED: u32 = 6;

fn post_mouse(kind: u32, x: f64, y: f64, button: u32) {
    unsafe {
        let e = CGEventCreateMouseEvent(std::ptr::null_mut(), kind, CGPoint { x, y }, button);
        if !e.is_null() {
            CGEventPost(TAP_HID, e);
            CFRelease(e);
        }
    }
}

fn click(x: i32, y: i32, right: bool, double: bool) {
    let (down, up, btn) = if right { (RIGHT_DOWN, RIGHT_UP, 1) } else { (LEFT_DOWN, LEFT_UP, 0) };
    post_mouse(MOUSE_MOVED, x as f64, y as f64, btn);
    std::thread::sleep(Duration::from_millis(60));
    for _ in 0..if double { 2 } else { 1 } {
        post_mouse(down, x as f64, y as f64, btn);
        std::thread::sleep(Duration::from_millis(40));
        post_mouse(up, x as f64, y as f64, btn);
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn type_text(text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    for chunk in units.chunks(16) {
        unsafe {
            for down in [true, false] {
                let e = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, down);
                if !e.is_null() {
                    CGEventKeyboardSetUnicodeString(e, chunk.len(), chunk.as_ptr());
                    CGEventPost(TAP_HID, e);
                    CFRelease(e);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn keycode(name: &str) -> Option<(u16, u64)> {
    // Returns (keycode, modifier flags to hold). Flag bits: shift 0x20000,
    // control 0x40000, option 0x80000, command 0x100000.
    let n = name.trim().to_ascii_lowercase();
    let code = match n.as_str() {
        "enter" | "return" => 36,
        "tab" => 48,
        "space" => 49,
        "backspace" | "delete" => 51,
        "esc" | "escape" => 53,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "home" => 115,
        "end" => 119,
        "pageup" | "pgup" => 116,
        "pagedown" | "pgdn" => 121,
        "a" => 0, "s" => 1, "d" => 2, "f" => 3, "h" => 4, "g" => 5, "z" => 6,
        "x" => 7, "c" => 8, "v" => 9, "b" => 11, "q" => 12, "w" => 13,
        "e" => 14, "r" => 15, "y" => 16, "t" => 17, "1" => 18, "2" => 19,
        "3" => 20, "4" => 21, "6" => 22, "5" => 23, "9" => 25, "7" => 26,
        "8" => 28, "0" => 29, "o" => 31, "u" => 32, "i" => 34, "p" => 35,
        "l" => 37, "j" => 38, "k" => 40, "n" => 45, "m" => 46,
        "f1" => 122, "f2" => 120, "f3" => 99, "f4" => 118, "f5" => 96,
        "f6" => 97, "f7" => 98, "f8" => 100, "f9" => 101, "f10" => 109,
        "f11" => 103, "f12" => 111,
        _ => return None,
    };
    Some((code, 0))
}

fn key_combo(combo: &str) -> Result<(), String> {
    let mut flags: u64 = 0;
    let mut main: Option<u16> = None;
    for part in combo.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "win" | "meta" => flags |= 0x10_0000,
            "shift" => flags |= 0x2_0000,
            "ctrl" | "control" => flags |= 0x4_0000,
            "alt" | "option" | "opt" => flags |= 0x8_0000,
            other => {
                main = Some(keycode(other).ok_or_else(|| format!("unknown key: {other}"))?.0);
            }
        }
    }
    let code = main.ok_or("no main key in combo")?;
    unsafe {
        for down in [true, false] {
            let e = CGEventCreateKeyboardEvent(std::ptr::null_mut(), code, down);
            if !e.is_null() {
                CGEventSetFlags(e, flags);
                CGEventPost(TAP_HID, e);
                CFRelease(e);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- helpers ---

fn sh(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program} failed: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(text.trim().to_string())
    }
}

fn osascript(script: &str) -> Result<String, String> {
    sh("osascript", &["-e", script])
}

fn tailscale_cmd(args: &[&str]) -> Result<String, String> {
    for exe in [
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "tailscale",
    ] {
        if let Ok(out) = sh(exe, args) {
            return Ok(out);
        }
    }
    Err("tailscale not found".into())
}

fn tailscale_ip() -> Option<String> {
    let out = tailscale_cmd(&["ip", "-4"]).ok()?;
    let ip = out.lines().next()?.trim().to_string();
    let mut parts = ip.split('.');
    if parts.next() == Some("100") {
        if let Some(second) = parts.next().and_then(|s| s.parse::<u8>().ok()) {
            if (64..128).contains(&second) {
                return Some(ip);
            }
        }
    }
    None
}

fn parse_i32(args: &[&str], i: usize) -> i32 {
    args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0)
}

// --------------------------------------------------------------- commands ---

fn execute(cmd: &str, rest: &str, outbox: &Path, id: &str) -> String {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let args: Vec<&str> = rest.lines().next().unwrap_or("").split_whitespace().collect();
    match cmd {
        "ping" => format!("OK pong pid={} os=macos", std::process::id()),
        "screenshot" => {
            let format = args.first().copied().unwrap_or("jpg").to_ascii_lowercase();
            let max_width = parse_i32(&args, 1);
            let ext = if format == "png" { "png" } else { "jpg" };
            let file = outbox.join(format!("{id}.{ext}"));
            let shot = sh("screencapture", &["-x", "-t", ext, &file.to_string_lossy()]);
            match shot {
                Ok(_) => {
                    if max_width > 0 {
                        let _ = sh("sips", &["-Z", &max_width.to_string(), &file.to_string_lossy()]);
                    }
                    let bytes = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                    let (w, h) = unsafe {
                        let d = CGMainDisplayID();
                        (CGDisplayPixelsWide(d), CGDisplayPixelsHigh(d))
                    };
                    format!("OK screenshot {}x{} bytes={} file={}", w, h, bytes, file.display())
                }
                Err(e) => format!("ERR {e} (Screen Recording permission?)"),
            }
        }
        "move" => {
            let (x, y) = (parse_i32(&args, 0), parse_i32(&args, 1));
            unsafe { CGWarpMouseCursorPosition(CGPoint { x: x as f64, y: y as f64 }) };
            format!("OK move {x} {y}")
        }
        "click" => {
            let (x, y) = (parse_i32(&args, 0), parse_i32(&args, 1));
            click(x, y, args.iter().any(|a| *a == "right"), args.iter().any(|a| *a == "double"));
            format!("OK click {x} {y}")
        }
        "drag" => {
            let (x1, y1, x2, y2) = (parse_i32(&args, 0), parse_i32(&args, 1), parse_i32(&args, 2), parse_i32(&args, 3));
            post_mouse(MOUSE_MOVED, x1 as f64, y1 as f64, 0);
            std::thread::sleep(Duration::from_millis(80));
            post_mouse(LEFT_DOWN, x1 as f64, y1 as f64, 0);
            for i in 1..=20 {
                let x = x1 + (x2 - x1) * i / 20;
                let y = y1 + (y2 - y1) * i / 20;
                post_mouse(LEFT_DRAGGED, x as f64, y as f64, 0);
                std::thread::sleep(Duration::from_millis(25));
            }
            post_mouse(LEFT_UP, x2 as f64, y2 as f64, 0);
            format!("OK drag {x1} {y1} {x2} {y2}")
        }
        "scroll" => {
            let delta = parse_i32(&args, 0);
            unsafe {
                let e = CGEventCreateScrollWheelEvent(std::ptr::null_mut(), 1, 1, delta);
                if !e.is_null() {
                    CGEventPost(TAP_HID, e);
                    CFRelease(e);
                }
            }
            format!("OK scroll {delta}")
        }
        "cursor" => {
            let p = unsafe {
                let e = CGEventCreate(std::ptr::null_mut());
                let p = CGEventGetLocation(e);
                if !e.is_null() {
                    CFRelease(e);
                }
                p
            };
            format!("OK cursor {} {}", p.x as i32, p.y as i32)
        }
        "type" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest);
            type_text(text);
            format!("OK type {} chars", text.chars().count())
        }
        "key" => match key_combo(args.first().copied().unwrap_or("")) {
            Ok(()) => "OK key".into(),
            Err(e) => format!("ERR {e}"),
        },
        "clipboard_get" => match sh("pbpaste", &[]) {
            Ok(text) => format!("OK clipboard\n{text}"),
            Err(e) => format!("ERR {e}"),
        },
        "clipboard_set" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest);
            let child = Command::new("pbcopy").stdin(Stdio::piped()).spawn();
            match child {
                Ok(mut c) => {
                    if let Some(mut stdin) = c.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = c.wait();
                    "OK clipboard_set".into()
                }
                Err(e) => format!("ERR {e}"),
            }
        }
        "windows" => {
            let script = "tell application \"System Events\" to get name of every window of every process whose visible is true";
            match osascript(script) {
                Ok(out) => format!("OK windows\n{}", out.replace(", ", "\n")),
                Err(e) => format!("ERR {e} (Accessibility permission?)"),
            }
        }
        "focus" => {
            let needle = rest.lines().next().unwrap_or("").trim().replace('"', "");
            let script = format!(
                "tell application \"System Events\" to set frontmost of first process whose name contains \"{needle}\" to true"
            );
            match osascript(&script) {
                Ok(_) => format!("OK focus {needle}"),
                Err(e) => format!("ERR {e}"),
            }
        }
        "foreground" => {
            let script = "tell application \"System Events\" to get name of first process whose frontmost is true";
            match osascript(script) {
                Ok(out) => format!("OK foreground {out}"),
                Err(e) => format!("ERR {e}"),
            }
        }
        "open" => {
            let target = rest.lines().next().unwrap_or("").trim();
            match sh("open", &[target]) {
                Ok(_) => format!("OK open {target}"),
                Err(e) => format!("ERR {e}"),
            }
        }
        "run" => {
            let script = rest.strip_prefix('\n').unwrap_or(rest);
            match Command::new("/bin/zsh").args(["-lc", script]).output() {
                Ok(o) => format!(
                    "OK run exit={}\n{}{}",
                    o.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => format!("ERR run: {e}"),
            }
        }
        "notify" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest).trim().replace('"', "'");
            match osascript(&format!("display notification \"{text}\" with title \"DeskHand\"")) {
                Ok(_) => "OK notify".into(),
                Err(e) => format!("ERR {e}"),
            }
        }
        "sysinfo" => {
            let host = sh("hostname", &[]).unwrap_or_default();
            let user = std::env::var("USER").unwrap_or_default();
            let (w, h) = unsafe {
                let d = CGMainDisplayID();
                (CGDisplayPixelsWide(d), CGDisplayPixelsHigh(d))
            };
            format!(
                "OK sysinfo host={} user={} pid={} version={} screen={}x{} tailscale_ip={} os=macos",
                host, user, std::process::id(), env!("CARGO_PKG_VERSION"), w, h,
                tailscale_ip().unwrap_or_else(|| "none".into())
            )
        }
        "tailscale_status" => match tailscale_cmd(&["status"]) {
            Ok(out) => format!("OK tailscale_status\n{out}"),
            Err(e) => format!("ERR {e}"),
        },
        "wait" => {
            let ms = parse_i32(&args, 0).clamp(0, 60_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            format!("OK wait {ms}")
        }
        "exit" => "OK exit".into(),
        other => format!("ERR unknown command {other}"),
    }
}

// ------------------------------------------------------- Tailscale HTTP ---

pub const HTTP_PORT: u16 = 47653;

fn load_or_create_token(dir: &Path) -> String {
    let path = dir.join("token.txt");
    if let Ok(t) = fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() >= 32 {
            return t;
        }
    }
    let mut bytes = [0u8; 24];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    }
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = fs::write(&path, &token);
    token
}

fn http_respond(stream: &mut TcpStream, code: u32, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        if code == 200 { "OK" } else { "Error" },
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn handle_http(mut stream: TcpStream, token: &str, outbox: &Path) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 65536 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = headers.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    let mut authorized = false;
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            if k == "content-length" {
                content_length = v.parse().unwrap_or(0);
            }
            if (k == "authorization" && v == format!("Bearer {token}"))
                || (k == "x-deskhand-token" && v == token)
            {
                authorized = true;
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);

    if method == "GET" && path == "/ping" {
        let text = format!("OK deskhand version={} pid={} os=macos\n", env!("CARGO_PKG_VERSION"), std::process::id());
        http_respond(&mut stream, 200, "text/plain; charset=utf-8", text.as_bytes());
        return;
    }
    if !authorized {
        http_respond(&mut stream, 401, "text/plain", b"ERR unauthorized\n");
        return;
    }
    if method == "POST" && path == "/cmd" {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = format!("http-{}", COUNTER.fetch_add(1, Ordering::SeqCst));
        let content = String::from_utf8_lossy(&body).trim_start_matches('\u{feff}').to_string();
        let (first, rest) = match content.split_once('\n') {
            Some((f, r)) => (f.trim().to_string(), r.to_string()),
            None => (content.trim().to_string(), String::new()),
        };
        let (cmd, inline) = match first.split_once(' ') {
            Some((c, a)) => (c.to_string(), a.to_string()),
            None => (first, String::new()),
        };
        let rest_full = if inline.is_empty() {
            rest.clone()
        } else if rest.is_empty() {
            inline.clone()
        } else {
            format!("{inline}\n{rest}")
        };
        let result = execute(&cmd, &rest_full, outbox, &id);
        if cmd == "screenshot" && result.starts_with("OK") {
            for (ext, ctype) in [("jpg", "image/jpeg"), ("png", "image/png")] {
                if let Ok(bytes) = fs::read(outbox.join(format!("{id}.{ext}"))) {
                    http_respond(&mut stream, 200, ctype, &bytes);
                    return;
                }
            }
        }
        http_respond(&mut stream, 200, "text/plain; charset=utf-8", result.as_bytes());
        return;
    }
    if method == "GET" && (path == "/screenshot" || path.starts_with("/screenshot?")) {
        static SHOT: AtomicU64 = AtomicU64::new(0);
        let id = format!("shot-{}", SHOT.fetch_add(1, Ordering::SeqCst));
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let mut format = "jpg".to_string();
        let mut width = String::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "format" => format = v.to_string(),
                    "width" => width = v.to_string(),
                    _ => {}
                }
            }
        }
        let rest = format!("{format} {width}");
        let result = execute("screenshot", &rest, outbox, &id);
        if result.starts_with("OK") {
            for (ext, ctype) in [("jpg", "image/jpeg"), ("png", "image/png")] {
                if let Ok(bytes) = fs::read(outbox.join(format!("{id}.{ext}"))) {
                    http_respond(&mut stream, 200, ctype, &bytes);
                    return;
                }
            }
        }
        http_respond(&mut stream, 500, "text/plain", result.as_bytes());
        return;
    }
    if method == "GET" {
        if let Some(name) = path.strip_prefix("/file/") {
            if !name.contains('/') && !name.contains('\\') && !name.contains("..") {
                if let Ok(bytes) = fs::read(outbox.join(name)) {
                    http_respond(&mut stream, 200, "application/octet-stream", &bytes);
                    return;
                }
            }
        }
    }
    http_respond(&mut stream, 404, "text/plain", b"ERR not found\n");
}

fn http_server(dir: PathBuf, outbox: PathBuf) {
    let token = load_or_create_token(&dir);
    loop {
        match tailscale_ip() {
            Some(ip) => match TcpListener::bind((ip.as_str(), HTTP_PORT)) {
                Ok(listener) => {
                    let _ = fs::write(dir.join("tailscale.txt"), format!("http://{ip}:{HTTP_PORT}\n"));
                    for stream in listener.incoming() {
                        if let Ok(stream) = stream {
                            handle_http(stream, &token, &outbox);
                        }
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_secs(30)),
            },
            None => std::thread::sleep(Duration::from_secs(30)),
        }
    }
}

// ------------------------------------------------------------------- main ---

fn data_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Application Support/DeskHand")
}

pub fn main() {
    let dir = data_dir();
    let inbox = dir.join("inbox");
    let outbox = dir.join("outbox");
    let _ = fs::create_dir_all(&inbox);
    let _ = fs::create_dir_all(&outbox);
    // Single instance via lock file with pid check.
    let lock = dir.join("agent.pid");
    if let Ok(old) = fs::read_to_string(&lock) {
        if let Ok(pid) = old.trim().parse::<i32>() {
            if sh("kill", &["-0", &pid.to_string()]).is_ok() {
                return;
            }
        }
    }
    let _ = fs::write(&lock, std::process::id().to_string());
    let _ = fs::write(
        dir.join("ready.txt"),
        format!("pid={} version={} os=macos\n", std::process::id(), env!("CARGO_PKG_VERSION")),
    );
    {
        let (d, o) = (dir.clone(), outbox.clone());
        std::thread::spawn(move || http_server(d, o));
    }
    loop {
        let mut files: Vec<PathBuf> = fs::read_dir(&inbox)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().map(|e| e == "cmd").unwrap_or(false))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        if files.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        for path in files {
            let id = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "cmd".into());
            let content = fs::read_to_string(&path).unwrap_or_default().trim_start_matches('\u{feff}').to_string();
            let _ = fs::remove_file(&path);
            let (first, rest) = match content.split_once('\n') {
                Some((f, r)) => (f.trim().to_string(), r.to_string()),
                None => (content.trim().to_string(), String::new()),
            };
            let (cmd, inline) = match first.split_once(' ') {
                Some((c, a)) => (c.to_string(), a.to_string()),
                None => (first, String::new()),
            };
            let rest_full = if inline.is_empty() {
                rest.clone()
            } else if rest.is_empty() {
                inline.clone()
            } else {
                format!("{inline}\n{rest}")
            };
            let result = execute(&cmd, &rest_full, &outbox, &id);
            let tmp = outbox.join(format!("{id}.result.tmp"));
            let done = outbox.join(format!("{id}.result.txt"));
            let _ = fs::write(&tmp, &result);
            let _ = fs::rename(&tmp, &done);
            if cmd == "exit" {
                return;
            }
        }
    }
}
