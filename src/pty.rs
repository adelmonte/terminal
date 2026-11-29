//! The pseudo-terminal and the program running in it.

use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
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
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
];

impl Pty {
    pub fn spawn(argv: &[String], cwd: Option<&Path>, size: Winsize) -> io::Result<Pty> {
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
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_child(&self.child),
            rustix::process::Signal::HUP,
        );
        let _ = self.child.try_wait();
    }
}
