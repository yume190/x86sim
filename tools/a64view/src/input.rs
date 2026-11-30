//! The paint stdin backend. A future SimulatorHID backend can consume the same events.
use std::io::{self, Write};
use std::process::ChildStdin;

pub enum Event<'a> {
    Down(f64, f64),
    Move(f64, f64),
    Up,
    Text(&'a str),
    Backspace,
    Clear,
}

pub struct Input {
    stdin: ChildStdin,
}

impl Input {
    pub fn new(stdin: ChildStdin) -> Self {
        Self { stdin }
    }

    pub fn send(&mut self, event: Event<'_>) -> io::Result<()> {
        match event {
            Event::Down(x, y) => writeln!(self.stdin, "d {x:.3} {y:.3}"),
            Event::Move(x, y) => writeln!(self.stdin, "m {x:.3} {y:.3}"),
            Event::Up => writeln!(self.stdin, "u"),
            Event::Text(text) => {
                // The transport is line based; control characters must not become commands.
                for part in text.split(char::is_control).filter(|s| !s.is_empty()) {
                    writeln!(self.stdin, "k {part}")?;
                }
                Ok(())
            }
            Event::Backspace => writeln!(self.stdin, "b"),
            Event::Clear => writeln!(self.stdin, "c"),
        }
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
            if seq == before { return Ok(false); }
            eprintln!("a64view: input-to-frame {:.3} ms (seq {seq})", start.elapsed().as_secs_f64() * 1000.0);
            self.pending = None;
        }
        let command = match std::fs::read_to_string(&self.path) {
            Ok(command) => command,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        std::fs::remove_file(&self.path)?;
        let command = command.trim_end_matches(['\r', '\n']);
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
            _ => return Err(invalid()),
        };
        let start = std::time::Instant::now();
        input.send(event)?;
        eprintln!("a64view: probe sent {command}");
        if kind != "u" { self.pending = Some((start, seq)); }
        Ok(false)
    }
}
