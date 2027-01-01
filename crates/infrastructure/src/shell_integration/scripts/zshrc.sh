# @author kongweiguang
# Only the original zshrc file is loaded; the hooks are concatenated separately, allowing for reuse by both local wrappers and remote bootstrap processes.

if [[ -r "$ZDOTDIR/.zshrc" ]]; then
    source "$ZDOTDIR/.zshrc"
fi
__kerminal_user_zdotdir=${ZDOTDIR:-$HOME}

# The first shell that logs in will be allowed to read the.zlogin/.zlogout files. Sub-shells will not reload any temporary hooks again.
ZDOTDIR=$__kerminal_user_zdotdir
