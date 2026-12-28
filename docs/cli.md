# Command-line guide

GSA uses one uppercase command family, optionally followed by lowercase
action letters. Run `gsa --help` for the options supported by your
installed version. Listings, queries and dry runs work without sudo.
Use `sudo gsa …` from your regular account for build, install and
maintenance writes. Run `gsa -Bm` and the mirror deduplication command
`gsa -Mm` from your regular account.

| Goal | Command |
| --- | --- |
| List recipes in build order | `gsa -Sl @git` |
| Preview a build and install | `gsa -S --dry-run @git` |
| Build and install | `sudo gsa -S @git` |
| Fetch and verify sources | `sudo gsa -Sw @git` or `sudo gsa fetch @git` |
| Build archives | `sudo gsa -B @git` |
| Build a local PKGBUILD with makepkg | `gsa -Bm -s` |
| Install local archives | `sudo gsa -U /path/to/package.pkg.tar.zst` |
| Find managed rebuilds | `gsa -Qu` |
| Upgrade Arch and check managed rebuilds | `sudo gsa -Syu` |

## Select packages

Use a recipe ID, recipe path, installed output name or `@set`. Use
`gsa -Qg` to discover groups and `gsa -Ms` to see sets.
A package base can build several named outputs. When an official or AUR
base has split outputs, name the output that you intend to install.

GSA includes dependencies needed to build the selection and can add
transitive consumers already under GSA management. The listing shows
which consumers it skips. `--leaf` keeps the selection narrow and
retains ABI wave diagnostics. Preview the exact command either way.

Ranges use the 1-based indices from the listing for the same selection.
Quote a range so the shell passes it intact.

```sh
gsa -Sl @git
gsa -S --dry-run @git '2..4'
```

A standalone PKGBUILD path, containing directory or URL is a separate
way to select a recipe. Use it as the sole target and review the recipe
material before invoking GSA, including before a plan.

## Work with a local PKGBUILD

Use `gsa -Bm` as the first argument and run it without `sudo`. Review the
PKGBUILD before invoking it, including before printing metadata. Everything
after `-Bm` uses makepkg's syntax. Use `gsa -Bm --help` for native options.

```sh
gsa -Bm -si
gsa -Bm --nobuild
gsa -Bm --verifysource
gsa -Bm --printsrcinfo > .SRCINFO
gsa -Bm --dir ./recipe -p PKGBUILD.test
```

`--nobuild` downloads, verifies, and extracts sources. `--verifysource`
downloads and verifies without extracting. Redirect `--printsrcinfo` to
save the generated metadata. Makepkg controls configuration, output paths,
prompts, and any privilege escalation requested by `-s` or `-i`.

For an interactive build, the one-lane GSA dashboard displays build
progress while native makepkg prompts and pacman output remain visible.
GSA can size build workers from the local recipe and available resources.
Command-line `MAKEFLAGS=…` and `NINJAFLAGS=…` override sizing for their
respective tools. An active GNU make jobserver or the recipe's `!makeflags`
option leaves native worker settings in effect.
Packages built or installed this way stay outside GSA ownership and
produce no GSA run record.

## Build from Arch or AUR

For an explicit package, GSA looks in the selected GSA catalog or
workspace first, then enabled official Arch repositories, then the AUR.
The official version comes from pacman's local sync databases. When
pacman's databases and installed packages need updating, use a full
upgrade with `sudo gsa -Syu`. `sudo gsa -Sy` refreshes stock package
databases on its own, and `sudo gsa -Su` checks managed rebuilds with
the current databases.

Inspect the plan for the source and version before continuing. For AUR
packages, approve each newly encountered revision, including dependency
recipes. Review the full tree on first use and the diff on subsequent
revisions. At `[y/N]`, Enter declines. If multiple packages satisfy a
virtual dependency, include the provider you intend to use as a target.

You can supply an exact, already-reviewed AUR commit for a build or
fetch. Substitute your package, base and full commit hash.

```sh
sudo gsa -S --aur-pin 'package-base=full-git-commit' package
```

