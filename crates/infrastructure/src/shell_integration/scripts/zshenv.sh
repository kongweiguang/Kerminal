# @author kongweiguang
# The user's files are accessed through a temporary ZDOTDIR wrapper, without any changes being made to the configuration files in the home directory.

if [[ -r "$ZDOTDIR/.zshenv" ]]; then
    source "$ZDOTDIR/.zshenv"
fi
__kerminal_user_zdotdir=${ZDOTDIR:-$HOME}
ZDOTDIR=$__kerminal_hook_zdotdir
