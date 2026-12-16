# cnav shell integration for zsh
# Install: add `eval "$(cnav init zsh)"` to ~/.zshrc
# Defines only the `c` wrapper and completion; no other zsh options are changed.

c() {
    local d tmp rc
    # Use a temp file instead of process substitution: in interactive zsh,
    # <(...) runs cnav outside the foreground process group, so enabling raw
    # mode for the TUI stops it with SIGTTOU and blocks the read forever.
    tmp=$(mktemp "${TMPDIR:-/tmp}/cnav.XXXXXX") || return 1
    command cnav --print0 "$@" > "$tmp"
    rc=$?
    if (( rc != 0 )); then
        rm -f -- "$tmp"
        return $rc
    fi
    IFS= read -r -d $'\0' d < "$tmp"
    rc=$?
    rm -f -- "$tmp"
    (( rc == 0 )) || return 1
    [[ -z $d ]] && return 0
    builtin cd -- "$d" && printf '\033[32m→ %s\033[0m\n' "$PWD"
}

_cnav_complete() {
    local -a candidates
    candidates=(${(f)"$(command cnav --complete "${words[CURRENT]}")"})
    _describe 'cnav candidates' candidates
}

if (( $+functions[compdef] )); then
    compdef _cnav_complete c 2>/dev/null
fi
