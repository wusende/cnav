# cnav shell integration for bash
# Install: add `eval "$(cnav init bash)"` to ~/.bashrc
# Defines only the `c` wrapper and completion; no other bash options are changed.

c() {
    local d tmp rc
    # Temp file keeps cnav in the foreground process group (and preserves
    # NUL-delimited paths, which bash variables cannot store).
    tmp=$(mktemp "${TMPDIR:-/tmp}/cnav.XXXXXX") || return 1
    command cnav --print0 "$@" > "$tmp"
    rc=$?
    if [ "$rc" -ne 0 ]; then
        rm -f -- "$tmp"
        return "$rc"
    fi
    IFS= read -r -d '' d < "$tmp"
    rc=$?
    rm -f -- "$tmp"
    [ "$rc" -eq 0 ] || return 1
    [[ -z $d ]] && return 0
    builtin cd -- "$d" && printf '\033[32m→ %s\033[0m\n' "$PWD"
}

_cnav_complete() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    local line
    COMPREPLY=()
    while IFS= read -r line; do
        [[ -n $line ]] && COMPREPLY[${#COMPREPLY[@]}]=$line
    done < <(command cnav --complete "$cur" 2>/dev/null)
}

complete -F _cnav_complete c
