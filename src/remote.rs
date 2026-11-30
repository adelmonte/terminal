//! Remote control for programs running in the terminal (`terminal @
//! get-text`, like `kitty @`): each terminal process listens on a socket
//! named in its windows' `TERMINAL_LISTEN_ON`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

/// Removes the socket file when the terminal exits.
pub struct SocketFile(pub PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn listen() -> std::io::Result<(UnixListener, SocketFile)> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("terminal-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, SocketFile(path)))
}

/// A request: the command, the window it is about (0: the active one) and
/// its arguments.
pub struct Request {
    pub cmd: String,
    pub window: u32,
    pub args: Vec<String>,
}

/// Reads one request: a line of tab-separated words.
pub fn read(stream: &UnixStream) -> Option<Request> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut line = String::new();
    BufReader::new(stream).take(1 << 16).read_line(&mut line).ok()?;
    let mut words = line.trim_end_matches('\n').split('\t').map(String::from);
    let cmd = words.next()?;
    let window = words.next()?.parse().ok()?;
    Some(Request { cmd, window, args: words.collect() })
}

pub fn reply(mut stream: UnixStream, result: Result<String, String>) {
    let msg = match result {
        Ok(text) => format!("ok\n{text}"),
        Err(e) => format!("error: {e}\n"),
    };
    let _ = stream.write_all(msg.as_bytes());
}

const USAGE: &str = "\
Usage: terminal @ COMMAND [OPTIONS]

Commands, for the window the command runs in unless --match=id:N names one:
  get-text [--extent=screen|all|selection]
                        print the window's text (all: with the scrollback)
  set-tab-title [TITLE] name the window's tab (no title: back to automatic)";

/// `terminal @ ...`: sends the request and prints the answer. Returns the
/// exit status.
pub fn client(args: &[String]) -> i32 {
    let Some(cmd) = args.first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    if cmd == "-h" || cmd == "--help" {
        println!("{USAGE}");
        return 0;
    }
    let Some(socket) = std::env::var_os("TERMINAL_LISTEN_ON") else {
        eprintln!("terminal @: not running inside terminal (TERMINAL_LISTEN_ON is unset)");
        return 1;
    };
    let mut window = std::env::var("TERMINAL_WINDOW_ID").ok().and_then(|w| w.parse::<u32>().ok()).unwrap_or(0);
    let mut rest = Vec::new();
    for a in &args[1..] {
        match a.strip_prefix("--match=id:").or_else(|| a.strip_prefix("-m=id:")) {
            Some(id) => match id.parse() {
                Ok(id) => window = id,
                Err(_) => {
                    eprintln!("terminal @: bad window id {id:?}");
                    return 2;
                }
            },
            None => rest.push(a.replace(['\t', '\n'], " ")),
        }
    }
    let line = std::iter::once(cmd.clone()).chain(std::iter::once(window.to_string())).chain(rest).collect::<Vec<_>>().join("\t");
    match request(std::path::Path::new(&socket), &line) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(e) => {
            eprintln!("terminal  {e}");
            1
        }
    }
}

/// Sends one request line and returns the answer.
fn request(socket: &std::path::Path, line: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    stream.write_all(format!("{line}\n").as_bytes()).map_err(|_| "the terminal did not take the request".to_string())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(|e| e.to_string())?;
    match answer.split_once('\n') {
        Some(("ok", text)) => Ok(text.to_string()),
        _ => Err(answer.trim_end().trim_start_matches("error: ").to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("terminal-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("rc.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (s, _) = listener.accept().unwrap();
                let req = read(&s).unwrap();
                let answer = if req.cmd == "get-text" { Ok(format!("{} {}\n", req.window, req.args.join(","))) } else { Err("unknown command".into()) };
                reply(s, answer);
            }
        });
        assert_eq!(request(&path, "get-text\t7\t--extent=all").unwrap(), "7 --extent=all\n");
        assert_eq!(request(&path, "nope\t0").unwrap_err(), "unknown command");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
