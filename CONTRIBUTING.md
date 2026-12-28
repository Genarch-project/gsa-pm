# Contributing to the engine

Follow the [Genarch contribution standards](https://github.com/Genarch-project/.github/blob/main/CONTRIBUTING.md)
for contribution expectations, commit messages and trailers. Follow the
[code of conduct](https://github.com/Genarch-project/.github/blob/main/CODE_OF_CONDUCT.md)
when participating. See [Scope](SCOPE.md) for the engine and recipe boundaries.

## Engine changes

- Start with the [engine contract](docs/design/gsa-contract.md). Use it to
  resolve inconsistencies in other docs. If your change alters a contract
  rule, follow the change process in §L.
- Reuse the existing code that makes decisions and records outcomes. Compute
  install decisions once as typed rows and render all three views from the
  same run record. Identify which input took precedence when resolving
  settings. Send typed early exits through the shared renderer.
- Include a fixture when changing scheduling, installation, state, fetching,
  or signal handling. When retiring behavior, remove its obsolete code and
  configuration in the same change.
- Keep shell fixtures self-contained, isolated under `$TMPDIR`, and free of
  changes to the live system. The runner discovers them automatically. Assert
  behavior using the `format: 2` run record. Keep fixture-specific command stubs
  alongside their assertions and have them fail on unexpected calls.
- Preserve checksum and signature verification, the PGO payload check, and
  ABI checks. Report any skipped required check as incomplete validation.

## Validation

Run the relevant checks below before submitting. For documentation changes,
check links and anchors and verify command examples against the owning CLI
or implementation. Before submitting an engine behavior change, use the
full local validation block.

```sh
tools/fmt.sh                                 # rustfmt check
cargo clippy --workspace --all-targets        # must be clean
cargo test --workspace                       # the crate suite
bash tests/run-all.sh                        # the whole fixture battery
GSA_RECIPE_CHECKOUT="/path/to/gsa-recipe" \
  bash tests/run-all.sh                      # the real-recipe-tree sections
gsa -Ma                                      # audit lints are report-only; read the report
```

- The full block is the maintainer's local engine gate. List the checks you
  ran and any deviations in your pull request.
- Use `tools/fmt.sh` to check formatting and `tools/fmt.sh --write` to apply it.
- The shell runner prints the binary and its owning package. It defaults to
  the installed `/usr/bin/gsa` to test the shipped binary. For a candidate
  binary, set `GSA_TEST_GSA_BIN=$PWD/target/release/gsa` and record the override
  in your results.
- Run the shell suite both with and without `GSA_RECIPE_CHECKOUT`. The
  recipe-dependent fixtures report a skip when the variable is unset.
- If supervisor timing tests fail under parallel load, rerun with
  `cargo test --workspace -- --test-threads=1`.
- Use a syntax check or focused fixture to validate syntax without running a
  package rebuild.

### Measuring performance

If your change claims a speedup, report before-and-after measurements using
the tools in `tools/perf/`.

```sh
cargo build --profile profiling
tools/perf/bench.sh --runs 7 -- gsa -Q
tools/perf/probe.sh -- gsa -Q
tools/perf/matrix.sh --out /tmp/matrix.md
tools/perf/stub-run.sh --packages 32
```

- Report the median and interquartile range (IQR). Treat differences smaller
  than the IQR as inconclusive. Interleave before-and-after runs when load varies.
- Include the engine version or revision, recipe-store revision, pin set, and
  load average so others can reproduce the measurement.
- Prefer instruction, syscall, or allocation counts when scheduling noise
  makes wall time unreliable.

## Submitting engine changes

Open the pull request against `main` in
[Genarch-project/gsa-pm](https://github.com/Genarch-project/gsa-pm) and use
the engine pull request template. Link the recipe pull request when the
change also touches `Genarch-project/gsa-recipe`.

## Trust and privilege

Managed build and install commands require root. The engine runs `makepkg`
as the build user and uses `sudo -n` for non-interactive privilege changes.
Read the [security model](SECURITY.md) before changing anything that touches
privilege, the state root, or a filesystem write.

## Documentation

Place operator instructions in the [user guide](docs/README.md) and
engine design and development notes under [`docs/design/`](docs/design/README.md).
Update the guide that teaches a changed command alongside the code. Changes
to the [engine contract](docs/design/gsa-contract.md) are dated amendments
that name the rule they encode. Keep the rule and pitfall index in
[`AGENTS.md`](AGENTS.md) aligned with changes to the operational contract.
