//! Durable recovery of a managed build attempt.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use gsa_recipe::freshness::fingerprint_archive;
use gsa_state::{RecoveryStore, StateRoot};
use serde::{Deserialize, Serialize};

use crate::args::Invocation;
use crate::exit::Exit;
use crate::recovery_inputs::Inputs;

use gsa_state::RECOVERY_VERSION;

#[derive(Serialize, Deserialize)]
pub(crate) struct SavedRun {
    version: u32,
    pub invocation: Invocation,
    pub catalog: Option<(String, String)>,
    pub workspace: Option<PathBuf>,
    pub external_pins: crate::external::ExternalReplayPins,
    pub parent: Option<String>,
    pub inputs: Result<Inputs, String>,
    pub prepared: Option<Result<Inputs, String>>,
    pub stock_pins: Result<BTreeMap<String, String>, String>,
    pub installed_from: BTreeMap<String, String>,
    pub force_installs: BTreeSet<String>,
    pub order: Vec<String>,
    pub completed: BTreeMap<String, Vec<Archive>>,
    pub reusable: BTreeMap<String, Vec<Archive>>,
    pub remediation: Vec<String>,
    pub finished: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Archive {
    path: PathBuf,
    sha256: String,
}

impl SavedRun {
    pub fn new(invocation: Invocation, order: Vec<String>, inputs: Result<Inputs, String>) -> Self {
        Self {
            version: RECOVERY_VERSION,
            invocation,
            catalog: None,
            workspace: None,
            external_pins: Default::default(),
            parent: None,
            inputs,
            prepared: None,
            stock_pins: Ok(BTreeMap::new()),
            installed_from: BTreeMap::new(),
            force_installs: BTreeSet::new(),
            order,
            completed: BTreeMap::new(),
            reusable: BTreeMap::new(),
            remediation: Vec::new(),
            finished: false,
        }
    }

