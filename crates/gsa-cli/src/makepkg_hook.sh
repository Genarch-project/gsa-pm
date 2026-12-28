# Loaded through makepkg's buildenv extension list. At this point makepkg
# has sourced its own config and recipe, and applied command-line overrides.
buildenv_functions+=(_gsa_prepare_local_build)

_gsa_prepare_local_build() {
    (( ! INFAKEROOT && ! REPKG && (BUILDFUNC || CHECKFUNC) )) || return 0

    local assignment sizing
    local makeflags=${MAKEFLAGS:-} ninjaflags=${NINJAFLAGS:-}
    local keep_make=no keep_ninja=no
    for assignment in "${extra_environment[@]}"; do
        case "$assignment" in
            MAKEFLAGS=*|MAKEFLAGS+=*) keep_make=yes ;;
            NINJAFLAGS=*|NINJAFLAGS+=*) keep_ninja=yes ;;
        esac
    done
    if [[ $makeflags == *--jobserver-auth=* || $makeflags == *--jobserver-fds=* ]]; then
        keep_make=yes
        keep_ninja=yes
    fi
    if ! check_option makeflags n && [[ $keep_make == no || $keep_ninja == no ]]; then
        sizing=$("$_GSA_BM_EXE" --internal-makepkg-workers "$BUILDFILE" "${CC:-}" "$makeflags" "$ninjaflags") || sizing=
        local -a settings
        mapfile -t settings <<<"$sizing"
        if [[ ${settings[0]} =~ ^[1-9][0-9]*$ && ${#settings[@]} == 3 ]]; then
            if [[ $keep_make == no && $keep_ninja == no ]]; then
                export GSA_BUILD_JOBS="${settings[0]}"
            fi
            if [[ $keep_make == no ]]; then
                export MAKEFLAGS="${settings[1]}"
            fi
            if [[ $keep_ninja == no ]]; then
                export NINJAFLAGS="${settings[2]}"
            fi
        fi
    fi

    if [[ ${_GSA_BM_DASHBOARD:-} == yes ]]; then
        if [[ ${USE_COLOR:-} == n ]] || ! check_buildenv color y; then
            : >"$_GSA_BM_DIR/no-color"
        fi
        run_build() { _gsa_local_phase build; }
        run_check() { _gsa_local_phase check; }
    fi
}

_gsa_local_phase() {
    # Recipe functions share Bash's dynamic scope. Keep the phase in $1
    # and reserve the descriptor name so ordinary recipe variables stay global.
    local _gsa_bm_capture
    if ! printf '%s\n' "$pkgbase" >"$_GSA_BM_DIR/$1.name" ||
        ! exec {_gsa_bm_capture}>>"$_GSA_BM_DIR/$1.log"; then
        run_function_safe "$1"
        return
    fi
    run_function_safe "$1" >&"$_gsa_bm_capture" 2>&1
    exec {_gsa_bm_capture}>&-
    # The parent acknowledges after clearing the frame, before makepkg
    # continues to fakeroot or speaks directly to the terminal.
    : >"$_GSA_BM_DIR/$1.done"
    while [[ -e $_GSA_BM_DIR/$1.done ]] && kill -0 "$_GSA_BM_PID" 2>/dev/null; do
        sleep 0.05
    done
}
