---
name: Bug report
about: The engine did something wrong — a plan, a refusal, an exit code, a record
title: ''
labels: ''
assignees: ''
---

## Affected area

- [ ] GSA engine
- [ ] Package recipe or topology
- [ ] Unsure

Report problems with a `PKGBUILD` or recipe metadata in
[gsa-recipe](https://github.com/Genarch-project/gsa-recipe/issues).
If the engine handles a recipe incorrectly, include the recipe ID here.

## What did you run, and what happened?

```
$ gsa ...
```

Expected:

Actual (include the diagnostic and, if available, the relevant `format: 2`
record from `gsa -Mh --show <run-id>` or a captured `--machine` run):

```
--- run record begin ---
...
--- run record end ---
```

## Version and environment

```
pacman -Q gsa-pm
uname -r
```

## Relevant configuration

Include any GSA configuration changes, a local recipe checkout, a custom
build or state directory, and toolchain changes if they affect the issue.
Include the versions of any directly affected packages.

Redact credentials, private source URLs, and sensitive paths from output.

For a suspected vulnerability, follow the [private reporting policy](https://github.com/Genarch-project/gsa-pm/blob/main/SECURITY.md).
