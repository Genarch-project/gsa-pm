#!/usr/bin/env bash
set -euo pipefail

gsa=$(realpath "${GSA_TEST_GSA_BIN:-/usr/bin/gsa}")
if (( EUID == 0 )); then
    rc=0
    "$gsa" -Bm --printsrcinfo -p does-not-exist || rc=$?
    [[ $rc == 10 ]]
    printf '%s\n' 'SKIP: native makepkg integration requires an unprivileged user'
    exit 0
fi

fixture=$(mktemp -d "${TMPDIR:-/tmp}/gsa-makepkg-wrapper.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/recipe" "$fixture/tmp" "$fixture/unused-state"
cd "$fixture"

cat >recipe/alternate <<'PKGBUILD'
pkgname=gsa-wrapper-fixture
pkgver=1
pkgrel=1
arch=('any')
build() {
    phase=compile
    capture=recipe
    printf 'fixture workers: %s / %s\n' "$MAKEFLAGS" "$NINJAFLAGS"
    sleep 0.5
}
check() {
    [[ $phase == compile && $capture == recipe ]]
}
package() {
    install -Dm644 /dev/null "$pkgdir/usr/share/gsa-wrapper-fixture/empty"
}
PKGBUILD
cat >makepkg.conf <<'CONF'
CARCH=x86_64
CHOST=x86_64-pc-linux-gnu
PKGEXT=.pkg.tar
SRCEXT=.src.tar
BUILDENV=(!distcc !color !ccache check !sign)
OPTIONS=(!strip !docs !libtool !staticlibs !emptydirs !zipman !purge !debug)
PACKAGER='Fixture <fixture@example.com>'
MAKEFLAGS='-j --keep-going --jobs=19'
NINJAFLAGS='-j19 -v'
PACMAN_AUTH=(env)
CONF
cat >pacman-stub <<'PACMAN'
#!/usr/bin/env bash
[[ $1 == --color && $2 == never && $3 == -U ]] || exit 91
printf 'native fixture prompt [Y/n] '
read -r answer
printf 'native fixture accepted %s\n' "$answer"
[[ $answer == y ]]
PACMAN
chmod +x pacman-stub

export GSA_STATE_DIR="$fixture/unused-state"
export GSA_CPU_THREADS=4 GSA_MEMORY_GIB=40 GSA_BUILD_HISTORY=off
export TMPDIR=tmp
args=(--config "$fixture/makepkg.conf" --dir recipe -p alternate)
makepkg "${args[@]}" --printsrcinfo >native.srcinfo
"$gsa" -Bm "${args[@]}" --printsrcinfo >wrapper.srcinfo
cmp native.srcinfo wrapper.srcinfo
"$gsa" -Bm "${args[@]}" --verifysource --nodeps >verify.log 2>&1
"$gsa" -Bm "${args[@]}" --nodeps --force MAKEFLAGS=-j1 >explicit.log 2>&1
grep -q -- 'fixture workers: -j1 / -v -j3' explicit.log
bsdtar -xOf recipe/gsa-wrapper-fixture-1-1-any.pkg.tar .PKGINFO >pkginfo
grep -q '^packager = Fixture <fixture@example.com>$' pkginfo

printf -v command '%q ' "$gsa" -Bm "${args[@]}" --nodeps --force --nocolor --install "PACMAN=$fixture/pacman-stub"
printf 'y\n' | env -u NO_COLOR TERM=xterm timeout 25s script -qefc "$command" /dev/null >terminal.log
grep -q 'Progress:' terminal.log
grep -q -- 'fixture workers: --keep-going -j3 / -v -j3' terminal.log
grep -q 'native fixture prompt .*native fixture accepted y' terminal.log
printf -v plain_command '%q ' "$gsa" -Bm "${args[@]}" --nodeps --force
env -u NO_COLOR TERM=xterm timeout 25s script -qefc "$plain_command" /dev/null >plain-terminal.log
grep -q 'Progress:' plain-terminal.log
python3 - <<'PYTHON'
from pathlib import Path
import re

output = Path("terminal.log").read_bytes()
assert not re.search(rb"\x1b\[[0-9;]*m", output), "makepkg --nocolor must apply to the dashboard"
assert not re.search(rb"\x1b\[[0-9;]*m", Path("plain-terminal.log").read_bytes()), "makepkg !color must apply to the dashboard"
assert output.rindex(b"\x1b[?25h") < output.index(b"native fixture prompt")
PYTHON
[[ -z $(find unused-state -mindepth 1 -print -quit) ]]
printf '%s\n' 'PASS: native makepkg forwarding, sizing, dashboard handoff and no GSA state'
