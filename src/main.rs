mod app;
mod config;
mod font;
mod graphics;
mod grid;
mod image;
mod keys;
mod layout;
mod pty;
mod remote;
mod render;
mod term;

use std::path::PathBuf;

const USAGE: &str = "\
Usage: terminal [OPTIONS] [-e] [COMMAND [ARGS...]]
       terminal @ COMMAND [OPTIONS]   remote control, from inside the terminal

Options:
  --app-id ID, --class ID   Wayland app id (default: terminal)
  -T, --title TITLE         window title; programs can't change it
  -d, --directory DIR       start in DIR
  -o, --override KEY=VALUE  set a config key for this window (font.size=12)
  -c, --config FILE         use FILE instead of ~/.config/terminal/config.toml
  --check-config            report config errors and exit
  -e                        the rest of the line is the command
  -h, --help                show this help
  -V, --version             show the version
";

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().is_some_and(|a| a == "@") {
        std::process::exit(remote::client(&argv[1..]));
    }
    let mut args = argv.into_iter();
    let mut app_id = "terminal".to_string();
    let mut title = None;
    let mut directory = None;
    let mut overrides = Vec::new();
    let mut config_file: Option<PathBuf> = None;
    let mut command = Vec::new();
    let mut passthrough = Vec::new();
    let mut check = false;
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
            "-o" | "--override" => {
                let v = value(&flag);
                passthrough.extend(["-o".to_string(), v.clone()]);
                overrides.push(v);
            }
            "-c" | "--config" => {
                let v = value(&flag);
                passthrough.extend(["-c".to_string(), v.clone()]);
                config_file = Some(PathBuf::from(v));
            }
            "--check-config" => check = true,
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
    if check {
        let key_errors = keys::Bindings::new(&config.keys).1;
        let errors: Vec<String> = config_error.into_iter().chain(key_errors).collect();
        for e in &errors {
            eprintln!("terminal: {e}");
        }
        std::process::exit(if errors.is_empty() { 0 } else { 1 });
    }
    let opts = app::Options { app_id, title, directory, command, config, config_error, passthrough };
    if let Err(e) = app::run(opts) {
        eprintln!("terminal: {e}");
        std::process::exit(1);
    }
}
