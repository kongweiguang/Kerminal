# @author kongweiguang
# This file is read after the original.bashrc file. It merely surrounds the prompt and command lines, without interfering with the user’s actual commands.

if [[ ${__kerminal_shell_integration_active-0} != 1 ]]; then
    # PROMPT_COMMAND of the read-only or associative array type cannot be concatenated
    # transparently. In such cases, installation is abandoned directly. The “declare” flag can be
    # combined with “-ar” or “-arx”. Only the flag part is checked, not the actual value of the
    # variable.
    __kerminal_prompt_declaration=$(declare -p PROMPT_COMMAND 2>/dev/null) || __kerminal_prompt_declaration=
    __kerminal_prompt_flags=${__kerminal_prompt_declaration#declare -}
    __kerminal_prompt_flags=${__kerminal_prompt_flags%% *}
    case $__kerminal_prompt_flags in
        *r*|*A*) return 0 ;;
    esac

    # The URI is encoded in UTF8 byte order. Only shell-builtin functions are used; the control bytes within the directory will not be treated as terminal protocol characters.
    # @author kongweiguang
    __kerminal_report_directory() {
        local __kerminal_dir_status=$?
        local LC_ALL=C
        local __kerminal_directory=$PWD __kerminal_uri= __kerminal_char __kerminal_encoded __kerminal_index
        for ((__kerminal_index=0; __kerminal_index<${#__kerminal_directory}; __kerminal_index++)); do
            __kerminal_char=${__kerminal_directory:__kerminal_index:1}
            case $__kerminal_char in
                [a-zA-Z0-9/._~-]) __kerminal_uri+=$__kerminal_char ;;
                *)
                    # Same as __kerminal_edit_encode: bash 3.2 sign-extends non-ASCII bytes, so only the two low-byte digits are taken.
                    builtin printf -v __kerminal_encoded '%02X' "'$__kerminal_char"
                    __kerminal_uri+=%${__kerminal_encoded: -2}
                    ;;
            esac
        done
        builtin printf '\e]7;file://%s\a' "$__kerminal_uri"
        return "$__kerminal_dir_status"
    }

    __kerminal_return_status() {
        return "$1"
    }

    # Does not override any existing user DEBUG traps or read-only PS1 settings. In such cases, it
    # simply reports the OSC 7 directory using PROMPT_COMMAND. This prevents disruption to
    # frameworks like starship/atuin/bash-preexec, while still ensuring that SFTP can continue to
    # use the terminal directory as its base path.
    __kerminal_prompt_string_declaration=$(declare -p PS1 2>/dev/null) || __kerminal_prompt_string_declaration=
    __kerminal_prompt_string_flags=${__kerminal_prompt_string_declaration#declare -}
    __kerminal_prompt_string_flags=${__kerminal_prompt_string_flags%% *}
    __kerminal_can_install_osc133=1
    if [[ -n $(trap -p DEBUG) ]]; then
        __kerminal_can_install_osc133=0
    fi
    case $__kerminal_prompt_string_flags in
        *r*) __kerminal_can_install_osc133=0 ;;
    esac

    if [[ $__kerminal_can_install_osc133 != 1 ]]; then
        __kerminal_shell_integration_active=1
        case $__kerminal_prompt_flags in
            *a*)
                PROMPT_COMMAND=("${PROMPT_COMMAND[@]}" __kerminal_report_directory)
                ;;
            *)
                __kerminal_user_prompt_command=${PROMPT_COMMAND-}
                PROMPT_COMMAND='__kerminal_dir_cmd_status=$?; if [[ -n ${__kerminal_user_prompt_command-} ]]; then __kerminal_return_status "$__kerminal_dir_cmd_status"; eval "$__kerminal_user_prompt_command"; fi; __kerminal_report_directory; __kerminal_return_status "$__kerminal_dir_cmd_status"'
                ;;
        esac
    else
        __kerminal_shell_integration_active=1
    __kerminal_prompt_ready=0
    __kerminal_command_active=0
    __kerminal_command_status=0
    __kerminal_edit_nonce='__KERMINAL_EDIT_NONCE__'
    __kerminal_edit_pid=$BASHPID

    # The output fields are stored using percent notation and UTF-8 byte encoding. Variables are used to capture the results, thereby avoiding any changes in the editor’s state due to command substitution.
    # @author kongweiguang
    __kerminal_edit_encode() {
        local LC_ALL=C __ke_text=$1 __ke_char __ke_hex __ke_i
        __kerminal_edit_encoded=
        for ((__ke_i=0; __ke_i<${#__ke_text}; __ke_i++)); do
            __ke_char=${__ke_text:__ke_i:1}
            case $__ke_char in
                [a-zA-Z0-9/._~-]) __kerminal_edit_encoded+=$__ke_char ;;
                *)
                    # MacOS comes with Bash 3.2. For bytes equal to or greater than 0x80, they are
                    # treated as signed numbers. The %02X format only ensures a minimum width;
                    # therefore, invalid escape sequences like %FFFFFFFFFFFFFFE4 may be displayed.
                    # Only the last two bytes of such values are considered.
                    builtin printf -v __ke_hex '%02X' "'$__ke_char"
                    __kerminal_edit_encoded+=%${__ke_hex: -2}
                    ;;
            esac
        done
    }

    # In the C locale, using UTF-8 byte counting allows the same 4000 scalar limit to be applied regardless of the user's locale setting.
    # @author kongweiguang
    __kerminal_edit_within_limit() {
        local LC_ALL=C __ke_scalar
        (( ${#1} <= 16000 )) || return 1
        __ke_scalar=${1//[$'\200'-$'\277']/}
        (( ${#__ke_scalar} <= 4000 ))
    }

    # READLINE_POINT is a character position in the current locale; slice the prefix first then convert to byte count, avoiding a CJK cursor landing mid-UTF-8.
    # @author kongweiguang
    __kerminal_edit_snapshot() {
        local __ke_status=$? __ke_line __ke_cwd __ke_version __ke_prefix __ke_cursor
        [[ $BASHPID == "$__kerminal_edit_pid" && ${__kerminal_prompt_ready-0} == 1 ]] || return "$__ke_status"
        if ! __kerminal_edit_within_limit "$READLINE_LINE"; then
            __kerminal_edit_encode "$BASH_VERSION"
            builtin printf '\e]6977;Kerminal;1;R;%s;bash;input_too_long;%s\a' "$__kerminal_edit_nonce" "$__kerminal_edit_encoded"
            return "$__ke_status"
        fi
        __ke_prefix=${READLINE_LINE:0:READLINE_POINT}
        local LC_ALL=C
        __ke_cursor=${#__ke_prefix}
        __kerminal_edit_encode "$READLINE_LINE"; __ke_line=$__kerminal_edit_encoded
        __kerminal_edit_encode "$PWD"; __ke_cwd=$__kerminal_edit_encoded
        __kerminal_edit_encode "$BASH_VERSION"; __ke_version=$__kerminal_edit_encoded
        builtin printf '\e]6977;Kerminal;1;S;%s;bash;byte;%s;%s;%s;%s;0\a' "$__kerminal_edit_nonce" "$__ke_cursor" "$__ke_version" "$__ke_cwd" "$__ke_line"
        return "$__ke_status"
    }

    # First, check all modes before installing. Any failures will not be declared as usable. The
    # rollback only removes the keys that were not bound during this round of confirmation. The
    # actual name of the vi-insert mode is vi-insert. You cannot use vi-insertion, as it is not
    # supported by Readline.
    # @author kongweiguang
    __kerminal_edit_install() {
        local __ke_map __ke_flag __ke_listing __ke_rollback
        local -a __ke_installed_maps=()
        for __ke_map in emacs-standard vi-insert vi-command; do
            for __ke_flag in -p -s -X; do
                __ke_listing=$(builtin bind -m "$__ke_map" "$__ke_flag" 2>/dev/null) || return 1
                case $__ke_listing in *'"\e[24;8~":'*) return 1 ;; esac
            done
        done
        for __ke_map in emacs-standard vi-insert vi-command; do
            if ! builtin bind -m "$__ke_map" -x '"\e[24;8~":__kerminal_edit_snapshot' 2>/dev/null; then
                for __ke_rollback in "${__ke_installed_maps[@]}"; do
                    builtin bind -m "$__ke_rollback" -r '\e[24;8~' 2>/dev/null || :
                done
                return 1
            fi
            __ke_installed_maps+=("$__ke_map")
        done
    }
    __kerminal_edit_installed=0
    if __kerminal_edit_install; then __kerminal_edit_installed=1; fi
    __kerminal_edit_encode "$BASH_VERSION"
    builtin printf '\e]6977;Kerminal;1;H;%s;bash;%s;%s\a' "$__kerminal_edit_nonce" "$__kerminal_edit_installed" "$__kerminal_edit_encoded"

    __kerminal_capture_status() {
        __kerminal_command_status=$?
        __kerminal_prompt_ready=0
    }

    # A is only emitted when a prompt round actually begins. It cannot be set to PS1 status (since
    # it will be repainted by bind-x). Otherwise, read-only snapshots would still cause the epoch to
    # advance. B remains after the prompt text. The receiver treats any repetition of A as an
    # attempt to repaint the text. Even if Ctrl+C/Enter is pressed, there will still be a new
    # instance of A.
    # @author kongweiguang
    __kerminal_finish_prompt() {
        if [[ ${__kerminal_command_active-0} == 1 ]]; then
            builtin printf '\e]133;D;%s\a' "${__kerminal_command_status-1}"
            __kerminal_command_active=0
        fi
        __kerminal_report_directory
        # Compatible with PS1 devices that already come with the same standard packaging. Only the exact starting sequence is removed; the rest of the prompt text remains unchanged, and no other user-specific modifications are required.
        PS1=${PS1-'\s-\v\$ '}
        PS1=${PS1#'\[\e]133;A\a\]'}
        case ${PS1-} in
            *'\[\e]133;B\a\]'*) ;;
            *) PS1=${PS1-'\s-\v\$ '}'\[\e]133;B\a\]' ;;
        esac
        builtin printf '\e]133;A\a'
        __kerminal_prompt_ready=1
    }

    __kerminal_debug() {
        case ${BASH_COMMAND-} in
            __kerminal_capture_status*|__kerminal_finish_prompt*|__kerminal_debug*|__kerminal_edit_*) return 0 ;;
        esac
        if [[ ${__kerminal_prompt_ready-0} == 1 ]]; then
            __kerminal_prompt_ready=0
            __kerminal_command_active=1
            builtin printf '\e]133;C\a'
        fi
        return 0
    }

    case $__kerminal_prompt_flags in
        *a*)
            PROMPT_COMMAND=(__kerminal_capture_status "${PROMPT_COMMAND[@]}" __kerminal_finish_prompt)
            trap '__kerminal_debug' DEBUG
            ;;
        *)
            __kerminal_user_prompt_command=${PROMPT_COMMAND-}
            PROMPT_COMMAND='__kerminal_capture_status; if [[ -n ${__kerminal_user_prompt_command-} ]]; then eval "$__kerminal_user_prompt_command"; fi; __kerminal_finish_prompt'
            trap '__kerminal_debug' DEBUG
            ;;
    esac
    fi
fi
