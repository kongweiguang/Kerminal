# @author kongweiguang
# The prompt and command states are appended to the existing sequence of hooks. The user’s configuration directory or commands remain unchanged.

if [[ -o interactive && ${__kerminal_shell_integration_active-0} != 1 ]]; then
    typeset -g __kerminal_shell_integration_active=1
    typeset -g __kerminal_prompt_ready=0
    typeset -g __kerminal_command_active=0
    typeset -g __kerminal_edit_nonce='__KERMINAL_EDIT_NONCE__'

    # After setting these function options, encode the data byte by byte. This helps prevent changes in the protocol index caused by user-defined options such as KSH_ARRAYS.
    # @author kongweiguang
    __kerminal_edit_encode() {
        emulate -L zsh
        local LC_ALL=C __ke_text=$1 __ke_char __ke_hex
        local -i __ke_i
        __kerminal_edit_encoded=
        for ((__ke_i=1; __ke_i<=${#__ke_text}; __ke_i++)); do
            __ke_char=${__ke_text[__ke_i]}
            case $__ke_char in
                [a-zA-Z0-9/._~-]) __kerminal_edit_encoded+=$__ke_char ;;
                *)
                    # To maintain consistency with bash, only the lower two bytes are retained. On different platforms, the handling of the higher bytes in ZSH may vary.
                    builtin printf -v __ke_hex '%02X' "'$__ke_char"
                    __kerminal_edit_encoded+=%${__ke_hex: -2}
                    ;;
            esac
        done
    }

    # In the C locale, use the UTF-8 byte ordering scheme. Keep the Shell options consistent with the user's locale, as this will not affect the protocol restrictions.
    # @author kongweiguang
    __kerminal_edit_within_limit() {
        emulate -L zsh
        local LC_ALL=C __ke_scalar
        (( ${#1} <= 16000 )) || return 1
        __ke_scalar=${1//[$'\200'-$'\277']/}
        (( ${#__ke_scalar} <= 4000 ))
    }

    # ZLE preserves BUFFER/CURSOR; with MULTIBYTE enabled CURSOR is scalar-based, otherwise the protocol layer validates byte boundaries.
    # @author kongweiguang
    __kerminal_edit_snapshot() {
        local __ke_unit=byte __ke_line __ke_cwd __ke_version
        [[ ${__kerminal_prompt_ready-0} == 1 ]] || return 0
        if ! __kerminal_edit_within_limit "$BUFFER"; then
            __kerminal_edit_encode "$ZSH_VERSION"
            builtin printf '\e]6977;Kerminal;1;R;%s;zsh;input_too_long;%s\a' "$__kerminal_edit_nonce" "$__kerminal_edit_encoded"
            zle redisplay
            return 0
        fi
        [[ -o multibyte ]] && __ke_unit=scalar
        __kerminal_edit_encode "$BUFFER"; __ke_line=$__kerminal_edit_encoded
        __kerminal_edit_encode "$PWD"; __ke_cwd=$__kerminal_edit_encoded
        __kerminal_edit_encode "$ZSH_VERSION"; __ke_version=$__kerminal_edit_encoded
        builtin printf '\e]6977;Kerminal;1;S;%s;zsh;%s;%s;%s;%s;%s;0\a' "$__kerminal_edit_nonce" "$__ke_unit" "$CURSOR" "$__ke_version" "$__ke_cwd" "$__ke_line"
        zle redisplay
    }

    # No modification to users’ existing key mappings will be performed. All commonly used keymaps must be empty before any enhancements to readability can be applied.
    typeset -g __kerminal_edit_installed=1
    for __ke_map in emacs viins vicmd; do
        __ke_binding=$(bindkey -M "$__ke_map" $'\e[24;8~')
        [[ $__ke_binding == *' undefined-key' ]] || __kerminal_edit_installed=0
    done
    if [[ $__kerminal_edit_installed == 1 ]]; then
        zle -N __kerminal_edit_snapshot
        for __ke_map in emacs viins vicmd; do
            bindkey -M "$__ke_map" $'\e[24;8~' __kerminal_edit_snapshot
        done
    fi
    __kerminal_edit_encode "$ZSH_VERSION"
    builtin printf '\e]6977;Kerminal;1;H;%s;zsh;%s;%s\a' "$__kerminal_edit_nonce" "$__kerminal_edit_installed" "$__kerminal_edit_encoded"

    # The URI should be encoded in UTF8 format; no external commands are required. Special directory names must not contain OSC terminators.
    # @author kongweiguang
    __kerminal_report_directory() {
        local LC_ALL=C
        local __kerminal_directory=$PWD __kerminal_uri= __kerminal_char __kerminal_encoded
        local -i __kerminal_index
        for ((__kerminal_index=1; __kerminal_index<=${#__kerminal_directory}; __kerminal_index++)); do
            __kerminal_char=${__kerminal_directory[__kerminal_index]}
            case $__kerminal_char in
                [a-zA-Z0-9/._~-]) __kerminal_uri+=$__kerminal_char ;;
                *)
                    # Same as __kerminal_edit_encode: Uniformly extract the low bytes, to avoid the use of extended hexadecimal notation in URIs.
                    builtin printf -v __kerminal_encoded '%02X' "'$__kerminal_char"
                    __kerminal_uri+=%${__kerminal_encoded: -2}
                    ;;
            esac
        done
        builtin printf '\e]7;file://%s\a' "$__kerminal_uri"
    }

    __kerminal_capture_prompt_status() {
        local command_status=$?
        if [[ ${__kerminal_command_active-0} == 1 ]]; then
            print -rn -- $'\e]133;D;'"$command_status"$'\a'
            __kerminal_command_active=0
        fi
        return 0
    }

    # A is only displayed along with the actual prompt, to avoid confusion between the same input
    # and a new epoch when ZLE redraws the PS1. This feature remains compatible with older versions
    # of the system, which use precise PS1 prefixes. B remains at the end of the prompt, and the
    # current directory name is obtained using PWD after all user commands have been executed.
    # @author kongweiguang
    __kerminal_finish_prompt() {
        __kerminal_report_directory
        PS1=${PS1-}
        PS1=${PS1#$'%{\e]133;A\a%}'}
        case ${PS1-} in
            *'133;B'*) ;;
            *) PS1="${PS1-}"$'%{\e]133;B\a%}' ;;
        esac
        builtin printf '\e]133;A\a'
        __kerminal_prompt_ready=1
    }

    __kerminal_start_command() {
        if [[ ${__kerminal_prompt_ready-0} == 1 ]]; then
            __kerminal_prompt_ready=0
            __kerminal_command_active=1
            print -rn -- $'\e]133;C\a'
        fi
        return 0
    }

    typeset -ga precmd_functions preexec_functions
    precmd_functions=(__kerminal_capture_prompt_status ${precmd_functions:#__kerminal_capture_prompt_status})
    precmd_functions+=(__kerminal_finish_prompt)
    preexec_functions=(__kerminal_start_command ${preexec_functions:#__kerminal_start_command})
fi
