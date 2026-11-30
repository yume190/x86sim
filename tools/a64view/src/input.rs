//! Paint stdin and device SimulatorHID transports share the viewer's input events.
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ChildStdin;

pub enum Event<'a> {
    Down(f64, f64),
    Move(f64, f64),
    Up,
    Text(&'a str),
    Backspace,
    Clear,
    Home(bool),
}

enum Backend {
    Paint(ChildStdin),
    #[cfg(unix)]
    Device(DeviceInput),
}

pub struct Input {
    backend: Backend,
    size: (u32, u32),
}

impl Input {
    pub fn new(stdin: ChildStdin) -> Self {
        Self { backend: Backend::Paint(stdin), size: (0, 0) }
    }

    pub fn device(path: PathBuf) -> io::Result<Self> {
        #[cfg(unix)]
        { Ok(Self { backend: Backend::Device(DeviceInput { path, stream: None, point: (0.0, 0.0) }), size: (0, 0) }) }
        #[cfg(not(unix))]
        { let _ = path; Err(io::Error::new(io::ErrorKind::Unsupported, "SimulatorHID requires Unix sockets on this host")) }
    }

    pub fn set_size(&mut self, width: u32, height: u32) {
        self.size = (width, height);
    }

    pub fn send(&mut self, event: Event<'_>) -> io::Result<()> {
        match &mut self.backend {
            #[cfg(unix)]
            Backend::Device(device) => device.send(event, self.size),
            Backend::Paint(stdin) => match event {
                Event::Down(x, y) => writeln!(stdin, "d {x:.3} {y:.3}"),
                Event::Move(x, y) => writeln!(stdin, "m {x:.3} {y:.3}"),
                Event::Up => writeln!(stdin, "u"),
                Event::Text(text) => {
                    for part in text.split(char::is_control).filter(|s| !s.is_empty()) {
                        writeln!(stdin, "k {part}")?;
                    }
                    Ok(())
                }
                Event::Backspace => writeln!(stdin, "b"),
                Event::Clear => writeln!(stdin, "c"),
                Event::Home(_) => Err(io::Error::new(io::ErrorKind::Unsupported, "paint has no Home button")),
            },
        }
    }
}

#[cfg(unix)]
struct DeviceInput {
    path: PathBuf,
    stream: Option<std::os::unix::net::UnixStream>,
    point: (f64, f64),
}

#[cfg(unix)]
impl DeviceInput {
    fn send(&mut self, event: Event<'_>, size: (u32, u32)) -> io::Result<()> {
        // Connect on the first input, after backboardd has created its socket. Resolve short-path symlinks.
        if self.stream.is_none() {
            self.stream = Some(std::os::unix::net::UnixStream::connect(std::fs::canonicalize(&self.path)?)?);
        }
        let stream = self.stream.as_mut().unwrap();
        match event {
            Event::Down(x, y) | Event::Move(x, y) => {
                if size.0 == 0 || size.1 == 0 {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "waiting for the device frame dimensions"));
                }
                let (x, y) = ((x / size.0 as f64).clamp(0.0, 1.0), (y / size.1 as f64).clamp(0.0, 1.0));
                self.point = (x, y);
                if matches!(event, Event::Down(..)) {
                    let edge = if y >= 0.98 { "bottom" } else if y <= 0.02 { "top" }
                        else if x <= 0.02 { "left" } else if x >= 0.98 { "right" } else { "none" };
                    writeln!(stream, "touch down {x:.6} {y:.6} {edge}")
                } else { writeln!(stream, "touch move {x:.6} {y:.6}") }
            }
            Event::Up => writeln!(stream, "touch up {:.6} {:.6}", self.point.0, self.point.1),
            Event::Home(down) => writeln!(stream, "button home {}", if down { "down" } else { "up" }),
            Event::Backspace => Self::key(stream, 0x2a, false),
            Event::Clear => Self::key(stream, 0x29, false),
            Event::Text(text) => {
                for c in text.chars().filter(|c| !c.is_control()) {
                    let (usage, shift) = if c.is_ascii_alphabetic() {
                        (4 + c.to_ascii_lowercase() as u32 - 'a' as u32, c.is_ascii_uppercase())
                    } else if c.is_ascii_digit() {
                        (if c == '0' { 0x27 } else { 0x1e + c as u32 - '1' as u32 }, false)
                    } else if c == ' ' { (0x2c, false) }
                    else if let Some(i) = "!@#$%^&*()".chars().position(|k| k == c) { (0x1e + i as u32, true) }
                    else {
                        let keys = [("-_", 0x2d), ("=+", 0x2e), ("[{", 0x2f), ("]}", 0x30), ("\\|", 0x31),
                            (";:", 0x33), ("'\"", 0x34), ("`~", 0x35), (",<", 0x36), (".>", 0x37), ("/?", 0x38)];
                        let Some((pair, usage)) = keys.iter().find(|(pair, _)| pair.contains(c)) else {
                            return Err(io::Error::new(io::ErrorKind::Unsupported, "SimulatorHID text input currently supports ASCII only"));
                        };
                        (*usage, pair.chars().nth(1) == Some(c))
                    };
                    Self::key(stream, usage, shift)?;
                }
                Ok(())
            }
        }
    }

    fn key(stream: &mut std::os::unix::net::UnixStream, usage: u32, shift: bool) -> io::Result<()> {
        if shift { writeln!(stream, "key down 225")?; }
        writeln!(stream, "key down {usage}\nkey up {usage}")?;
        if shift { writeln!(stream, "key up 225")?; }
        Ok(())
    }
}

/// Opt-in integration probe: consume one paint event from a file, through the
/// same transport as window input. The harness creates it only after paint is ready.
pub struct Probe {
    path: std::path::PathBuf,
    pending: Option<(std::time::Instant, u64)>,
}

impl Probe {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("A64VIEW_TEST_INPUT").map(|path| Self { path: path.into(), pending: None })
    }

    pub fn poll(&mut self, input: &mut Input, seq: u64) -> io::Result<bool> {
        if let Some((start, before)) = self.pending {
            if seq != before {
                eprintln!("a64view: input-to-frame {:.3} ms (seq {seq})", start.elapsed().as_secs_f64() * 1000.0);
                self.pending = None;
            }
        }
        let command = match std::fs::read_to_string(&self.path) {
            Ok(command) => command,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        std::fs::remove_file(&self.path)?;
        for command in command.lines() {
            let command = command.trim_end_matches('\r');
            if command == "close" { return Ok(true); }
            let (kind, rest) = command.split_once(' ').unwrap_or((command, ""));
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid probe input event");
            let event = match kind {
                "d" | "m" => {
                    let mut xy = rest.split_whitespace();
                    let x: f64 = xy.next().ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
                    let y: f64 = xy.next().ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
                    if !x.is_finite() || !y.is_finite() || xy.next().is_some() { return Err(invalid()); }
                    if kind == "d" { Event::Down(x, y) } else { Event::Move(x, y) }
                }
                "u" => Event::Up,
                "k" => Event::Text(rest),
                "b" => Event::Backspace,
                "c" => Event::Clear,
                "home-down" => Event::Home(true),
                "home-up" => Event::Home(false),
                _ => return Err(invalid()),
            };
            let start = std::time::Instant::now();
            input.send(event)?;
            eprintln!("a64view: probe sent {command}");
            if kind != "u" && kind != "home-up" { self.pending = Some((start, seq)); }
        }
        Ok(false)
    }
}
