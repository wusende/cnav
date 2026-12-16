#!/usr/bin/env bash
# Install cnav into a local bin directory.
#
# Local source tree:
#   ./install.sh [--prefix DIR] [--no-build]
#
# Remote install from GitHub Releases (no Rust toolchain needed):
#   curl -fsSL https://raw.githubusercontent.com/wusende/cnav/main/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/wusende/cnav/main/install.sh | bash -s -- --version v0.2.2
#
# Options:
#   --prefix DIR       Install directory (default: $CNAV_PREFIX or ~/.local/bin)
#   --version TAG      Release tag for remote install (default: latest)
#   --repo OWNER/NAME  GitHub repository (default: $CNAV_REPO or wusende/cnav)
#   --from-release     Force download from GitHub Releases (even in a source tree)
#   --no-build         Local mode: use existing target/release/cnav without rebuilding
#   --shell SHELL      Shell to initialize: bash|zsh|fish|none (default: auto-detect)
#   --no-shell-init    Do not modify shell config
#   --uninstall        Remove cnav and its shell integration
#   --purge            With --uninstall: also remove cnav state/config data
#   -h, --help         Show this help
#
# Environment:
#   CNAV_PREFIX, CNAV_VERSION, CNAV_REPO, CNAV_BASE_URL (default https://github.com)
set -euo pipefail

PREFIX="${CNAV_PREFIX:-$HOME/.local/bin}"
REPO="${CNAV_REPO:-wusende/cnav}"
VERSION="${CNAV_VERSION:-latest}"
BASE_URL="${CNAV_BASE_URL:-https://github.com}"
MODE=auto
DO_BUILD=1
SHELL_OPT=auto
DO_UNINSTALL=0
DO_PURGE=0

usage() {
  cat <<'EOF'
Install cnav into a local bin directory.

Usage:
  ./install.sh [--prefix DIR] [--no-build]
  curl -fsSL https://raw.githubusercontent.com/wusende/cnav/main/install.sh | bash
  curl -fsSL https://raw.githubusercontent.com/wusende/cnav/main/install.sh | bash -s -- --version v0.2.2

Options:
  --prefix DIR       Install directory (default: $CNAV_PREFIX or ~/.local/bin)
  --version TAG      Release tag for remote install (default: latest)
  --repo OWNER/NAME  GitHub repository (default: $CNAV_REPO or wusende/cnav)
  --from-release     Force download from GitHub Releases (even in a source tree)
  --no-build         Local mode: use existing target/release/cnav without rebuilding
  --shell SHELL      Shell to initialize: bash|zsh|fish|none (default: auto-detect)
  --no-shell-init    Do not modify shell config
  --uninstall        Remove cnav and its shell integration
  --purge            With --uninstall: also remove cnav state/config data
  -h, --help         Show this help

Environment:
  CNAV_PREFIX, CNAV_VERSION, CNAV_REPO, CNAV_BASE_URL (default https://github.com)
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix) PREFIX="${2:?--prefix requires a directory}"; shift 2 ;;
    --version) VERSION="${2:?--version requires a tag}"; shift 2 ;;
    --repo) REPO="${2:?--repo requires OWNER/NAME}"; shift 2 ;;
    --shell)
      SHELL_OPT="${2:?--shell requires bash|zsh|fish|none}"
      case "$SHELL_OPT" in
        bash|zsh|fish|none) ;;
        *) echo "error: unsupported shell: $SHELL_OPT (use bash|zsh|fish|none)" >&2; exit 2 ;;
      esac
      shift 2
      ;;
    --no-shell-init) SHELL_OPT=none; shift ;;
    --uninstall) DO_UNINSTALL=1; shift ;;
    --purge) DO_PURGE=1; shift ;;
    --from-release) MODE=release; shift ;;
    --no-build) DO_BUILD=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown arg: $1" >&2; echo "Try --help for usage." >&2; exit 2 ;;
  esac
done

if [ "$DO_PURGE" -eq 1 ] && [ "$DO_UNINSTALL" -eq 0 ]; then
  echo "error: --purge requires --uninstall" >&2
  exit 2
fi

SCRIPT_DIR=""
if [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [ "$MODE" = auto ]; then
  if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ] && [ -f "$SCRIPT_DIR/src/main.rs" ]; then
    MODE=local
  else
    MODE=release
  fi
fi

print_init_examples() {
  echo '  bash: eval "$(cnav init bash)"'
  echo '  zsh:  eval "$(cnav init zsh)"'
  echo '  fish: cnav init fish | source'
}

