//! Material inputs for replay of a managed build.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use gsa_graph::Graph;
use gsa_install::{localdb::EntryIdentity, LocalDb};
use gsa_model::toolchain::Toolchain;
use gsa_model::RecipeId;
use gsa_recipe::{freshness, sync, toolchain};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::prepare::{self, CompilerFamily};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inputs {
    settings: BTreeMap<String, Result<String, String>>,
    recipes: BTreeMap<String, RecipeInputs>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecipeInputs {
    topology: String,
    compiler: Result<String, String>,
    profile: Result<String, String>,
    payload: Result<String, String>,
    sources: Result<Vec<SourceInput>, String>,
    installed_dependencies: Result<BTreeMap<String, DependencyIdentity>, String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DependencyIdentity {
    name: String,
    version: String,
    entry: EntryIdentity,
}

impl std::fmt::Display for DependencyIdentity {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{} {}", self.name, self.version)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceInput {
    key: String,
    label: String,
    revision: Option<String>,
    abbreviated_git_pin: bool,
    extra_local_digest: Option<String>,
}

pub(crate) enum Phase<'a> {
    Staged,
    Prepared(&'a BTreeSet<String>),
}

#[derive(Default)]
pub(crate) struct Capture {
    references: BTreeMap<String, freshness::VcsRef>,
    revisions: BTreeMap<String, Result<String, String>>,
    probe_elapsed: Duration,
}

impl Capture {
    pub(crate) fn capture(
        &mut self,
        root: &Path,
        graph: &Graph<'_>,
        ids: &[RecipeId],
        srcdest: Option<&Path>,
        pacman_conf: Option<&Path>,
        phase: Phase<'_>,
    ) -> Result<Inputs, String> {
        let layout = gsa_model::config::build_layout_for_run()?;
        let default_conf = Path::new("/etc/pacman.conf");
        let pacman_conf_path = pacman_conf.unwrap_or(default_conf);
        let db_root = gsa_install::pacman_db_root_for(pacman_conf);
        let installed = db_root
            .as_ref()
            .map_err(ToOwned::to_owned)
            .and_then(|root| LocalDb::load_descriptors(root));
        let mut settings = BTreeMap::from([
            (
                "build directory".to_owned(),
                Ok(layout.root.display().to_string()),
            ),
            (
                "source directory".to_owned(),
                Ok(srcdest.map_or_else(|| "(unset)".to_owned(), |path| path.display().to_string())),
            ),
            (
                "pacman configuration".to_owned(),
                pacman_config_digest(pacman_conf_path),
            ),
            (
                "pacman database".to_owned(),
                db_root.map(|path| path.display().to_string()),
            ),
            (
                "recipe build defaults".to_owned(),
                optional_file_digest(&root.join("config/build-defaults.conf")),
            ),
            (
                "recipe ABI exclusions".to_owned(),
                optional_file_digest(&root.join("config/abi-exclusions.conf")),
            ),
            ("recipe shared library".to_owned(), optional_library(root)),
        ]);
        let uid = gsa_model::privilege::build_user()
            .map_or_else(gsa_model::privilege::effective_uid, |user| user.uid);
        settings.insert("build user".to_owned(), Ok(uid.to_string()));
        if let Some(target) = std::env::var_os("GSA_TARGET_CPU") {
            settings.insert("GSA_TARGET_CPU".to_owned(), Ok(digest(target.as_bytes())));
        }
        // Each compiler's build identity includes its effective makepkg config.
        // Read it once for each family, independently of the package count.
        let mut compilers = BTreeMap::new();
        let mut recipes = BTreeMap::new();
        for id in ids {
            let index = graph
                .index_of(id.as_str())
                .ok_or_else(|| format!("{id}: missing recipe in plan"))?;
            let record = graph.record(index);
            let dir = root.join(&record.path);
            let policy = gsa_model::custom_build::read_policy(&dir);
            let checks = policy
                .as_ref()
                .ok()
                .and_then(|policy| policy.as_ref())
                .and_then(|policy| policy.checks)
                .unwrap_or(false);
            let compiler = compiler_identity(id.as_str(), record.toolchain(), &dir, &mut compilers);
            let profile = policy
                .map(|policy| policy.map_or_else(|| "default".to_owned(), |policy| policy.digest));
            let installed_dependencies =
                recipe_dependencies(&dir, checks).and_then(|requirements| {
                    inspect_dependencies(
                        installed.as_ref().map_err(ToOwned::to_owned)?,
                        &requirements,
                    )
                });
            recipes.insert(
                id.to_string(),
                RecipeInputs {
                    topology: record.wire(),
                    compiler,
                    profile,
                    payload: payload_digest(&dir, true),
                    sources: match &phase {
                        Phase::Staged => self.source_inputs(&dir, true),
                        Phase::Prepared(deferred) if deferred.contains(id.as_str()) => {
                            Err("normal preparation could not verify the upstream source".into())
                        }
                        Phase::Prepared(_) => self.source_inputs(&dir, false),
                    },
                    installed_dependencies,
                },
            );
        }
        Ok(Inputs { settings, recipes })
    }

    fn source_inputs(&mut self, dir: &Path, staged: bool) -> Result<Vec<SourceInput>, String> {
        let srcinfo = dir.join(".SRCINFO");
        let text = if staged {
            Some(read_regular_text(&srcinfo)?)
        } else {
            None
        };
        let sections = text
            .as_ref()
            .map(|text| gsa_recipe::parse_srcinfo_sections(text, &srcinfo.display().to_string()))
            .transpose()
            .map_err(|error| error.to_string())?;
        let native_array = format!("source_{}", std::env::consts::ARCH);
        let mut observed = Vec::new();
        for name in ["source", native_array.as_str()] {
            let sources = if let Some(info) = &sections {
                info.base
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|source| (*source).to_owned())
                    .collect()
            } else {
                sync::pkgbuild_array_checked(dir, name)
                    .map_err(|error| format!("{name}: {error}"))?
            };
            for (index, source) in sources.into_iter().enumerate() {
                let label = format!("{name}[{index}]");
                let key = freshness::vcs_source_key(&source);
                if freshness::source_vcs(&source).is_some() {
                    let reference = freshness::vcs_source_ref_info(&source)
                        .ok_or_else(|| format!("{label}: cannot resolve the declared VCS ref"))?;
                    self.references.entry(key.clone()).or_insert(reference);
                }
                let extra_local_digest = extra_local_source_digest(dir, &source, &label)?;
                observed.push(SourceInput {
                    key,
                    label,
                    revision: None,
                    abbreviated_git_pin: false,
                    extra_local_digest,
                });
            }
        }
        Ok(observed)
    }

    pub(crate) fn probe(
        &mut self,
        inputs: &mut Result<Inputs, String>,
        deferred: &BTreeSet<String>,
        allow_upstream: bool,
    ) {
        let Ok(inputs) = inputs else { return };
        for (id, recipe) in &mut inputs.recipes {
            let Ok(sources) = &mut recipe.sources else {
                continue;
            };
            for source in sources {
                let Some(reference) = self.references.get(&source.key) else {
                    continue;
                };
                if deferred.contains(id) {
                    recipe.sources =
                        Err("normal preparation could not verify the upstream source".into());
                    break;
                }
                let immutable = reference.protocol == gsa_recipe::VcsKind::Git
                    && matches!(reference.kind, freshness::RefKind::Commit);
                if !allow_upstream && !immutable {
                    recipe.sources = Err(format!(
                        "{}: --skip-built left the upstream revision unverified",
                        source.label,
                    ));
                    break;
                }
                let revision = self.revisions.entry(source.key.clone()).or_insert_with(|| {
                    let started = Instant::now();
                    let budget = Duration::from_secs(8).saturating_sub(self.probe_elapsed);
                    let result = freshness::vcs_remote_revision_once(
                        reference,
                        budget.min(Duration::from_secs(2)),
                    );
                    self.probe_elapsed += started.elapsed();
                    result.map_err(|error| {
                        format!("cannot establish the declared VCS revision ({error})")
                    })
                });
                match revision {
                    Ok(revision) => {
                        source.abbreviated_git_pin =
                            matches!(reference.kind, freshness::RefKind::Commit)
                                && revision.len() < 40;
                        source.revision = Some(revision.clone());
                    }
                    Err(error) => {
                        recipe.sources = Err(format!("{}: {error}", source.label));
                        break;
                    }
                }
            }
        }
    }
}

impl Inputs {
    pub(crate) fn differences(&self, current: &Self, accepted: &BTreeSet<String>) -> Vec<String> {
        let mut differences = Vec::new();
        let names: BTreeSet<_> = self
            .settings
            .keys()
            .chain(current.settings.keys())
            .collect();
        for name in names {
            match (self.settings.get(name), current.settings.get(name)) {
                (Some(saved), Some(actual)) => compare(name, saved, actual, &mut differences),
                (saved, actual) => compare(
                    name,
                    &saved.cloned().unwrap_or_else(|| Ok("(unset)".to_owned())),
                    &actual.cloned().unwrap_or_else(|| Ok("(unset)".to_owned())),
                    &mut differences,
                ),
            }
        }
        let ids: BTreeSet<_> = self.recipes.keys().chain(current.recipes.keys()).collect();
        for id in ids {
            match (self.recipes.get(id), current.recipes.get(id)) {
                (Some(saved), Some(actual)) => {
                    if saved.topology != actual.topology {
                        differences.push(format!(
                            "{id}: topology changed (saved {}, current {})",
                            saved.topology, actual.topology,
                        ));
                    }
                    for (name, saved, actual) in [
                        (
                            "compiler and build configuration",
                            &saved.compiler,
                            &actual.compiler,
                        ),
                        ("custom profile", &saved.profile, &actual.profile),
                        ("recipe payload", &saved.payload, &actual.payload),
                    ] {
                        compare(&format!("{id}: {name}"), saved, actual, &mut differences);
                    }
                    match (
                        &saved.installed_dependencies,
                        &actual.installed_dependencies,
                    ) {
                        (Ok(saved), Ok(actual)) => {
                            for (dependency, identity) in actual {
                                if !saved.contains_key(dependency)
                                    && !accepted.contains(&identity.name)
                                {
                                    differences.push(format!(
                                        "{id}: installed provider for {dependency} appeared without a saved receipt ({identity})"
                                    ));
                                }
                            }
                            for (dependency, identity) in saved {
                                match actual.get(dependency) {
                                    Some(now) if now == identity => {}
                                    Some(now) if now.name == identity.name && accepted.contains(&now.name) => {}
                                    Some(now) if now.name == identity.name && now.version == identity.version => {
                                        differences.push(format!(
                                            "{id}: installed provider for {dependency} was replaced ({identity})"
                                        ));
                                    }
                                    Some(now) => differences.push(format!(
                                        "{id}: installed provider for {dependency} changed (saved {identity}, current {now})"
                                    )),
                                    None => differences.push(format!(
                                        "{id}: installed provider for {dependency} is unavailable (saved {identity})"
                                    )),
                                }
                            }
                        }
                        (Err(saved), _) => differences.push(format!(
                            "{id}: saved installed dependencies unavailable ({saved})"
                        )),
                        (_, Err(actual)) => differences.push(format!(
                            "{id}: current installed dependencies unavailable ({actual})"
                        )),
                    }
                    match (&saved.sources, &actual.sources) {
                        (Ok(saved), Ok(actual)) => {
                            compare_sources(id, saved, actual, &mut differences)
                        }
                        (Err(saved), _) => differences
                            .push(format!("{id}: saved source input unavailable ({saved})")),
                        (_, Err(actual)) => differences
                            .push(format!("{id}: current source input unavailable ({actual})")),
                    }
                }
                (Some(_), None) => {
                    differences.push(format!("{id}: saved recipe missing from plan"))
                }
                (None, Some(_)) => differences.push(format!("{id}: new recipe in plan")),
                (None, None) => unreachable!(),
            }
        }
        differences
    }

    /// Verify the built checkout identities from the existing byte-bound VCS
    /// baseline. The branch might have moved between planning and makepkg's
    /// fetch, even if it has moved back by the time the user resumes.
    pub(crate) fn verify_archive(
        &self,
        recipe: &str,
        archive: &Path,
        sha256: &str,
    ) -> Result<(), String> {
        let sources = self.recipe_sources(recipe)?;
        if sources.iter().all(|source| source.revision.is_none()) {
            return Ok(());
        }
        let path = freshness::manifest_path(archive);
        let baseline = read_vcs_baseline(&path)?;
        if baseline.archive_sha256 != sha256 {
            return Err(format!(
                "{recipe}: VCS baseline does not describe {}",
                archive.display()
            ));
        }
        verify_revisions(recipe, sources, |key| {
            baseline
                .rows
                .iter()
                .find(|row| row.key == key)
                .map(|row| row.revision.as_str())
        })
    }

    pub(crate) fn verify_installed_revisions(
        &self,
        recipe: &str,
        revisions: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        verify_revisions(recipe, self.recipe_sources(recipe)?, |key| {
            revisions.get(key).map(String::as_str)
        })
    }

    fn recipe_sources(&self, recipe: &str) -> Result<&[SourceInput], String> {
        self.recipes
            .get(recipe)
            .ok_or_else(|| format!("{recipe}: no saved source inputs"))?
            .sources
            .as_deref()
            .map_err(ToOwned::to_owned)
    }
}

fn verify_revisions<'a>(
    recipe: &str,
    sources: &[SourceInput],
    revision: impl Fn(&str) -> Option<&'a str>,
) -> Result<(), String> {
    for source in sources {
        let Some(expected) = &source.revision else {
            continue;
        };
        let actual = revision(&source.key);
        let matches = actual.is_some_and(|value| {
            if source.abbreviated_git_pin {
                value.starts_with(expected)
            } else {
                value == expected
            }
        });
        if !matches {
            return Err(format!(
                "{recipe}: {} built VCS revision differs (saved {expected}, found {})",
                source.label,
                actual.unwrap_or("(unavailable)"),
            ));
        }
    }
    Ok(())
}

