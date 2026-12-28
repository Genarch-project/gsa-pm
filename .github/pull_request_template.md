## What changed

Describe the change and the part of the engine it affects. Name any engine
contract section you changed.

## Why

Explain the problem and link any related issues or recipe changes.

## Validation

Mark the checks you ran and summarize the results.

- [ ] `tools/fmt.sh`
- [ ] `cargo clippy --workspace --all-targets`
- [ ] `cargo test --workspace` (or `-- --test-threads=1`)
- [ ] `bash tests/run-all.sh`
- [ ] `GSA_RECIPE_CHECKOUT=… bash tests/run-all.sh`
- [ ] `gsa -Ma` (include relevant audit findings)

Include the GSA version or candidate binary used. List skipped, unavailable,
and failing checks and explain any overrides.

## Behavior and compatibility

Name the fixture that covers a change to scheduling, installation, state,
fetching, or signal handling. If you retired behavior, identify the obsolete
code and configuration removed.
