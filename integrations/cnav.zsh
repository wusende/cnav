# cnav shell integration for zsh
# Install: add `eval "$(cnav init zsh)"` to ~/.zshrc
# Defines only the `c` wrapper and completion; no other zsh options are changed.

c() {
    local d
    if ! IFS= read -r -d $'\0' d < <(command cnav --print0 "$@"); then
        return 1
    fi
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