fn recipe_dependencies(dir: &Path, checks: bool) -> Result<BTreeSet<String>, String> {
    let srcinfo = dir.join(".SRCINFO");
    let text = read_regular_text(&srcinfo)?;
    let info = gsa_recipe::parse_srcinfo_sections(&text, &srcinfo.display().to_string())
        .map_err(|error| error.to_string())?;
    let arch = std::env::consts::ARCH;
    let mut requirements = BTreeSet::new();
    for (_, fields) in &info.outputs {
        if gsa_recipe::srcinfo_output_arches(fields, &info.base).is_some_and(|architectures| {
            !architectures
                .iter()
                .any(|entry| matches!(*entry, "any") || *entry == arch)
        }) {
            continue;
        }
        requirements.extend(
            gsa_recipe::srcinfo_output_requirements(fields, &info.base, arch, checks)
                .map(str::to_owned),
        );
    }
    Ok(requirements)
}

fn inspect_dependencies(
    installed: &LocalDb,
    requirements: &BTreeSet<String>,
) -> Result<BTreeMap<String, DependencyIdentity>, String> {
    if let Some(error) = installed.unreadable.first() {
        return Err(format!(
            "installed package database is incomplete ({error})"
        ));
    }
    let mut identities = BTreeMap::new();
    for dependency in requirements {
        let provider =
            crate::external::installed_dependency_provider(installed, dependency, |_| true)?;
        if let Some(name) = provider {
            let package = installed
                .get(name)
                .expect("provider came from installed database");
            let entry = installed.entry_identity(name).ok_or_else(|| {
                format!("cannot establish local database entry identity for {name}")
            })?;
            identities.insert(
                dependency.clone(),
                DependencyIdentity {
                    name: name.to_owned(),
                    version: package.version.clone(),
                    entry,
                },
            );
        }
    }
    Ok(identities)
}

