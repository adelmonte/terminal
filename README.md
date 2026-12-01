# terminal

A GPU-accelerated terminal emulator for Wayland, written in Rust. It aims to
speak the protocols kitty introduced (keyboard, graphics, text sizing) so
programs written for kitty work unchanged, without kitty's Python layer.

Wayland only.

## Status

Working now:

- xterm-compatible emulation: truecolor and 256 colors, alternate screen,
  scroll regions, insert/delete, DEC line drawing, synchronized output
  (mode 2026), mode queries (DECRQM), cursor shapes (DECSCUSR), in-band
  resize notifications (mode 2048), color scheme queries
- The kitty keyboard protocol: all five enhancement flags, with separate
  flag stacks for the main and alternate screens
- The kitty graphics protocol: RGB, RGBA and PNG data, zlib compression,
  direct, file, temporary file and shared memory transmission, chunking,
  placements with source rectangles, cell sizes, pixel offsets and
  z-index layering, every delete mode, unicode placeholders, and replies
  (animation and composition are not supported)
- The text sizing protocol (OSC 66): scaled text, fractional scales,
  explicit widths and alignment
- OSC 8 hyperlinks and URL detection: hovering underlines a link, clicking
  opens it
- Scrollback with rewrapping on resize, and a scrollbar while scrolled back
- SGR mouse reporting, focus events, bracketed paste
- Selection (drag, double-click word, triple-click line), clipboard copy and
  paste, OSC 52, optional copy-on-select
- OSC 0/2 titles, OSC 4/10/11/12 color queries and changes, OSC 7
- Fractional scaling, background opacity and a tiled background image,
  blinking and hollow (unfocused) cursor, color emoji, fontconfig fallback
- kitty's windows and tabs: the splits, vertical, horizontal, grid and
  stack layouts, kitty's window, tab and layout actions and default keys,
  borders and margins, dragging the space between windows to resize them,
  the resizing mode, overlays, focus follows mouse, and a powerline tab bar
  (angled or slanted) with bell and activity symbols and renamable tabs
- New windows, tabs and OS windows in the current program's directory (or
  rerunning its ssh command)
- Open actions: clicked links and files open by URL scheme and MIME type,
  in the background, an overlay or a new window
- The kitty drag and drop protocol (OSC 72), in every window; other windows
  paste dropped text and files (as quoted paths), and selected text drags out
- Remote control for scripts: `terminal @ get-text [--extent=screen|all|selection]`
  and `terminal @ set-tab-title`, like `kitty @`
- A cursor trail and fading blinks, as kitty's cursor_trail and blink easing
- A bell command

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

`TERM` is set to `xterm-kitty`. The package installs that terminfo entry
(`packaging/xterm-kitty.terminfo`) in place of `kitty-terminfo`; when building
from source, install it with `tic -x packaging/xterm-kitty.terminfo` unless
kitty or ncurses already provides it.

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
`ctrl+shift+equal` / `minus` / `backspace` change the font size,
`ctrl+shift+n` / `ctrl+shift+enter` open a new window.

## Configuration

`~/.config/terminal/config.toml`; every key is optional. See
[config.example.toml](config.example.toml) for all keys and their defaults.
Errors are printed in the window when it opens.

## License

GPL-3.0-or-later
