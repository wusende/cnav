# cnav shell integration for bash
# Install: add `eval "$(cnav init bash)"` to ~/.bashrc
# Defines only the `c` wrapper and completion; no other bash options are changed.

c() {
    local d
    if ! IFS= read -r -d '' d < <(command cnav --print0 "$@"); then
        return 1
    fi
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
