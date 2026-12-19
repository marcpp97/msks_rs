# Prompt: user@workspace:/full/path$ in colour (green user, red for root, blue path).
# Only for an interactive shell; NO_COLOR gives the same prompt without colour.
case $- in *i*) ;; *) return 0 ;; esac
if [ -z "${NO_COLOR:-}" ]; then
    _e=$(printf '\033')
    if [ "$(id -u)" = 0 ]; then _u="${_e}[1;31m"; else _u="${_e}[1;32m"; fi
    PS1="\\[${_u}\\]\\u@\\h\\[${_e}[0m\\]:\\[${_e}[1;34m\\]\$PWD\\[${_e}[0m\\]\\\$ "
    unset _u _e
else
    PS1='\u@\h:$PWD\$ '
fi
