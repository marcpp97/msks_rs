# msks login banner. Only an interactive shell on a terminal sees it; `msks shell WS -- cmd`,
# `-T`, pipes and the agents do not. Silence it with ~/.hushlogin or MSKS_NOLOGO=1.
_msks_logo() {
    case $- in *i*) ;; *) return 0 ;; esac
    [ -t 1 ] || return 0
    [ "${TERM:-dumb}" = dumb ] && return 0
    [ -e "$HOME/.hushlogin" ] && return 0
    [ -n "${MSKS_NOLOGO:-}" ] && return 0
    [ -n "${MSKS_LOGO_SHOWN:-}" ] && return 0
    MSKS_LOGO_SHOWN=1; export MSKS_LOGO_SHOWN

    if [ -z "${NO_COLOR:-}" ]; then
        E=$(printf '\033')
        bar="$E[38;5;208m"; dim="$E[38;5;244m"; txt="$E[38;5;252m"; end="$E[0m"
        g1="$E[38;5;51m"; g2="$E[38;5;75m"; g3="$E[38;5;141m"
    else
        bar=; dim=; txt=; end=; g1=; g2=; g3=
    fi

    ws=$(hostname 2>/dev/null)
    agent=$(cat /etc/msks/agent 2>/dev/null)
    ver=
    if [ -n "$agent" ] && command -v "$agent" >/dev/null 2>&1; then
        ver=$(timeout 3 "$agent" --version 2>/dev/null | head -n 1 | cut -c1-24)
    fi

    printf '\n  %s┏━━━━━━━━━━━━━━┓%s\n' "$bar" "$end"
    printf '  %s┃%s %s┏┳┓┏━┓╻┏ ┏━┓%s %s┃%s   %smsks%s %s·%s %sagent in a box%s\n' "$bar" "$end" "$g1" "$end" "$bar" "$end" "$txt" "$end" "$dim" "$end" "$txt" "$end"
    printf '  %s┃%s %s┃┃┃┗━┓┣┻┓┗━┓%s %s┃%s   %sworkspace%s  %s%s%s\n' "$bar" "$end" "$g2" "$end" "$bar" "$end" "$dim" "$end" "$txt" "$ws" "$end"
    if [ -n "$agent" ]; then
        printf '  %s┃%s %s╹ ╹┗━┛╹ ╹┗━┛%s %s┃%s   %sagent%s      %s%s %s%s\n' "$bar" "$end" "$g3" "$end" "$bar" "$end" "$dim" "$end" "$txt" "$agent" "$ver" "$end"
    else
        printf '  %s┃%s %s╹ ╹┗━┛╹ ╹┗━┛%s %s┃%s\n' "$bar" "$end" "$g3" "$end" "$bar" "$end"
    fi
    printf '  %s┗━━━━━━━━━━━━━━┛%s\n\n' "$bar" "$end"
}
_msks_logo
unset -f _msks_logo 2>/dev/null
