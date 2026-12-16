# cnav shell integration for fish
# Install: `cnav init fish | source` (or put it in ~/.config/fish/config.fish)
# Defines only the `c` wrapper and completion; no other fish options are changed.

function c --description 'Smart cd (cnav TUI)'
    set -l d
    command cnav --print0 $argv | read -z d
    set -l rc $pipestatus[1]
    if test $rc -ne 0
        return $rc
    end
    if test -z "$d"
        return 0
    end
    builtin cd -- "$d"
    and printf '\033[32m→ %s\033[0m\n' "$PWD"
end

complete -c c -f -a '(command cnav --complete (commandline -ct))'
