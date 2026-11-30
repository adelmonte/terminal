//! The pseudo-terminal and the program running in it.

use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use rustix::fs::{Mode, OFlags};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcgetattr, tcsetattr, tcsetwinsize, InputModes, OptionalActions, Winsize};

pub struct Pty {
    master: OwnedFd,
    pub child: Child,
    pending: Vec<u8>,
}

/// Variables a parent kitty (or this terminal) may have set that would
/// mislead programs about where they run.
const DROP_ENV: &[&str] = &[
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_LISTEN_ON",
    "KITTY_PUBLIC_KEY",
    "KITTY_INSTALLATION_DIR",
    "WINDOWID",
    "TERMINAL_WINDOW_ID",
    "TERMINAL_LISTEN_ON",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
];

impl Pty {
    pub fn spawn(argv: &[String], cwd: Option<&Path>, size: Winsize, env: &[(&str, String)]) -> io::Result<Pty> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        let slave = rustix::fs::open(name.as_c_str(), OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC, Mode::empty())?;
        if let Ok(mut t) = tcgetattr(&slave) {
            t.input_modes |= InputModes::IUTF8;
            let _ = tcsetattr(&slave, OptionalActions::Now, &t);
        }
        tcsetwinsize(&master, size)?;

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", "xterm-kitty")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "terminal")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        for var in DROP_ENV {
            cmd.env_remove(var);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let flags = rustix::fs::fcntl_getfl(&master)?;
        rustix::fs::fcntl_setfl(&master, flags | OFlags::NONBLOCK)?;
        Ok(Pty { master, child, pending: Vec::new() })
    }

    pub fn try_clone_fd(&self) -> io::Result<OwnedFd> {
        self.master.try_clone()
    }

    pub fn resize(&self, size: Winsize) {
        let _ = tcsetwinsize(&self.master, size);
    }

    /// Reads what is available; `Ok(0)` means the program is gone.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match rustix::io::read(&self.master, buf) {
            Ok(n) => Ok(n),
            // Linux reports EIO once the last slave fd closes.
            Err(rustix::io::Errno::IO) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        self.pending.extend_from_slice(data);
        self.flush();
    }

    /// Writes as much of the queue as the program will take. Returns true
    /// if some is left.
    pub fn flush(&mut self) -> bool {
        while !self.pending.is_empty() {
            match rustix::io::write(&self.master, &self.pending) {
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => break,
            }
        }
        !self.pending.is_empty()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The working directory and command line of the foreground process.
    pub fn foreground(&self) -> Option<(PathBuf, Vec<String>)> {
        let pid = rustix::termios::tcgetpgrp(&self.master).ok()?.as_raw_nonzero();
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        Some((cwd, args))
    }
}

/// Starts a program that outlives nothing of ours: its own process group,
/// no terminal, reaped in the background.
pub fn spawn_detached(argv: &[String], cwd: Option<&Path>) {
    let Some(prog) = argv.first() else { return };
    let mut cmd = Command::new(prog);
    cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    for var in DROP_ENV {
        cmd.env_remove(var);
    }
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("terminal: cannot run {prog}: {e}"),
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_child(&self.child),
            rustix::process::Signal::HUP,
        );
        // Reap it once it exits; windows close while the terminal keeps running.
        if let Ok(None) = self.child.try_wait() {
            let pid = rustix::process::Pid::from_child(&self.child);
            std::thread::spawn(move || rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty()));
        }
    }
}