quote_sh() {
  local s="$1"
  s=${s//\'/\'\\\'\'}
  printf "'%s'" "$s"
}

write_shell_block() {
  local rc_file="$1"
  local block="$2"
  local tmp
  mkdir -p "$(dirname "$rc_file")"
  tmp="$(mktemp "${TMPDIR:-/tmp}/cnav-rc.XXXXXX")"
  if [ -f "$rc_file" ]; then
    awk '
      /^# >>> cnav shell integration >>>$/ { in_block = 1; next }
      /^# <<< cnav shell integration <<<$/ { in_block = 0; next }
      !in_block { print }
    ' "$rc_file" > "$tmp"
  fi
  printf '%s\n' "$block" >> "$tmp"
  cat "$tmp" > "$rc_file"
  rm -f "$tmp"
}

remove_shell_integration() {
  local rc_file="$1"
  [ -f "$rc_file" ] || return 0
  if ! grep -qF 'cnav shell integration' "$rc_file" &&
     ! grep -Fxq 'eval "$(cnav init bash)"' "$rc_file" &&
     ! grep -Fxq 'eval "$(cnav init zsh)"' "$rc_file" &&
     ! grep -Fxq 'cnav init fish | source' "$rc_file"; then
    return 0
  fi
  local tmp
  tmp="$(mktemp "${TMPDIR:-/tmp}/cnav-rc.XXXXXX")"
  awk '
    /^# >>> cnav shell integration >>>$/ { in_block = 1; next }
    /^# <<< cnav shell integration <<<$/ { in_block = 0; next }
    in_block { next }
    $0 == "eval \"$(cnav init bash)\"" { next }
    $0 == "eval \"$(cnav init zsh)\"" { next }
    $0 == "cnav init fish | source" { next }
    { print }
  ' "$rc_file" > "$tmp"
  cat "$tmp" > "$rc_file"
  rm -f "$tmp"
  echo "✓ removed shell integration from $rc_file"
}

uninstall_cnav() {
  local bin="$PREFIX/cnav"
  if [ -e "$bin" ] || [ -L "$bin" ]; then
    rm -f "$bin"
    echo "✓ removed: $bin"
  else
    echo "Not installed: $bin"
  fi

  remove_shell_integration "$HOME/.bashrc"
  remove_shell_integration "${ZDOTDIR:-$HOME}/.zshrc"
  remove_shell_integration "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"

  local state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/cnav"
  local config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/cnav"
  if [ "$DO_PURGE" -eq 1 ]; then
    rm -rf "$state_dir" "$config_dir"
    echo "✓ removed user data: $state_dir, $config_dir"
  else
    echo "Kept user data (use --purge to remove): $state_dir, $config_dir"
  fi
  echo "Restart your shell or source your shell rc file to finish."
}

if [ "$DO_UNINSTALL" -eq 1 ]; then
  uninstall_cnav
  exit 0
fi

setup_shell() {
  local shell_name="$SHELL_OPT"
  local rc_file init_line path_line block prefix_q
  local marker_start='# >>> cnav shell integration >>>'

  if [ "$shell_name" = auto ]; then
    shell_name="$(basename "${SHELL:-}")"
    case "$shell_name" in
      bash|zsh|fish) ;;
      *)
        shell_name="$(basename "$(ps -p "$PPID" -o comm= 2>/dev/null || true)" 2>/dev/null || true)"
        ;;
    esac
  fi

  prefix_q="$(quote_sh "$PREFIX")"
  case "$shell_name" in
    bash)
      rc_file="$HOME/.bashrc"
      init_line='eval "$(cnav init bash)"'
      path_line="export PATH=$prefix_q:\"\$PATH\""
      ;;
    zsh)
      rc_file="${ZDOTDIR:-$HOME}/.zshrc"
      init_line='eval "$(cnav init zsh)"'
      path_line="export PATH=$prefix_q:\"\$PATH\""
      ;;
    fish)
      rc_file="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
      init_line='cnav init fish | source'
      path_line="fish_add_path $prefix_q"
      ;;
    none)
      echo "Skipped shell initialization."
      echo "To initialize a shell manually, add the matching line:"
      print_init_examples
      return 0
      ;;
    *)
      echo "Note: could not detect a supported shell (bash, zsh, fish); skipped shell initialization."
      echo "To initialize a shell manually, add the matching line:"
      print_init_examples
      return 0
      ;;
  esac

  block="$(printf '%s\n%s\n%s\n%s' \
    "$marker_start" "$path_line" "$init_line" '# <<< cnav shell integration <<<')"

  local had_block=0
  if [ -f "$rc_file" ] && grep -qF "$marker_start" "$rc_file"; then
    had_block=1
  fi

  if [ -f "$rc_file" ] && grep -Fqx "$path_line" "$rc_file" && grep -Fqx "$init_line" "$rc_file"; then
    echo "✓ $shell_name shell integration already configured: $rc_file"
  else
    write_shell_block "$rc_file" "$block"
    if [ "$had_block" -eq 1 ]; then
      echo "✓ $shell_name shell integration updated: $rc_file"
    else
      echo "✓ $shell_name shell integration added: $rc_file"
    fi
    echo "  PATH entry added for $PREFIX"
  fi
  echo "Current shell ($shell_name) is initialized. Restart your shell or run: source \"$rc_file\""
  echo "To initialize another shell, add the matching line manually:"
  print_init_examples
}

