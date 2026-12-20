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
Use `--prefix DIR`, `--version v0.2.2`, `--shell bash|zsh|fish`, or `--no-shell-init`
to customize.

To initialize another shell manually:

```bash
eval "$(cnav init bash)"    # ~/.bashrc
eval "$(cnav init zsh)"     # ~/.zshrc
cnav init fish | source     # ~/.config/fish/config.fish
```

From source: `./install.sh` (or `cargo install --path .`).

Uninstall (removes the binary and shell integration; user data is kept unless `--purge`):

```bash
curl -fsSL https://gh-proxy.com/https://raw.githubusercontent.com/wusende/cnav/main/install.sh \
  | bash -s -- --uninstall --purge
```

If GitHub is unreachable, use a GitHub mirror. `curl` honors standard `HTTPS_PROXY`
settings; or use `gh-proxy.com` directly:

```bash
curl -fsSL https://gh-proxy.com/https://raw.githubusercontent.com/wusende/cnav/main/install.sh \
  | CNAV_BASE_URL="https://gh-proxy.com/https://github.com" bash
```

Alternative mirror `ghfast.top`:

```bash
curl -fsSL https://ghfast.top/https://raw.githubusercontent.com/wusende/cnav/main/install.sh \
  | CNAV_BASE_URL="https://ghfast.top/https://github.com" bash
```

The mirror must serve both raw files and release downloads; checksum verification still runs.

## Usage

```text
c               Browse the current level
c watch         Search and filter directories up to 4 levels deep
c repo/apps     Jump directly to an existing path
```

A unique exact search match jumps immediately without opening the UI. The one exception: if a
project bookmark has the same name but points somewhere else, both are listed (bookmark first)
so you can pick. Staying where you are (`c .`, or `Esc` without moving) does not count as a visit
for frecency.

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
