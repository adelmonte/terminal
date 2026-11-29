# terminal

A GPU-accelerated terminal emulator for Wayland, written in Rust. It aims to
speak the protocols kitty introduced (keyboard, graphics, text sizing) so
programs written for kitty work unchanged, without kitty's Python layer.

Wayland only. One process per window; tiling, tabs and splits are left to
the compositor.

## Status

Early. Working now:

- xterm-compatible emulation: truecolor and 256 colors, alternate screen,
  scroll regions, insert/delete, DEC line drawing, synchronized output
  (mode 2026), mode queries (DECRQM), cursor shapes (DECSCUSR)
- Scrollback with rewrapping on resize
- SGR mouse reporting, focus events, bracketed paste
- Selection (drag, double-click word, triple-click line), clipboard copy and
  paste, OSC 52, optional copy-on-select
- OSC 0/2 titles, OSC 4/10/11/12 color queries and changes, OSC 7
- Fractional scaling, background opacity, blinking and hollow (unfocused)
  cursor, color emoji, fontconfig fallback

Planned: the kitty keyboard protocol, OSC 8 hyperlinks, the kitty graphics
protocol with unicode placeholders, the text sizing protocol (OSC 66), and an
`icat`-style image viewer.

## Install

Arch Linux:

```sh
cd packaging && makepkg -si
```

From source (needs Rust, and the wayland, libglvnd, fontconfig and
libxkbcommon development files):

```sh
cargo build --release
install -Dm755 target/release/terminal ~/.local/bin/terminal
```

`TERM` is set to `xterm-kitty`; its terminfo entry comes from the
`kitty-terminfo` package (or ncurses on other distributions).

## Usage

```
terminal [OPTIONS] [-e] [COMMAND [ARGS...]]

  --app-id ID, --class ID   Wayland app id (default: terminal)
  -T, --title TITLE         window title; programs can't change it
  -d, --directory DIR       start in DIR
  -o, --override KEY=VALUE  set a config key for this window (font.size=12)
  -c, --config FILE         use FILE instead of ~/.config/terminal/config.toml
  -e                        the rest of the line is the command
```

Default keys: `ctrl+shift+c` / `ctrl+shift+v` copy and paste,
`shift+page_up` / `shift+page_down` scroll a page, `ctrl+shift+up` /
`ctrl+shift+down` scroll a line, `ctrl+shift+home` / `end` jump,
`ctrl+shift+equal` / `minus` / `backspace` change the font size.

## Configuration

`~/.config/terminal/config.toml`; every key is optional. See
[config.example.toml](config.example.toml) for all keys and their defaults.
Errors are printed in the window when it opens.

## License

GPL-3.0-or-later