install_binary() {
  local src="$1"
  local tmp_dest="$PREFIX/.cnav.install.$$"
  mkdir -p "$PREFIX"
  install -m 755 "$src" "$tmp_dest"
  mv -f "$tmp_dest" "$PREFIX/cnav"
  echo "✓ installed: $PREFIX/cnav"
  case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) echo "Note: $PREFIX is not in your PATH." ;;
  esac
  setup_shell
}

if [ "$MODE" = local ]; then
  ROOT="$SCRIPT_DIR"
  if [ "$DO_BUILD" -eq 1 ]; then
    ( cd "$ROOT" && cargo build --release )
  fi
  BIN="$ROOT/target/release/cnav"
  [ -x "$BIN" ] || { echo "cannot find $BIN; run cargo build --release first" >&2; exit 1; }
  install_binary "$BIN"
  exit 0
fi

# Remote mode: download a prebuilt binary from GitHub Releases.
if ! command -v curl >/dev/null 2>&1; then
  echo "error: curl is required for release installs" >&2
  exit 1
fi

os="$(uname -s)"
arch="$(uname -m)"

case "$os" in
  # Prefer the static musl build so the binary runs regardless of the host
  # glibc version.
  Linux)  os_part="unknown-linux-musl" ;;
  Darwin) os_part="apple-darwin" ;;
  *) echo "error: unsupported OS: $os (supported: Linux, macOS)" >&2; exit 1 ;;
esac

case "$arch" in
  x86_64|amd64) arch_part="x86_64" ;;
  aarch64|arm64) arch_part="aarch64" ;;
  *) echo "error: unsupported architecture: $arch (supported: x86_64, aarch64)" >&2; exit 1 ;;
esac

target="${arch_part}-${os_part}"
asset="cnav-${target}.tar.gz"

if [ "$VERSION" = latest ]; then
  url="$BASE_URL/$REPO/releases/latest/download/$asset"
else
  case "$VERSION" in
    v*) tag="$VERSION" ;;
    *)  tag="v$VERSION" ;;
  esac
  url="$BASE_URL/$REPO/releases/download/$tag/$asset"
fi

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/cnav-install.XXXXXX")"
trap 'rm -rf "$tmp_dir"' EXIT

echo "Downloading $asset ..."
curl -fsSL --retry 3 --connect-timeout 15 -o "$tmp_dir/$asset" "$url"
curl -fsSL --retry 3 --connect-timeout 15 -o "$tmp_dir/$asset.sha256" "$url.sha256"

expected="$(awk 'NR==1 {print $1}' "$tmp_dir/$asset.sha256")"
case "$expected" in
  *[!0-9a-f]*|"") echo "error: invalid checksum file from $url.sha256" >&2; exit 1 ;;
esac
if [ "${#expected}" -ne 64 ]; then
  echo "error: invalid checksum file from $url.sha256" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp_dir/$asset" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "$tmp_dir/$asset" | awk '{print $1}')"
else
  echo "error: sha256sum or shasum is required to verify the download" >&2
  exit 1
fi

if [ "$actual" != "$expected" ]; then
  echo "error: checksum mismatch for $asset" >&2
  echo "  expected: $expected" >&2
  echo "  actual:   $actual" >&2
  exit 1
fi

tar -xzf "$tmp_dir/$asset" -C "$tmp_dir"
[ -x "$tmp_dir/cnav" ] || { echo "error: archive did not contain cnav binary" >&2; exit 1; }

install_binary "$tmp_dir/cnav"
