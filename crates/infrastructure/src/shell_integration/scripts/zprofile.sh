# @author kongweiguang
# The user’s profile, who is logged in to the shell, must execute before the temporary hook script. This execution order should remain unchanged.

if [[ -r "$ZDOTDIR/.zprofile" ]]; then
    source "$ZDOTDIR/.zprofile"
fi
__kerminal_user_zdotdir=${ZDOTDIR:-$HOME}
ZDOTDIR=$__kerminal_hook_zdotdir
