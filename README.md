# cnav

A fast, keyboard-friendly TUI directory navigator for the shell.

It shows a directory picker, writes the selected path to stdout, and a small shell
wrapper (`c`) performs the `cd`. Search up to 4 levels deep, with frecency and optional
project bookmarks. Designed to be comfortable over mobile SSH: letters, digits, Enter,
Backspace and Esc are enough.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/wusende/cnav/main/install.sh | bash
```

Installs to `~/.local/bin/cnav` (prebuilt Linux/macOS `x86_64`/`aarch64`, checksum
verified) and auto-initializes your shell (`$SHELL`) by adding integration to its rc file.
Use `--prefix DIR`, `--version v0.2.0`, `--shell bash|zsh|fish`, or `--no-shell-init`
to customize.

To initialize another shell manually:

```bash
eval "$(cnav init bash)"    # ~/.bashrc
eval "$(cnav init zsh)"     # ~/.zshrc
cnav init fish | source     # ~/.config/fish/config.fish
```

From source: `./install.sh` (or `cargo install --path .`).

## Usage

```text
c               Browse the current level
c watch         Search and filter directories up to 4 levels deep
c repo/apps     Jump directly to an existing path
```

A unique exact search match jumps immediately without opening the UI.

Keys: `Enter` open highlighted, `number+Enter` open nth item, `Backspace` delete
character or go up when empty, `Esc` stay, `Ctrl-C` cancel, `?` help.
Arrows / Tab / Ctrl-N/P move the highlight.

Non-interactive commands:

```bash
cnav --json <query>        # search results as JSON
cnav --complete <prefix>   # shell completion candidates
cnav doctor                # self-check JSON
cnav projects list|add|remove
```

## Configuration

Config file: `~/.config/cnav/config.toml` (or `CNAV_CONFIG`). Common env overrides:
`CNAV_SEARCH_BASE=cwd|home`, `CNAV_DEPTH=1..8`, `CNAV_THEME=auto|dark|light|ansi|mono`,
`CNAV_PROJECTS=<path>|off`.

Optional project bookmarks (`cnav projects add myproj ~/repo/myproj --what "Description"`)
are searched when the directory tree has no match.

## Build

```bash
cargo build --release
cargo test
```

MIT licensed.