    pub fn check(&self, id: &str) -> Result<(), Exit> {
        if self.version != RECOVERY_VERSION {
            return Err(fresh(
                id,
                format!("unsupported recovery format {}", self.version),
            ));
        }
        if let Err(message) = &self.inputs {
            return Err(fresh(id, message));
        }
        if !self.remediation.is_empty() {
            return Err(fresh(
                id,
                format!(
                    "the run activated toolchain remediation for {}",
                    self.remediation.join(", ")
                ),
            ));
        }
        Ok(())
    }
}

pub(crate) fn fresh(id: &str, message: impl std::fmt::Display) -> Exit {
    Exit::refuse_note(format!(
        "Cannot recover run {id}. {message}. Start a fresh plan."
    ))
}

pub(crate) fn stock_pins(
    archives: &[gsa_install::WithArchive],
) -> Result<BTreeMap<String, String>, String> {
    archives
        .iter()
        .map(|archive| {
            let info = &archive.pkginfo;
            let result =
                fingerprint_archive(&archive.archive).map_err(|error| error.to_string())?;
            Ok((
                info.pkgname.clone(),
                format!("{} {}", info.version, result.sha256),
            ))
        })
        .collect()
}

pub(crate) fn compare_stock(id: &str, saved: &SavedRun, current: &SavedRun) -> Result<(), Exit> {
    let old = saved
        .stock_pins
        .as_ref()
        .map_err(|error| fresh(id, error))?;
    let new = current
        .stock_pins
        .as_ref()
        .map_err(|error| fresh(id, error))?;
    if old != new {
        return Err(fresh(
            id,
            format!("--with archive pins changed (saved {old:?}, current {new:?})"),
        ));
    }
    Ok(())
}

pub(crate) fn archive_set(dir: &Path, newly_built: bool) -> Result<Vec<Archive>, String> {
    use gsa_install::{discover_recipe_ranked, Rank};
    let rank = if newly_built {
        Rank::Mtime
    } else {
        Rank::Version
    };
    let found = discover_recipe_ranked(dir, rank)?;
    if found.candidates.is_empty()
        || !found.missing.is_empty()
        || found.mixed_versions
        || !found.unreadable.is_empty()
    {
        return Err(format!(
            "cannot checkpoint a complete archive set in {}",
            dir.display()
        ));
    }
    found
        .candidates
        .into_iter()
        .map(|candidate| {
            let path = candidate.archive;
            let fingerprint = fingerprint_archive(&path).map_err(|error| error.to_string())?;
            Ok(Archive {
                path,
                sha256: fingerprint.sha256,
            })
        })
        .collect()
}

pub(crate) fn archive_set_present(archives: &[Archive]) -> Result<bool, String> {
    for archive in archives {
        match archive.path.try_exists() {
            Ok(false) => return Ok(false),
            Ok(true) => {}
            Err(error) => return Err(format!("{}: {error}", archive.path.display())),
        }
        let fingerprint = fingerprint_archive(&archive.path).map_err(|error| error.to_string())?;
        if fingerprint.sha256 != archive.sha256 {
            return Ok(false);
        }
    }
    Ok(!archives.is_empty())
}

pub(crate) fn invoke(
    inv: &Invocation,
    state_path: &Path,
    id: &str,
    preview: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Exit> {
    let state = StateRoot::open_readonly(state_path);
    let _lock = (!preview)
        .then(|| gsa_sched::lock::acquire_run_lock(state_path))
        .transpose()
        .map_err(Exit::refuse_note)?;
    let saved = RecoveryStore::read::<SavedRun>(&state, id)
        .map_err(|error| fresh(id, error))?
        .ok_or_else(|| fresh(id, "no durable recovery manifest is available"))?;
    saved.check(id)?;
    if saved.finished {
        writeln!(out, "Run {id} is complete").map_err(|error| Exit::Usage(error.to_string()))?;
        return Ok(0);
    }
    for candidate in
        RecoveryStore::list(&state).map_err(|error| Exit::refuse_note(error.to_string()))?
    {
        #[derive(Deserialize)]
        struct Parent {
            parent: Option<String>,
        }
        let successor = RecoveryStore::read::<Parent>(&state, &candidate)
            .map_err(|error| Exit::refuse_note(error.to_string()))?;
        if successor.and_then(|successor| successor.parent).as_deref() == Some(id) {
            return Err(Exit::refuse_note(format!(
                "Run {id} was superseded by {candidate}. Inspect it with gsa -Mh --preview {candidate}."
            )));
        }
    }
    crate::build::replay(inv, state_path, id, saved, preview, out, err)
}

pub(crate) fn compare(
    id: &str,
    saved: &Result<Inputs, String>,
    current: &Result<Inputs, String>,
    landed: &BTreeSet<String>,
) -> Result<(), Exit> {
    let saved = saved.as_ref().map_err(|error| fresh(id, error))?;
    let current = current.as_ref().map_err(|error| fresh(id, error))?;
    let differences = saved.differences(current, landed);
    if differences.is_empty() {
        Ok(())
    } else {
        Err(fresh(id, differences.join("\n")))
    }
}

#[derive(Default)]
pub(crate) struct Recovered {
    pub packages: BTreeSet<String>,
    pub completed: BTreeMap<String, Vec<Archive>>,
    pub installed_from: BTreeMap<String, String>,
}

pub(crate) fn reconcile(previous: &SavedRun, state: &Path, id: &str) -> Result<Recovered, Exit> {
    use gsa_install::recovery::{reconcile_all, ReconcileError, TransactionState};
    let mut next = Recovered::default();
    if previous.invocation.family == crate::args::Family::B {
        for (recipe, archives) in &previous.completed {
            if archive_set_present(archives).map_err(|error| fresh(id, error))? {
                next.completed.insert(recipe.clone(), archives.clone());
            }
        }
        return Ok(next);
    }
    let mut attempts = BTreeMap::<&str, Vec<&str>>::new();
    for recipe in &previous.order {
        let attempt = previous
            .installed_from
            .get(recipe)
            .map_or(id, String::as_str);
        attempts.entry(attempt).or_default().push(recipe);
    }
    let conf = previous.invocation.config.as_deref().map(Path::new);
    for (attempt, recipes) in attempts {
        let states = reconcile_all(state, conf, attempt, recipes).map_err(|error| match error {
            ReconcileError::DatabaseLocked(message) => Exit::refuse_note(message),
            ReconcileError::Evidence(message) => fresh(id, message),
        })?;
        for (recipe, status) in states {
            let inherited = previous.installed_from.contains_key(&recipe);
            match status {
                TransactionState::Landed {
                    packages,
                    mut vcs_revisions,
                } => {
                    let inputs = previous
                        .prepared
                        .as_ref()
                        .and_then(|result| result.as_ref().ok())
                        .ok_or_else(|| fresh(id, "prepared inputs are unavailable"))?;
                    if vcs_revisions.is_empty() {
                        vcs_revisions.push(BTreeMap::new());
                    }
                    for revisions in &vcs_revisions {
                        inputs
                            .verify_installed_revisions(&recipe, revisions)
                            .map_err(|error| fresh(id, error))?;
                    }
                    next.packages.extend(packages);
                    next.completed.insert(recipe.clone(), Vec::new());
                    next.installed_from.insert(recipe, attempt.to_owned());
                }
                TransactionState::Ambiguous(reason) => {
                    return Err(fresh(id, format!("{recipe}: {reason}")));
                }
                TransactionState::AlreadyCurrent => {
                    if previous
                        .prepared
                        .as_ref()
                        .and_then(|result| result.as_ref().ok())
                        .is_some_and(|inputs| {
                            inputs
                                .verify_installed_revisions(&recipe, &BTreeMap::new())
                                .is_ok()
                        })
                    {
                        next.completed.insert(recipe.clone(), Vec::new());
                        next.installed_from.insert(recipe, attempt.to_owned());
                    } else if inherited {
                        return Err(fresh(
                            id,
                            format!("{recipe}: cannot verify inherited installed sources"),
                        ));
                    }
                }
                TransactionState::NoIntent | TransactionState::Untouched if inherited => {
                    return Err(fresh(
                        id,
                        format!("{recipe}: inherited install receipt is unavailable"),
                    ));
                }
                TransactionState::NoIntent | TransactionState::Untouched => {}
            }
        }
    }
    Ok(next)
}

pub(crate) fn reusable_archives(
    saved: &SavedRun,
    graph: &gsa_graph::Graph<'_>,
    root: &Path,
    completed: &BTreeMap<String, Vec<Archive>>,
) -> BTreeMap<String, Vec<Archive>> {
    saved
        .reusable
        .iter()
        .filter_map(|(recipe, pinned)| {
            if completed.contains_key(recipe) {
                return None;
            }
            let index = graph.index_of(recipe)?;
            let dir = root.join(&graph.record(index).path);
            let current = archive_set(&dir, true).ok()?;
            (current == *pinned).then(|| (recipe.clone(), current))
        })
        .collect()
}

pub(crate) fn checkpoint(
    state: &StateRoot,
    id: &str,
    saved: &mut SavedRun,
    event: gsa_sched::supervisor::RecoveryEvent<'_>,
) -> Result<(), String> {
    use gsa_sched::supervisor::RecoveryEvent;
    let (recipe, dir, newly_built, destination) = match event {
        RecoveryEvent::Accepted {
            installed: true, ..
        } => return Ok(()),
        RecoveryEvent::Accepted {
            recipe,
            recipe_dir,
            newly_built,
            installed: false,
        } => (recipe, recipe_dir, newly_built, &mut saved.completed),
        RecoveryEvent::Built { recipe, recipe_dir } => {
            (recipe, recipe_dir, true, &mut saved.reusable)
        }
        RecoveryEvent::Activate { recipes } => {
            saved
                .remediation
                .extend(recipes.iter().map(ToString::to_string));
            return RecoveryStore::replace(state, id, saved, &mut std::io::stderr())
                .map_err(|error| error.to_string());
        }
    };
    let archives = archive_set(dir, newly_built).and_then(|archives| {
        let inputs = saved
            .prepared
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .ok_or_else(|| "prepared inputs are unavailable".to_owned())?;
        for archive in &archives {
            inputs.verify_archive(recipe.as_str(), &archive.path, &archive.sha256)?;
        }
        Ok(archives)
    });
    match archives {
        Ok(archives) => {
            destination.insert(recipe.to_string(), archives);
            RecoveryStore::replace(state, id, saved, &mut std::io::stderr())
                .map_err(|error| error.to_string())
        }
        Err(error) => {
            eprintln!(
                "{}",
                crate::output::line(
                    crate::output::Line::Warning,
                    format!("{recipe}: no reusable archive checkpoint ({error})")
                )
            );
            Ok(())
        }
    }
}

pub(crate) fn render_preview(
    id: &str,
    saved: &SavedRun,
    graph: &gsa_graph::Graph<'_>,
    root: &Path,
    out: &mut dyn Write,
) -> Result<(), Exit> {
    let layout = gsa_model::config::build_layout_for_run().map_err(Exit::refuse_note)?;
    let tree_present = |recipe: &str| -> Option<bool> {
        let index = graph.index_of(recipe)?;
        let dir = root.join(&graph.record(index).path);
        let srcinfo = dir.join(".SRCINFO");
        let text = std::fs::read_to_string(&srcinfo).ok()?;
        let metadata = gsa_recipe::parse_srcinfo(&text, &srcinfo.display().to_string()).ok()?;
        let base = gsa_model::RecipeId::new(&metadata.pkgbase?).ok()?;
        let profile = gsa_model::custom_build::read_policy(&dir).ok()?;
        let selected = match profile {
            Some(profile) => layout.for_profile(&profile.digest).ok()?,
            None => layout.clone(),
        };
        Some(gsa_model::config::build_tree_srcdir(&selected, base.as_str()).is_dir())
    };
    let result = (|| {
        if crate::output::is_human() {
            writeln!(out, "Recovery preview for {id}")?;
        }
        for recipe in &saved.order {
            let status = if saved.installed_from.contains_key(recipe) {
                "installed"
            } else if saved.completed.contains_key(recipe) {
                "archive-verified"
            } else if saved.reusable.contains_key(recipe) {
                "archive-ready-to-install"
            } else if tree_present(recipe) == Some(true) {
                "pending-tree-present"
            } else {
                "pending"
            };
            writeln!(out, "{recipe} {status}")?;
        }
        Ok::<_, std::io::Error>(())
    })();
    result.map_err(|error| Exit::Usage(error.to_string()))
}

pub(crate) fn finish(
    state: &StateRoot,
    id: &str,
    saved: &mut SavedRun,
    success: bool,
    err: &mut dyn Write,
) -> Result<(), Exit> {
    if !success {
        return Ok(());
    }
    saved.finished = true;
    RecoveryStore::replace(state, id, saved, err)
        .map_err(|error| Exit::refuse_note(error.to_string()))?;
    let mut parent = saved.parent.clone();
    while let Some(id) = parent {
        let Some(mut previous) = RecoveryStore::read::<SavedRun>(state, &id)
            .map_err(|error| Exit::refuse_note(error.to_string()))?
        else {
            break;
        };
        if previous.version != RECOVERY_VERSION {
            break;
        }
        previous.finished = true;
        parent = previous.parent.clone();
        RecoveryStore::replace(state, &id, &previous, err)
            .map_err(|error| Exit::refuse_note(error.to_string()))?;
    }
    Ok(())
}
