# Runs in the place of a build, and writes the environment that the build would
# have, as Bash code that makes it again. Only Bash itself is sure to be there.
set -e
if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then
    . "$NIX_ATTRS_SH_FILE"
    # Nix leaves the name as it is here, and only here.
    name=${name%-env}
fi
export IN_NIX_SHELL=impure
export dontAddDisableDepTrack=1
if [ -n "${stdenv-}" ]; then . "$stdenv/setup"; fi

__rhizo_variables() {
    local __rhizo_letter __rhizo_text
    for __rhizo_letter in {a..z} {A..Z} _; do
        eval "set -- \"\${!$__rhizo_letter@}\""
        for __rhizo_name; do
            case $__rhizo_name in
            # Of this script, or of each Bash.
            __rhizo_* | _ | BASH* | COMP_* | DIRSTACK | EPOCH* | EUID | FUNCNAME | GROUPS | HISTCMD | HOSTNAME) continue ;;
            LINENO | PIPESTATUS | PPID | PWD | RANDOM | SECONDS | SHELLOPTS | SHLVL | SRANDOM | UID) continue ;;
            # Of the sandbox.
            HOME | NIX_BUILD_TOP | NIX_ENFORCE_PURITY | NIX_LOG_FD | NIX_REMOTE | SSL_CERT_FILE) continue ;;
            TEMP | TEMPDIR | TERM | TMP | TMPDIR | TZ) continue ;;
            esac
            __rhizo_text=$(declare -p "$__rhizo_name")
            case $__rhizo_text in
            # Also if a function runs this code.
            "declare -a"* | "declare -A"*) printf '%s\n' "declare -g${__rhizo_text#declare -}" ;;
            "declare -x"*) printf 'export %s=%q\n' "$__rhizo_name" "${!__rhizo_name}" ;;
            "declare --"*) printf '%s=%q\n' "$__rhizo_name" "${!__rhizo_name}" ;;
            esac
        done
    done
}

# `${!a@}` leaves these out. Some are only declared, and get a value as in Nix.
__rhizo_empty_arrays() {
    local __rhizo_line __rhizo_name
    while read -r __rhizo_line; do
        __rhizo_name=${__rhizo_line#declare -[aA] }
        __rhizo_name=${__rhizo_name%"=()"}
        case $__rhizo_name in
        *[!A-Za-z0-9_]* | __rhizo_* | BASH_* | DIRSTACK | FUNCNAME | GROUPS) continue ;;
        esac
        # The line could also be in the text of another variable.
        if [ "$(declare -p "$__rhizo_name" 2>/dev/null)" = "$__rhizo_line" ]; then
            printf '%s=()\n' "declare -g${__rhizo_line:9:1} $__rhizo_name"
        fi
    done <<<"$(declare -p)"
}

__rhizo_functions() {
    local __rhizo_name
    while read -r _ _ __rhizo_name; do
        case $__rhizo_name in
        __rhizo_*) ;;
        *) declare -f "$__rhizo_name" ;;
        esac
    done <<<"$(declare -F)"
}

__rhizo_environment() {
    __rhizo_variables
    __rhizo_empty_arrays
    __rhizo_functions
    if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then
        printf '__rhizo_attrs_sh=%q\n' "$(<"$NIX_ATTRS_SH_FILE")"
        printf '__rhizo_attrs_json=%q\n' "$(<"$NIX_ATTRS_JSON_FILE")"
    fi
}

# With structured attributes, `outputs` has the paths, or else the names.
__rhizo_outputs=()
if [ -e "${NIX_ATTRS_SH_FILE-}" ]; then
    __rhizo_outputs=("${outputs[@]}")
else
    for __rhizo_name in ${outputs-out}; do __rhizo_outputs+=("${!__rhizo_name}"); done
fi
for __rhizo_output in "${__rhizo_outputs[@]}"; do : >"$__rhizo_output"; done
__rhizo_environment >"${__rhizo_outputs[0]}"