fn compare_sources(
    id: &str,
    saved: &[SourceInput],
    actual: &[SourceInput],
    differences: &mut Vec<String>,
) {
    if saved.len() != actual.len() {
        differences.push(format!(
            "{id}: the number of expanded sources changed (saved {}, current {})",
            saved.len(),
            actual.len(),
        ));
    }
    for (saved, actual) in saved.iter().zip(actual) {
        if saved.label != actual.label || saved.key != actual.key {
            differences.push(format!(
                "{id}: expanded {} declaration changed (saved {}, current {})",
                saved.label, saved.key, actual.key,
            ));
        } else if saved.extra_local_digest != actual.extra_local_digest {
            differences.push(format!(
                "{id}: {} local payload changed (saved {}, current {})",
                saved.label,
                saved.extra_local_digest.as_deref().unwrap_or("(none)"),
                actual.extra_local_digest.as_deref().unwrap_or("(none)"),
            ));
        } else if saved.revision != actual.revision {
            differences.push(format!(
                "{id}: {} VCS revision changed (saved {}, current {})",
                saved.label,
                saved.revision.as_deref().unwrap_or("(none)"),
                actual.revision.as_deref().unwrap_or("(none)"),
            ));
        }
    }
}

fn read_vcs_baseline(path: &Path) -> Result<freshness::VcsBaseline, String> {
    let text = read_regular_text(path)?;
    freshness::VcsBaseline::parse(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn read_regular_text(path: &Path) -> Result<String, String> {
    const LIMIT: u64 = 1024 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut text = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if text.len() as u64 > LIMIT {
        return Err(format!("{} is too large", path.display()));
    }
    Ok(text)
}

fn compare(
    name: &str,
    saved: &Result<String, String>,
    current: &Result<String, String>,
    differences: &mut Vec<String>,
) {
    match (saved, current) {
        (Ok(saved), Ok(current)) if saved != current => {
            differences.push(format!("{name} changed (saved {saved}, current {current})"))
        }
        (Err(saved), _) => differences.push(format!("{name}: saved input unavailable ({saved})")),
        (_, Err(current)) => {
            differences.push(format!("{name}: current input unavailable ({current})"))
        }
        _ => {}
    }
}

fn compiler_identity(
    id: &str,
    declared: Option<Toolchain>,
    dir: &Path,
    compilers: &mut BTreeMap<Toolchain, Result<String, String>>,
) -> Result<String, String> {
    match prepare::resolve_toolchain(id, declared, dir) {
        CompilerFamily::Resolved(family) => compilers
            .entry(family)
            .or_insert_with(|| toolchain::build_identity(family).map_err(|error| error.to_string()))
            .clone(),
        unresolved => Err(unresolved
            .refusal()
            .expect("unresolved compiler")
            .1
            .to_owned()),
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn pacman_config_digest(path: &Path) -> Result<String, String> {
    let mut contents = String::new();
    append_pacman_config(path, &mut contents, 0)?;
    Ok(digest(contents.as_bytes()))
}

fn append_pacman_config(path: &Path, contents: &mut String, depth: usize) -> Result<(), String> {
    let label = path.display();
    if depth >= 16 {
        return Err(format!("{label}: excessive pacman Include nesting"));
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => {
            contents.push_str("(absent)");
            return Ok(());
        }
        Err(error) => return Err(format!("{label}: {error}")),
    };
    let lines = gsa_install::recovery_config_lines(&text);
    contents.push_str(&format!("{label:?}: {:?}\n", lines));
    for line in lines {
        let line = line.split('#').next().unwrap_or_default();
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "Include"
        {
            for include in pacman_include_paths(value.trim())? {
                append_pacman_config(&include, contents, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn pacman_include_paths(pattern: &str) -> Result<Vec<PathBuf>, String> {
    use std::ffi::{CStr, CString, OsStr};
    let path = CString::new(pattern).map_err(|error| error.to_string())?;
    // Use the same libc glob ordering and expansion as pacman.
    let mut paths: libc::glob_t = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::glob(path.as_ptr(), libc::GLOB_NOCHECK, None, &mut paths) };
    let result = if rc == 0 {
        let mut entries = Vec::with_capacity(paths.gl_pathc);
        for index in 0..paths.gl_pathc {
            // glob reports this many initialized pointers and owns their strings.
            let value = unsafe { CStr::from_ptr(*paths.gl_pathv.add(index)) };
            entries.push(PathBuf::from(OsStr::from_bytes(value.to_bytes())));
        }
        Ok(entries)
    } else {
        Err(format!(
            "cannot expand pacman Include {pattern:?} (glob status {rc})"
        ))
    };
    unsafe { libc::globfree(&mut paths) };
    result
}

fn optional_file_digest(path: &Path) -> Result<String, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let (dir, name) = path
                .parent()
                .zip(path.file_name())
                .ok_or_else(|| format!("invalid file path {}", path.display()))?;
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            archive_digest(dir, name, &[])
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("(absent)".to_owned()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn optional_library(root: &Path) -> Result<String, String> {
    let dir = root.join("lib");
    match fs::symlink_metadata(&dir) {
        Ok(_) => payload_digest(&dir, false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("(absent)".to_owned()),
        Err(error) => Err(format!("{}: {error}", dir.display())),
    }
}

/// Authored local sources are normally covered by the recipe-tree digest.
/// Digest them separately if explicitly declared from legacy build output
/// locations or outside the recipe.
fn extra_local_source_digest(
    dir: &Path,
    source: &str,
    label: &str,
) -> Result<Option<String>, String> {
    use std::path::Component;
    let source = gsa_recipe::classify_source(source);
    if source.kind != gsa_recipe::SourceKind::Local {
        return Ok(None);
    }
    let path = Path::new(&source.location);
    let first = path
        .components()
        .find(|component| *component != Component::CurDir);
    let covered = path
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        && !matches!(first, Some(Component::Normal(name)) if {
            let name = name.to_string_lossy();
            matches!(name.as_ref(), ".git" | "src" | "pkg" | "build") || name.contains(".pkg.tar.")
        });
    if covered {
        Ok(None)
    } else {
        optional_file_digest(&dir.join(path))
            .map(Some)
            .map_err(|error| format!("{label}: {error}"))
    }
}

fn payload_digest(dir: &Path, recipe: bool) -> Result<String, String> {
    let excluded = if recipe {
        &["./.git", "./src", "./pkg", "./build", "./*.pkg.tar.*"][..]
    } else {
        &["./.git"][..]
    };
    archive_digest(dir, OsStr::new("."), excluded)
}

/// Compare the build-visible payload independently of the staging nonce, timestamps,
/// and owner. Tar runs with the build user's access, including when it dereferences
/// an existing recipe or shared library link.
fn archive_digest(dir: &Path, path: &OsStr, excluded: &[&str]) -> Result<String, String> {
    const MAX_PAYLOAD_BYTES: u64 = 512 * 1024 * 1024;
    let mut command = gsa_model::privilege::build_command("tar");
    command
        .env("LC_ALL", "C")
        .env_remove("TAR_OPTIONS")
        .args([
            "--create",
            "--file=-",
            "--format=gnu",
            "--sort=name",
            "--mtime=@0",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "--dereference",
        ])
        .arg("-C")
        .arg(dir)
        .args(["--anchored", "--no-wildcards-match-slash"]);
    for pattern in excluded {
        command.arg(format!("--exclude={pattern}"));
    }
    let mut tar = command
        .arg("--")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot read payload at {}: {error}", dir.display()))?;
    let mut hasher = Sha256::new();
    let result = std::io::copy(
        &mut tar
            .stdout
            .take()
            .expect("piped tar output")
            .take(MAX_PAYLOAD_BYTES + 1),
        &mut hasher,
    );
    if !matches!(result, Ok(bytes) if bytes <= MAX_PAYLOAD_BYTES) {
        let _ = tar.kill();
    }
    let status = tar.wait().map_err(|error| error.to_string())?;
    match result {
        Ok(bytes) if bytes > MAX_PAYLOAD_BYTES => Err(format!(
            "payload at {} is larger than the recovery fingerprint limit",
            dir.display(),
        )),
        Ok(_) if status.success() => Ok(format!("{:x}", hasher.finalize())),
        Ok(_) => Err(format!(
            "cannot archive payload at {} ({status})",
            dir.display()
        )),
        Err(error) => Err(format!("cannot read payload at {}: {error}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn installed_input_uses_a_virtual_provider() {
        let root = std::env::temp_dir().join(format!("gsa-recovery-db-{}", std::process::id()));
        let entry = root.join("local/provider-1-1");
        fs::create_dir_all(&entry).unwrap();
        fs::write(
            entry.join("desc"),
            "%NAME%\nprovider\n\n%VERSION%\n1-1\n\n%PROVIDES%\nvirtual\n\n",
        )
        .unwrap();
        let database = LocalDb::load_descriptors(&root).unwrap();
        let requirements = BTreeSet::from(["virtual".to_owned(), "absent".to_owned()]);
        let captured = inspect_dependencies(&database, &requirements).unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured.get("virtual").unwrap().name, "provider");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_only_accepts_archive_bound_to_the_planned_revision() {
        let path = std::env::temp_dir().join(format!("gsa-recovery-vcs-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let archive = path.join("demo-1-1-any.pkg.tar.zst");
        let archive_digest = "a".repeat(64);
        let source_key = "b".repeat(64);
        let expected = "c".repeat(40);
        let inputs = Inputs {
            settings: BTreeMap::new(),
            recipes: BTreeMap::from([(
                "demo".to_owned(),
                RecipeInputs {
                    topology: String::new(),
                    compiler: Ok(String::new()),
                    profile: Ok(String::new()),
                    payload: Ok(String::new()),
                    installed_dependencies: Ok(BTreeMap::new()),
                    sources: Ok(vec![SourceInput {
                        key: source_key.clone(),
                        label: "source[0]".to_owned(),
                        revision: Some(expected.clone()),
                        abbreviated_git_pin: false,
                        extra_local_digest: None,
                    }]),
                },
            )]),
        };
        let baseline = freshness::manifest_path(&archive);
        fs::write(
            &baseline,
            format!(
                "{}\narchive\t{archive_digest}\t123\n{source_key}\tgit\t{expected}\n",
                freshness::MANIFEST_MAGIC
            ),
        )
        .unwrap();
        assert!(inputs
            .verify_archive("demo", &archive, &archive_digest)
            .is_ok());
        assert!(inputs
            .verify_archive("demo", &archive, &"e".repeat(64))
            .unwrap_err()
            .contains("VCS baseline does not describe"));
        let changed = "d".repeat(40);
        fs::write(
            &baseline,
            format!(
                "{}\narchive\t{archive_digest}\t123\n{source_key}\tgit\t{changed}\n",
                freshness::MANIFEST_MAGIC
            ),
        )
        .unwrap();
        let difference = inputs
            .verify_archive("demo", &archive, &archive_digest)
            .unwrap_err();
        assert!(difference.contains(&expected));
        assert!(difference.contains(&changed));
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn recipe_payload_tracks_patches_and_ignores_build_artifacts() {
        let path =
            std::env::temp_dir().join(format!("gsa-recovery-payload-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let recipe = path.as_path();
        fs::write(recipe.join("PKGBUILD"), "build() { :; }\n").unwrap();
        fs::write(recipe.join("fix.patch"), "initial patch").unwrap();
        let original = payload_digest(recipe, true).unwrap();

        fs::create_dir(recipe.join("src")).unwrap();
        fs::write(recipe.join("src/object.o"), "scratch").unwrap();
        fs::write(recipe.join("demo-1-1-any.pkg.tar.zst"), "archive").unwrap();
        assert_eq!(payload_digest(recipe, true).unwrap(), original);

        fs::write(recipe.join("fix.patch"), "changed patch").unwrap();
        assert_ne!(payload_digest(recipe, true).unwrap(), original);
        fs::remove_dir_all(recipe).unwrap();
    }
}
