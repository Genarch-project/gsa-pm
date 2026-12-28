# Security model

This project is a package-building workspace, not a sandbox. A `PKGBUILD` is
executable shell code running with makepkg's privileges and network access: it
may download remote content, run build hooks, and install files. Review every
recipe change before building it, especially when the source or maintainer is
unfamiliar — even metadata discovery can evaluate top-level recipe code.

## Trust boundaries

- Privilege is pacman-shaped: reads (`-Q*`, listings, `--dry-run`, `-Ma`) run
  as any user; mutations (`-S`, `-B`, `-U`, and the mutating `-M` verbs)
  require root: `sudo gsa …`. Under root the engine and pacman run as root
  while the makepkg family and recipe code are dropped to the build user
  (`SUDO_UID`/`SUDO_GID`) via `setpriv` — makepkg never runs as root.
  `gsa -Mm` is build-user-only. `gsa -Bm` runs as the invoking non-root
  user and leaves any privilege escalation for package transactions to
  makepkg.
- The engine escalates with `sudo -n` only and refuses to
  start an install run that cannot succeed non-interactively;
  confirmation-gated verbs (`-Mm`, `-Mccc`) print their target rows and stop
  unless `--noconfirm` is given.
- Custom recipe profiles are executable recipe inputs. Review the diff
  and payload before running `gsa -M --custom-recipe validate`, which
  evaluates the effective PKGBUILD with makepkg as the build user.
  GSA applies profiles to isolated copies after verifying the bundled
  recipe. Source checks still run on the effective recipe.
- AUR revision approval and recipe archive review are separate. The build
  user checks catalog, official and AUR archives before extraction. An
  unresolved internal relative link requires explicit interactive consent.
  An unsafe path or special entry cannot be approved. The private inspection
  directory in `/tmp` contains untrusted data. Inspect the inert copies under
  `files/` instead of extracting the original tar.
- The engine never weakens source verification: `--skippgpcheck`,
  `--skipchecksums` and `--skipinteg` are rejected in managed GSA runs.
  `gsa -Bm` forwards native verification options to makepkg.
  Checksums and `#signed`/`validpgpkeys` stay in recipes. Verify signing keys
  against a trusted fingerprint published by the upstream project.
- Install runs execute `pacman -U`: inspect the plan first (`gsa -S --dry-run …`,
  `gsa -Sl …`) and keep the system package database backed up. The engine
  serializes its own transactions but never deletes `/var/lib/pacman/db.lck`;
  investigate the owning process or a stale lock manually.
- The pre-transaction hook (`tools/abi-need-check.sh`, installed by `gsa-pm`)
  refuses a missing required `DT_NEEDED` link in an incoming package. It warns
  when the transaction would strand an installed consumer
  (`need-rebuild <package> <soname>`) so the provider can install before the
  consumer is rebuilt. Reviewed ABI exclusions still apply. The hook stands
  down for local-file installs (`-U`). Managed GSA installs apply the
  engine's install gates. `gsa -Bm -i` uses makepkg's native transaction path.

## Never commit

Upstream source clones and trees, release archives, downloaded signatures,
PGP key caches, build/staging output, generated profiles, host logs, and
credentials — tokens, private keys, `.env` files, encrypted CI files. Recipe
checksums and key fingerprints stay; downloaded key material does not. Keep
the state root and the build cache private if they contain logs, command
lines, credentials, or proprietary source paths. Rotate a credential
immediately if it was exposed.

## Reporting

Use the [Genarch private reporting channel](https://github.com/Genarch-project/.github/blob/main/SECURITY.md)
for suspected credential exposure, malicious recipe changes, unsafe install
behavior, or source-integrity issues. Include the affected GSA version, relevant
recipe revision, and reproduction details with credentials and private paths
removed.
