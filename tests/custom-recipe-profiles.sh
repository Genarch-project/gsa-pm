#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib/fixture-lib.bash"
source "$gsa_repo_root/tests/lib/rr-v2.bash"

engine=$(realpath "${GSA_TEST_GSA_BIN:-$(command -v gsa)}")
fixture=$(mktemp -d)
trap '/usr/bin/sudo -n rm -rf -- "$fixture" 2>/dev/null || rm -rf -- "$fixture"' EXIT
export HOME="$fixture/home" XDG_CACHE_HOME="$fixture/cache" XDG_DATA_HOME="$fixture/data"
export GSA_CONF="$fixture/settings" GSA_STATE_DIR="$fixture/state"
mkdir -p "$HOME"
printf 'build_dir = %s/build\nsrcdest = %s/sources\n' "$fixture" "$fixture" >"$GSA_CONF"

ws="$fixture/workspace"
make_workspace "$ws"
add_package "$ws" example
cd "$ws"
cat > packages/example/PKGBUILD <<'PKG'
pkgname=example
pkgver=1
pkgrel=1
arch=('any')
package() { :; }
PKG
makepkg --dir packages/example --printsrcinfo > packages/example/.SRCINFO
cp packages/example/PKGBUILD "$fixture/base"
custom=( "$engine" -M --machine --custom-recipe )
profile=$("${custom[@]}" init example tuned)
test "$profile" = "$XDG_DATA_HOME/gsa/custom-recipe/example/tuned"
sed 's/pkgver=1/pkgver=2/' "$fixture/base" > "$fixture/changed"
diff -u --label a/PKGBUILD --label b/PKGBUILD "$fixture/base" "$fixture/changed" > "$profile/PKGBUILD.patch" || [ "$?" = 1 ]
digest=$("${custom[@]}" validate example tuned | awk '$3 == "validated" { print $4 }')
[[ "$digest" =~ ^[[:xdigit:]]{64}$ ]]
"$engine" -B --dry-run --machine --no-build-dir-prompt example >"$fixture/bundled" 2>&1
grep -F -- '--recipe-profile-pin example=stock' "$fixture/bundled"
"${custom[@]}" default example tuned
if "$engine" -B --dry-run --machine --no-build-dir-prompt --recipe-profile-pin example=stock example >"$fixture/new-default" 2>&1; then
    cat "$fixture/new-default" >&2
    exit 1
fi
grep -Fi 'fresh plan' "$fixture/new-default"
"${custom[@]}" list example | grep -Fx 'example tuned default'
"$engine" -B --dry-run --machine --no-build-dir-prompt example >"$fixture/plan" 2>&1
grep -F -- "--recipe-profile-pin example=$digest" "$fixture/plan"
cmp packages/example/PKGBUILD "$fixture/base"

# After a working file is edited, a previously pinned replay must refuse.
printf 'changed\n' > "$profile/files/extra"
if "$engine" -B --dry-run --machine --no-build-dir-prompt --recipe-profile-pin "example=$digest" example >"$fixture/drift" 2>&1; then
    cat "$fixture/drift" >&2
    exit 1
fi
grep -Fi 'fresh plan' "$fixture/drift"
"$engine" -B --dry-run --machine --no-build-dir-prompt --recipe-profile example=stock example >"$fixture/stock" 2>&1
grep -F -- 'example=stock' "$fixture/stock"
test ! -e "$GSA_STATE_DIR"

# Explicit rebase moves the base without throwing away the local patch.
rm "$profile/files/extra"
printf '\n# new upstream revision\n' >> packages/example/PKGBUILD
"${custom[@]}" rebase example tuned
cmp packages/example/PKGBUILD "$profile/PKGBUILD.base"
next=$("${custom[@]}" validate example tuned | awk '$3 == "validated" { print $4 }')
[[ "$next" =~ ^[[:xdigit:]]{64}$ && "$next" != "$digest" ]]
grep -Eq 'pkgver = 2$' "$profile/.SRCINFO"
"$engine" -B --dry-run --machine --no-build-dir-prompt example >"$fixture/rebased" 2>&1
grep -F -- "--recipe-profile-pin example=$next" "$fixture/rebased"

# Run the real supervisor with isolated state, a synthetic pacman database
# and a makepkg oracle. Profile and stock builds publish to different roots.
if ! /usr/bin/sudo -n true; then
    echo 'SKIP custom recipe live build checks require sudo for an isolated fixture'
    exit 0
fi
rr2_stub_knob GSA_FAKE_CUSTOM_BUILD_LOG 'custom recipe makepkg oracle log'
export GSA_FAKE_CUSTOM_BUILD_LOG="$fixture/makepkg.log"
export PATH="$ws/bin:$PATH"
fixture_installed "$ws"
printf "DBPath = %s/db\n" "$ws" >>"$ws/pacman.conf"
stub_pacman "$ws"
stub_sudo "$ws"
cat >"$ws/bin/makepkg" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case " $* " in
    *" --verifysource "*) exit 0 ;;
