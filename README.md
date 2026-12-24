# shw

[![CI](https://github.com/TillBeemelmanns/shw/actions/workflows/ci.yml/badge.svg)](https://github.com/TillBeemelmanns/shw/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/shw.svg)](https://crates.io/crates/shw)
[![license](https://img.shields.io/crates/l/shw.svg)](#license)

**shw** (*show*) is a very simple terminal viewer for **images**, **videos** and **Markdown** based on Rust.
It renders with pixel precision through the [kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/).

```sh
shw photo.jpg          # zoomable, pannable image viewer
shw clip.mp4           # video player with audio, seeking and zoom
shw README.md          # GitHub-style markdown with images, tables, alerts, emoji…
shw ~/Pictures         # browse a folder (n / p)
```

<p align="center">
  <img src="https://raw.githubusercontent.com/TillBeemelmanns/shw/main/assets/demo.gif" alt="shw demo" width="640">
</p>

## Features

- **Images**: PNG, JPEG, GIF, WebP, BMP, TIFF, ICO, QOI, TGA, DDS, HDR, PNM and **SVG** (rendered as vectors,
  so they stay sharp at any zoom). HEIC, AVIF, JXL and RAW work through `ffmpeg` if it is installed.
  - Images are drawn **1:1 at native pixel resolution** with Lanczos3 SIMD resampling and EXIF orientation.
  - **Zoom** at the pointer with the mouse wheel, or with `+` / `-`. Pan by dragging or with `hjkl`.
    `0` fits the window, `1` shows actual pixels. Above 400 % pixels are drawn crisp (nearest neighbour).
  - Transparent images can be shown over a white or black background (`b` toggles transparent / white / black).
  - Animated GIF, WebP and APNG playback. Neighbouring files are decoded in the background, so `n` / `p` feel instant.
- **Videos** (anything ffmpeg can decode). ffmpeg scales each frame to the exact pixel size of the terminal.
  Frames are sent through shared memory locally, or PNG-compressed over ssh.
  - Play/pause, seeking (arrow keys or a click on the progress bar), frame stepping, loop, mute,
    **zoom and pan inside the video**, and saving a frame as PNG.
  - Audio via `ffplay`; it is turned off automatically over ssh.
- **Markdown**, rendered close to the way github.com renders it:
  - large semibold headings like GitHub's (H1 2×, H2 1.5×, H3 1.25×), typeset with a system font and drawn as
    images so they work in every kitty-graphics terminal; plus bold, italic and strikethrough
  - code blocks highlighted in GitHub's colours, tables with alignment and zebra striping, task lists, numbered footnotes,
    and `> [!NOTE]` / `[!TIP]` / `[!IMPORTANT]` / `[!WARNING]` / `[!CAUTION]` alerts
  - `:emoji:` shortcodes and clickable links, including bare URLs and linked images: ⌘-click (Ctrl-click on Linux)
    opens them through the terminal (OSC 8). Inside tmux with `mouse on` a plain click does, and also follows
    `#section` links (`Backspace` goes back); over ssh it shows the address instead
  - **inline images** (local files, remote URLs, SVG badges from shields.io; animated GIF, WebP and APNG play), HTML `<img width=…>` and
    `<p align="center">`; images taller than the screen keep their width and scroll with the text
  - **diagrams** in fenced code blocks, as on GitHub, drawn in a few milliseconds without external tools:
    `mermaid` (flowcharts, sequence, class, state, ER, gantt, pie, …), `geojson` / `topojson` maps on a
    base map of country outlines, and ASCII `stl` 3D models
  - the document appears immediately; remote images are downloaded in the background and slot in as they
    arrive
  - search with `/`, `n`, `N`; select text with the mouse to copy it (the terminal's native selection), and
    click links
  - press `e` to edit the file in your `$VISUAL` / `$EDITOR` (falls back to `vi`); the document reloads
    when the editor closes and keeps your reading position
- **Code / text** files with syntax highlighting and line numbers, and a hex view for binaries.
- **Works everywhere kitty graphics work**: kitty, Ghostty, WezTerm and Konsole, **over ssh**, and inside **tmux**.
- **Lower bandwidth over SSH**, with or without tmux. Pan back over a cached area without
  uploading its pixels again. In Markdown, pictures load in the background while you scroll.
- **Scriptable**: `-i/--inline` prints straight into the terminal, like `icat`, which suits fzf previews,
  file managers and scripts. It reads from stdin and URLs, and opens GitHub links (`shw https://github.com/user/repo`
  shows the README).

## Install

**Prebuilt binaries** (Linux x86_64/aarch64 static musl, macOS Intel/Apple Silicon) go into `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/TillBeemelmanns/shw/main/install.sh | bash
```

**From crates.io**:

```sh
cargo install shw
```

**From source**:

```sh
git clone https://github.com/TillBeemelmanns/shw && cd shw
cargo install --path .
```

Optional runtime tools: `ffmpeg`/`ffprobe` for videos and HEIC/AVIF, `ffplay` for audio, and
[`mmdc`](https://github.com/mermaid-js/mermaid-cli) as a fallback for mermaid diagrams the built-in renderer
cannot draw.

### Dotfiles

Release assets follow the same naming as `bat`: `shw-v<version>-<arch>-<target>.tar.gz`, with
`unknown-linux-musl` or `apple-darwin` as the target. Each archive holds the binary and shell completions.
A dotfiles install script can therefore be a copy of `install.sh` or simply:

```sh
curl -fsSL https://raw.githubusercontent.com/TillBeemelmanns/shw/main/install.sh | bash
```

## Usage

```
shw [OPTIONS] [FILE]...

  -i, --inline           print inline instead of opening the interactive viewer
  -t, --type <TYPE>      force the type: image, video, markdown, code, binary
  -l, --language <LANG>  syntax for code / stdin (rust, py, json, …)
  -W, --width <COLS>     inline width in cells (default: terminal or fzf preview)
  -H, --height <ROWS>    inline height in cells
      --upscale          enlarge small images to fill the inline area
      --lossless         keep exact resized colours in SSH previews
      --theme <THEME>    auto | dark | light
      --transfer <MODE>  auto | direct | file | shm
      --placeholders     use kitty Unicode placeholders (automatic in tmux / fzf)
  -s, --start <TIME>     video start position (90, 1:30, 1:02:03)
  -m, --mute             play videos without sound
      --loop             loop videos
      --offline          do not download remote images in markdown
  -f, --force            skip terminal detection
      --doctor           print detected terminal capabilities
      --completions <SH> print a completion script (bash, zsh, fish, elvish, powershell)
```

With no arguments, `shw` reads stdin if it is piped, otherwise opens `README.md` in the current directory.

### Keys

| Image viewer | | Video player | | Markdown / code | |
|---|---|---|---|---|---|
| `+` `-` | zoom | `space` | play / pause | `j` `k` wheel | scroll |
| `hjkl` | pan | `←` `→` | ∓ 5 s | `space` `b` | page |
| `0` / `f` | fit | `↓` `↑` | ∓ 30 s | `d` `u` | half page |
| `1` | 100 % | click bar | seek | `g` `G` | top / bottom |
| `r` `R` | rotate | wheel, `+` `-` `0` | zoom | `/` `n` `N` | search |
| `n` `p` | next / prev file | `m` `l` `.` `s` | mute, loop, step, save frame | `Tab` | next file |
| `b` | background (transparent images) | | | `t` | dark / bright theme |
| | | | | `e` | edit in `$VISUAL` / `$EDITOR` (markdown) |
| `?` | help | `?` | help | `?` | help |

`q` or `Esc` quits everywhere. The bottom line of every viewer lists its keys.

### Trackpad controls

Scroll vertically to zoom an image at the pointer and sideways to pan it. For terminals that
only forward vertical scrolling, Alt-scroll pans sideways. In Markdown, two-finger scrolling moves the
document vertically. Inside tmux, enable `set -g mouse on`.

**Pinch to zoom on macOS over SSH.** Standard terminal input carries scrolling but no
distinct pinch event. The macOS release archives include `shw-touch` (macOS 12+ on Apple Silicon, macOS 14+ on Intel).
The install script installs it alongside `shw`. Run the following command on your Mac.
The remote host needs shw v0.2.19 or later at `~/.local/bin/shw`.

```sh
shw-touch my-server /path/to/photo.png
```

If you installed with Cargo, build the launcher separately from a source checkout with
`swiftc -O tools/shw-touch.swift -o ~/.cargo/bin/shw-touch`.

The bottom bar shows keyboard shortcuts. Press `?` for gesture instructions.
Keyboard and trackpad controls work together without switching modes.

Spread two fingers to zoom in around the centre of the view, pinch together to zoom out,
and slide to pan. The launcher observes macOS magnification events while the launching
terminal app is frontmost. Use one viewer at a time in that app. Press `q` to close the
viewer and stop the launcher. In ordinary SSH sessions, scroll to zoom.

## Integrations

**fzf** file preview (fzf ≥ 0.44 supports kitty images):

```sh
fzf --preview 'shw -i {}'
# or as an alias
alias fzfp="fzf --preview 'shw -i {}' --preview-window=right:60%"
```

**yazi**: open files with shw (`~/.config/yazi/yazi.toml`):

```toml
[opener]
shw = [{ run = 'shw %s', block = true, desc = "shw" }]

[open]
prepend_rules = [
  { mime = "image/*", use = ["shw", "open"] },
  { mime = "video/*", use = ["shw", "open"] },
  { url = "*.md",     use = ["shw", "edit"] },
]
```

**lf** / **ranger**: use `shw -i "$1"` as the previewer, or map a key to `shw "$f"`.

**git**: render the README of any repo with `shw https://github.com/user/repo`.

**Shell completions**:

```sh
shw --completions zsh  > ~/.local/share/zsh/site-functions/_shw
shw --completions bash > ~/.local/share/bash-completion/completions/shw
shw --completions fish > ~/.config/fish/completions/shw.fish
```

## Terminals, SSH and tmux

| Terminal | Status |
|---|---|
| kitty | ✅ full support, including text sizing for headings |
| Ghostty | ✅ |
| WezTerm | ✅ (no Unicode placeholders, so no tmux) |
| Konsole | ✅ basic |
| others | ❌ `shw` reports that the protocol is missing |

### Viewing files over SSH

Install `shw` on the remote host and run it there. Use `shw --doctor` to check which terminal
features it detected.

```sh
ssh my-server
shw photo.png
shw --lossless photo.png
shw README.md
```

**Image quality.** For downscaled still images, shw resizes the original in one Lanczos pass
and rounds RGB values by at most 2 out of 255 to improve PNG compression. Use `--lossless`
or `export SHW_LOSSLESS=true` to keep exact resized colours. Alpha and views at 100% zoom
or higher retain full precision. On a slow connection a reduced version shows first and is
replaced by the sharp one; a key press cancels the transfer.

**Zoom and pan.** Press `1` for actual pixels or `2` for 200% zoom. Drag or use `h j k l` to
pan. The terminal moves the preview immediately, then shw sends sharper detail when you
pause. For still images filling the window below 400% zoom, shw can reuse sharp regions
at the same zoom and upload only newly exposed strips. At image edges or with fractional
cell sizes, shw renders the visible crop again.

**Markdown.** Text shows at once and scrolls without waiting for pictures. Those load in the
background: first in a reduced version, then sharp once you stop scrolling. shw loads previews
a few screens ahead, cancels large transfers for pictures you have scrolled past, and keeps
loaded pictures for scrolling back. Photos are rounded like downscaled images above, unless
`--lossless` is set. To keep the connection responsive, shw reads the length of the ssh
connection's send queue; this needs a Linux server, on others it assumes 2 MB/s. Outside tmux,
background loading needs a terminal with Unicode placeholders (kitty, Ghostty).

**Video.** The terminal scales up frames sent at up to 640×360 and 30 fps. shw holds back new
frames while earlier ones are still on their way, and lowers the resolution to fit the
connection, so a slow link drops frames instead of queueing them in front of your other tmux
panes. Outside tmux the terminal confirms each frame; inside tmux, where its answers would end
up in whichever pane is active, shw reads the ssh connection's send queue on Linux, or else
watches how full tmux's output is. On slow connections frames use coarser colours, unless
`--lossless` is set. Audio defaults to off.

### Using tmux

Enable passthrough in `~/.tmux.conf` on the machine running tmux.

```tmux
set -g allow-passthrough on
# Optional synchronized redraws for xterm-compatible terminals
set -as terminal-features ',xterm*:sync'
```

Reload the configuration with `tmux source-file ~/.tmux.conf`. shw automatically uses Unicode
placeholders inside tmux. The outer terminal needs to support them.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -- README.md
```

[`tools/md-compare`](tools/md-compare/README.md) compares the Markdown rendering with GitHub's, as a score and as
side-by-side pictures.

Startup timing: `SHW_TRACE=1 shw README.md` prints how long each phase took (terminal query,
fonts, images, layout, first frame) after you quit.

### Releasing

1. Bump `version` in `Cargo.toml` and run `cargo check` to update `Cargo.lock`.
2. Commit the version bump, then push the branch and matching tag together. For example,
   `git tag v0.2.19 && git push --atomic origin main refs/tags/v0.2.19`.
3. The [release workflow](.github/workflows/release.yml) builds binaries for all targets, creates the GitHub release with
   checksums and completions, and publishes to crates.io. It needs a `CARGO_REGISTRY_TOKEN` repository secret.

## License

Licensed under [MIT](LICENSE)
