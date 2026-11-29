mod app;
mod config;
mod font;
mod grid;
mod image;
mod keys;
mod pty;
mod render;
mod term;

use std::path::PathBuf;

const USAGE: &str = "\
Usage: terminal [OPTIONS] [-e] [COMMAND [ARGS...]]

Options:
  --app-id ID, --class ID   Wayland app id (default: terminal)
  -T, --title TITLE         window title; programs can't change it
  -d, --directory DIR       start in DIR
  -o, --override KEY=VALUE  set a config key for this window (font.size=12)
  -c, --config FILE         use FILE instead of ~/.config/terminal/config.toml
  -e                        the rest of the line is the command
  -h, --help                show this help
  -V, --version             show the version
";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut app_id = "terminal".to_string();
    let mut title = None;
    let mut directory = None;
    let mut overrides = Vec::new();
    let mut config_file: Option<PathBuf> = None;
    let mut command = Vec::new();
    let die = |msg: String| -> ! {
        eprintln!("terminal: {msg}\n\n{USAGE}");
        std::process::exit(2);
    };
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| inline.clone().or_else(|| args.next()).unwrap_or_else(|| die(format!("{name} needs a value")));
        match flag.as_str() {
            "--app-id" | "--class" => app_id = value(&flag),
            "-T" | "--title" => title = Some(value(&flag)),
            "-d" | "--directory" | "--working-directory" => directory = Some(PathBuf::from(value(&flag))),
            "-o" | "--override" => overrides.push(value(&flag)),
            "-c" | "--config" => config_file = Some(PathBuf::from(value(&flag))),
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            "-V" | "--version" => {
                println!("terminal {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-e" | "--" => {
                command.extend(args.by_ref());
                break;
            }
            f if f.starts_with('-') && command.is_empty() => die(format!("unknown option {f}")),
            _ => {
                command.push(arg);
                command.extend(args.by_ref());
                break;
            }
        }
    }

    let (config, config_error) = config::load(config_file.as_deref(), &overrides);
    let opts = app::Options { app_id, title, directory, command, config, config_error };
    if let Err(e) = app::run(opts) {
        eprintln!("terminal: {e}");
        std::process::exit(1);
    }
}