esac
config=
for ((i=1; i<=$#; i++)); do
    if [ "${!i}" = --config ]; then
        j=$((i+1))
        config=${!j}
        break
    fi
done
[ -n "$config" ]
# The composite is produced by GSA from inert settings.
source "$config"
kind=stock
if [ -f extra ]; then
    grep -Fxq extra-profile-asset extra
    kind=profile
    [[ " $* " == *" --check "* ]]
    [[ "$CFLAGS" == *"-DGSA_PROFILE_FIXTURE"* ]]
    [ "$GSA_BUILD_JOBS" -le 2 ]
fi
version=$(sed -n 's/^pkgver=//p' PKGBUILD)
printf '%s %s %s\n' "$kind" "$version" "$PKGDEST" >>"$GSA_FAKE_CUSTOM_BUILD_LOG"
mkdir -p "$PKGDEST"
printf 'pkgbase = example\npkgname = example\npkgver = %s-1\narch = any\n' "$version" >.PKGINFO
tar --zstd -cf "$PKGDEST/example-$version-1-any.pkg.tar.zst" .PKGINFO
STUB
chmod +x "$ws/bin/makepkg"
printf 'extra-profile-asset\n' >"$profile/files/extra"
sed -i '/^\[build\]/,$d' "$profile/profile.toml"
printf '\n[build]\nchecks = true\njobs = 2\nextra_cflags = "-DGSA_PROFILE_FIXTURE"\n' >>"$profile/profile.toml"
# Validate with native makepkg by temporarily putting its directory first.
PATH="/usr/bin:$PATH" "${custom[@]}" validate example tuned
run_live() {
    /usr/bin/sudo -n XDG_DATA_HOME="$XDG_DATA_HOME" XDG_CACHE_HOME="$XDG_CACHE_HOME" \
        GSA_CONF="$GSA_CONF" GSA_STATE_DIR="$GSA_STATE_DIR" \
        GSA_BUILD_HISTORY=off GSA_FAKE_CUSTOM_BUILD_LOG="$GSA_FAKE_CUSTOM_BUILD_LOG" \
        PATH="$PATH" "$engine" -B --machine --no-sync --no-build-dir-prompt \
        "$@" example
}
run_live --recipe-profile example=tuned >"$fixture/live-profile" 2>&1 || {
    cat "$fixture/live-profile" >&2; exit 1;
}
run_live --recipe-profile example=stock >"$fixture/live-stock" 2>&1 || {
    cat "$fixture/live-stock" >&2; exit 1;
}
[ "$(rr2_outcome example status <"$fixture/live-profile")" = succeeded ]
[ "$(rr2_outcome example status <"$fixture/live-stock")" = succeeded ]
read -r kind version tuned_dest <"$GSA_FAKE_CUSTOM_BUILD_LOG"
[ "$kind" = profile ] && [ "$version" = 2 ]
read -r kind version stock_dest < <(sed -n '2p' "$GSA_FAKE_CUSTOM_BUILD_LOG")
[ "$kind" = stock ] && [ "$version" = 1 ]
[ "$stock_dest" != "$tuned_dest" ]
test -f "$tuned_dest/example-2-1-any.pkg.tar.zst"
test -f "$stock_dest/example-1-1-any.pkg.tar.zst"

# A dependency found only in validated profile metadata must enter the
# effective plan. A bundled build sees the original dependency list.
add_package "$ws" helper
cat > packages/helper/PKGBUILD <<'PKG'
pkgname=helper
pkgver=1
pkgrel=1
arch=('any')
package() { :; }
PKG
/usr/bin/makepkg --dir packages/helper --printsrcinfo > packages/helper/.SRCINFO
sed "/^arch=/a depends=('helper')" "$profile/PKGBUILD.base" >"$fixture/dependency"
diff -u --label a/PKGBUILD --label b/PKGBUILD "$profile/PKGBUILD.base" "$fixture/dependency" >"$profile/PKGBUILD.patch" || [ "$?" = 1 ]
PATH="/usr/bin:$PATH" "${custom[@]}" validate example tuned
for choice in tuned stock; do
    "$engine" -S --dry-run --machine --no-build-dir-prompt --config "$ws/pacman.conf" \
        --recipe-profile "example=$choice" example >"$fixture/deps-$choice" 2>&1 || {
        cat "$fixture/deps-$choice" >&2; exit 1;
    }
done
[ "$(rr2_scalar order <"$fixture/deps-tuned")" = 'helper example' ]
[ "$(rr2_scalar order <"$fixture/deps-stock")" = 'example' ]

for mode in expanded leaf; do
    selection=()
    if [ "$mode" = leaf ]; then selection=(--leaf); fi
    if "$engine" -B --dry-run --machine --no-build-dir-prompt "${selection[@]}" \
        example >"$fixture/archive-deps" 2>&1; then
        cat "$fixture/archive-deps" >&2
        exit 1
    fi
    grep -F 'Install helper first or use -S' "$fixture/archive-deps" || {
        cat "$fixture/archive-deps" >&2
        exit 1
    }
done

# Mixed fetch previews must look for stock local sources in the workspace.
printf 'local file\n' >packages/helper/local.txt
sed -i "/^arch=/a source=('local.txt')\\nsha256sums=('SKIP')" packages/helper/PKGBUILD
/usr/bin/makepkg --dir packages/helper --printsrcinfo >packages/helper/.SRCINFO
"$engine" -Sw --dry-run --machine --config "$ws/pacman.conf" \
    example >"$fixture/fetch-deps" 2>&1 || { cat "$fixture/fetch-deps" >&2; exit 1; }
[ "$(rr2_scalar order <"$fixture/fetch-deps")" = 'helper example' ] || { cat "$fixture/fetch-deps" >&2; exit 1; }
! grep -F 'helper fetch local-source-missing' "$fixture/fetch-deps"