An archive inspection prompt remains a separate decision. Follow the
shown path and inspect the reported findings and inert file copies
before answering. See [Security](../SECURITY.md) for the trust model.

## Customize a managed recipe

Run profile management from your regular user account. Use the recipe ID
and a name you choose for the profile.

```sh
gsa -M --custom-recipe init umbriel-git local-fixes
gsa -M --custom-recipe validate umbriel-git local-fixes
gsa -S --dry-run --recipe-profile umbriel-git=local-fixes umbriel-git
sudo gsa -S --recipe-profile umbriel-git=local-fixes umbriel-git
```

Edit the profile between `init` and `validate`. Review its patch and
payload before validating. Validation runs makepkg to print metadata
as your user, which evaluates the effective PKGBUILD. Validate again
after changing the profile.

Use `gsa -M --custom-recipe list umbriel-git` to list profiles.
Set a default with `gsa -M --custom-recipe default umbriel-git local-fixes`.
An explicit selection wins over the default. Use
`--recipe-profile umbriel-git=stock` to use the bundled recipe for one
run, or `gsa -M --custom-recipe default umbriel-git stock` to clear the
default. The selector also applies to archive-only builds and verified
source fetches.

Check the selected profile in the preview. If a saved run's profile
inputs changed, review the changes and start a fresh plan. See
[profile layout and settings](configuration.md#custom-recipe-profiles).

## Build archives or reuse an existing build

`-S` installs each successful build before its consumers compile. `-B`
writes archives under the configured build root's `pkgs/` directory.
With `-B`, install the workspace dependencies required by the build
first. `-U` installs archives without building. You can select an
explicit path or name a recipe with a complete archive set. `gsa -Qb`
lists retained archives known to GSA.

`--skip` can reuse archives after checking source freshness.
`--skip-built` reuses a complete archive set without an upstream
freshness check and rebuilds when the recipe commit is newer. Choose
one when resuming a known build. To request installation of an archive
even when the installed version matches, use `-Uf` with that archive.

## Inspect installations and maintain state

| Goal | Command |
| --- | --- |
| Show package, recipe and topology information | `gsa -Qi <name>` |
| Find installed packages matching a pattern | `gsa -Qs <pattern>` |
| List files or find a file owner | `gsa -Ql <name>` or `gsa -Qo <path>` |
| Inspect GSA ownership and dependency chains | `gsa -Qd [name]` |
| Inspect a package's recorded ABI | `gsa -Qa <name>` |
| Report installed packages with dangling links | `gsa -Qr` |
| Browse logs | `gsa -Ml` |
| Tail a package log | `gsa -Ml --tail <recipe>` |
| List runs or display their full record | `gsa -Mh` or `gsa -Mh --show <index>` |
| Review completed and pending work for a saved build | `gsa -Mh --preview <run-id>` |
| Resume an interrupted managed build | `sudo gsa -Mh --resume <run-id>` |
| Report state health | `gsa -Md` |

Use `gsa -Mi` to review GSA's IgnorePkg registrations and
`gsa -Md` to inspect runtime state before requesting a repair.
`sudo gsa -Md --refresh-ownership` reconciles ownership and dependency
records after external pacman changes. Use the same `--config` and
`--state-dir` as the original operation when managing a custom target.
`sudo gsa -Mc <target>` prunes that target's cached build trees and
archives. Use `gsa --help` before broader cleanup.

## Read terminal output and automate runs

Steps begin with `::`, input prompts with `==>` and informational notes
with `-->`. Pacman transaction output is visible during interactive
installs. Human builds end with an outcome summary. Use `--machine` for
stable rows, events and full run records. Captured stdout defaults to
machine output. Use `--color never` to turn off styling in human output.

```sh
gsa -Q --machine
gsa -S --dry-run --machine --no-build-dir-prompt @git
```

Use the recorded outcome and exit code rather than parsing the progress
dashboard. The [run-record contract](design/gsa-contract.md#h-run-record-machine-block--format-2)
describes the record grammar. See [Troubleshooting](troubleshooting.md)
for exit codes and resuming an interrupted or deferred run.
