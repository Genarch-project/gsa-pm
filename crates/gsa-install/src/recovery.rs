//! Recoverable install steps bind transaction membership to the exact
//! pacman database entries observed before and after running pacman.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gsa_model::RecipeId;
use gsa_state::{RecoveryStore, StateRoot};
use serde::{Deserialize, Serialize};

use crate::{localdb::EntryIdentity, LocalDb};

/// Evidence for one managed install step in a saved run.
#[derive(Debug, PartialEq, Eq)]
pub enum TransactionState {
    /// This step did not submit a transaction.
    NoIntent,
    /// The installed database entries still match their pre-transaction identities.
    Untouched,
    /// All outputs matched the original already-current decision and remain installed.
    AlreadyCurrent,
    /// All members of the acknowledged transaction still match its receipt.
    Landed {
        /// Package names passed to pacman, including any adopted --with archives.
        packages: Vec<String>,
        /// One byte-bound source manifest per recipe archive actually installed.
        vcs_revisions: Vec<BTreeMap<String, String>>,
    },
    /// Something changed without a complete matching receipt.
    Ambiguous(String),
}

#[derive(Debug)]
pub enum ReconcileError {
    DatabaseLocked(String),
    Evidence(String),
}

impl std::fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::DatabaseLocked(message) | Self::Evidence(message) => message,
        };
        f.write_str(message)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Intent {
    format: u32,
    db_root: PathBuf,
    members: Vec<Member>,
    unavailable: Option<String>,
    closed_without_commit: bool,
}

#[derive(Deserialize, Serialize)]
struct Member {
    name: String,
    version: String,
    /// Only archives sent to pacman have a digest. An already-current split
    /// output is bound to its live identity alongside its installed siblings.
    archive_sha256: Option<String>,
    mtree_sha256: Option<String>,
    /// None for stock --with archives and unchanged split outputs.
    vcs_revisions: Option<BTreeMap<String, String>>,
    before: Option<InstalledIdentity>,
    landed: Option<EntryIdentity>,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct InstalledIdentity {
    version: String,
    entry: EntryIdentity,
}

pub(crate) struct Step<'a> {
    pub run_id: &'a str,
    pub recipe_id: &'a str,
    /// Recipe archive evidence retained even when ownership is disabled.
    pub unregistered: Option<&'a Result<Vec<crate::managed::Incoming>, String>>,
    pub current: Vec<String>,
    pub decision_db: &'a LocalDb,
}

impl Step<'_> {
    fn current_members(&self, db: &LocalDb) -> Result<Vec<Member>, String> {
        self.current
            .iter()
            .map(|name| {
                let before = observed_identity(self.decision_db, name)
                    .filter(|identity| Some(identity) == observed_identity(db, name).as_ref())
                    .ok_or_else(|| format!("installed {name} changed after its skip decision"))?;
                Ok(Member {
                    name: name.clone(),
                    version: before.version.clone(),
                    archive_sha256: None,
                    mtree_sha256: None,
                    vcs_revisions: None,
                    before: Some(before),
                    landed: None,
                })
            })
            .collect()
    }

    pub(crate) fn record_current(&self, state: &Path, root: &Path) -> Result<(), String> {
        Intent {
            format: 1,
            db_root: db_root(root)?,
            members: self.current_members(self.decision_db)?,
            unavailable: None,
            closed_without_commit: false,
        }
        .finish(state, self)
    }
}

fn database(root: &Path) -> Result<LocalDb, String> {
    let db = LocalDb::load_descriptors(root)?;
    if let Some(entry) = db.unreadable.first() {
        return Err(format!("incomplete pacman database: {entry}"));
    }
    if let Some(package) = db
        .packages()
        .into_iter()
        .find(|package| db.entry_identity(&package.name).is_none())
    {
        return Err(format!(
            "cannot verify pacman database entry for {}",
            package.name
        ));
    }
    Ok(db)
}

fn db_root(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|error| format!("cannot resolve pacman database {}: {error}", path.display()))
}

fn require_idle(root: &Path) -> Result<(), ReconcileError> {
    let lock = root.join("db.lck");
    match std::fs::symlink_metadata(&lock) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ReconcileError::Evidence(format!(
            "cannot inspect {}: {error}",
            lock.display()
        ))),
        Ok(meta) if !meta.is_file() => Err(ReconcileError::DatabaseLocked(format!(
            "pacman lock path {} is not a regular file; inspect it before retrying",
            lock.display()
        ))),
        Ok(_) => {
            if let Some(stale) = crate::register::stale_db_lock(root) {
                return Err(ReconcileError::DatabaseLocked(
                    crate::register::stale_db_lock_message(&stale),
                ));
            }
            Err(ReconcileError::DatabaseLocked(format!(
                "pacman database is locked at {}; wait for the transaction to finish and retry",
                lock.display()
            )))
        }
    }
}

impl Intent {
    fn classify(&self, identity: impl Fn(&str) -> Option<InstalledIdentity>) -> TransactionState {
        let committed = self.members.iter().any(|member| member.landed.is_some());
        for member in &self.members {
            let actual = identity(&member.name);
            if committed {
                if !actual.is_some_and(|actual| {
                    actual.version == member.version && Some(actual.entry) == member.landed
                }) {
                    return TransactionState::Ambiguous(format!(
                        "installed {} {} no longer matches the transaction receipt",
                        member.name, member.version
                    ));
                }
            } else if actual != member.before {
                return TransactionState::Ambiguous(format!(
                    "installed {} changed after the transaction intent, and no matching receipt survived",
                    member.name
                ));
            }
        }
        if !committed && !self.closed_without_commit {
            TransactionState::Ambiguous(
                "the transaction did not leave a final receipt; pacman may have survived the dispatcher".into(),
            )
        } else if !committed {
            TransactionState::Untouched
        } else if self
            .members
            .iter()
            .all(|member| member.archive_sha256.is_none())
        {
            TransactionState::AlreadyCurrent
        } else {
            TransactionState::Landed {
                packages: self
                    .members
                    .iter()
                    .filter(|member| member.archive_sha256.is_some())
                    .map(|member| member.name.clone())
                    .collect(),
                vcs_revisions: self
                    .members
                    .iter()
                    .filter_map(|member| member.vcs_revisions.clone())
                    .collect(),
            }
        }
    }

    pub(crate) fn begin(
        state: &Path,
        root: &Path,
        step: &Step<'_>,
        archives: &[PathBuf],
        incoming: &[crate::managed::Incoming],
    ) -> Result<Self, String> {
        let root = db_root(root)?;
        require_idle(&root).map_err(|error| error.to_string())?;
        let db = database(&root)?;
        let mut members = Vec::new();
        // The managed capture covers the leading recipe archives in the same
        // order. Hash only those it omitted, such as a stock --with archive.
        for (entry, archive) in incoming.iter().zip(archives) {
            let (name, version, digest, vcs_revisions) = entry.recovery_identity();
            members.push(Member::archive(
                &db,
                name.to_owned(),
                version.to_owned(),
                digest.to_owned(),
                Some(vcs_revisions.clone()),
                gsa_recipe::pkginfo::mtree_digest(archive).ok(),
            ));
        }
        for archive in archives.iter().skip(incoming.len()) {
            let info = gsa_recipe::pkginfo::read_pkginfo(archive)
                .map_err(|error| format!("cannot read {}: {error}", archive.display()))?;
            let (digest, _) = gsa_state::index::hash_archive(archive)
                .map_err(|error| format!("cannot hash {}: {error}", archive.display()))?;
            members.push(Member::archive(
                &db,
                info.pkgname,
                info.version,
                digest,
                None,
                gsa_recipe::pkginfo::mtree_digest(archive).ok(),
            ));
        }
        let mut names: BTreeSet<String> =
            members.iter().map(|member| member.name.clone()).collect();
        if names.len() != archives.len() || names.len() != members.len() || names.is_empty() {
            return Err("transaction recovery requires a nonempty, unique archive set".into());
        }
        for member in step.current_members(&db)? {
            if !names.insert(member.name.clone()) {
                return Err(format!(
                    "duplicate archive output in transaction recovery: {}",
                    member.name
                ));
            }
            members.push(member);
        }
        let intent = Self {
            format: 1,
            db_root: root,
            members,
            unavailable: None,
            closed_without_commit: false,
        };
        require_idle(&intent.db_root).map_err(|error| error.to_string())?;
        intent.save(state, step)?;
        Ok(intent)
    }

    pub(crate) fn record_unavailable(
        state: &Path,
        root: PathBuf,
        step: &Step<'_>,
        error: String,
    ) -> Result<(), String> {
        Self {
            format: 1,
            db_root: root,
            members: Vec::new(),
            unavailable: Some(error),
            closed_without_commit: false,
        }
        .save(state, step)
    }

    pub(crate) fn close_failed(mut self, state: &Path, step: &Step<'_>) -> Result<(), String> {
        self.closed_without_commit = true;
        // Reconciliation still checks that every installed member matches
        // its pre-transaction identity before it accepts a retry.
        self.save(state, step)
    }

    pub(crate) fn finish(mut self, state: &Path, step: &Step<'_>) -> Result<(), String> {
        require_idle(&self.db_root).map_err(|error| error.to_string())?;
        let db = database(&self.db_root)?;
        for member in &mut self.members {
            let actual = expected_identity(&db, &member.name, &member.version)?;
            let changed = member.before.as_ref() != Some(&actual);
            if changed != member.archive_sha256.is_some() {
                return Err(format!(
                    "installed {} {} has an unexpected post-transaction identity",
                    member.name, member.version,
                ));
            }
            if changed {
                let observed = db
                    .entry_path(&member.name)
                    .and_then(|path| gsa_state::index::hash_archive(&path.join("mtree")).ok())
                    .map(|(digest, _)| digest);
                if observed.is_none() || observed != member.mtree_sha256 {
                    return Err(format!(
                        "installed {} does not have a matching archive manifest",
                        member.name
                    ));
                }
            }
            member.landed = Some(actual.entry);
        }
        require_idle(&self.db_root).map_err(|error| error.to_string())?;
        self.save(state, step)
    }

    fn save(&self, state: &Path, step: &Step<'_>) -> Result<(), String> {
        let recipe = RecipeId::new(step.recipe_id)
            .map_err(|error| format!("invalid recipe id {:?}", error.0))?;
        RecoveryStore::write_evidence(
            &StateRoot::open_readonly(state),
            step.run_id,
            &recipe,
            self,
            &mut std::io::stderr(),
        )
        .map_err(|error| error.to_string())
    }
}

impl Member {
    fn archive(
        db: &LocalDb,
        name: String,
        version: String,
        digest: String,
        vcs_revisions: Option<BTreeMap<String, String>>,
        mtree_sha256: Option<String>,
    ) -> Self {
        Self {
            before: observed_identity(db, &name),
            name,
            version,
            archive_sha256: Some(digest),
            mtree_sha256,
            vcs_revisions,
            landed: None,
        }
    }
}

fn observed_identity(db: &LocalDb, name: &str) -> Option<InstalledIdentity> {
    Some(InstalledIdentity {
        version: db.get(name)?.version.clone(),
        entry: db.entry_identity(name)?,
    })
}

fn expected_identity(db: &LocalDb, name: &str, version: &str) -> Result<InstalledIdentity, String> {
    observed_identity(db, name)
        .filter(|actual| actual.version == version)
        .ok_or_else(|| format!("cannot verify installed {name} {version}"))
}

/// Check all saved install steps against a single read of the live database.
pub fn reconcile_all<'a>(
    state: &Path,
    conf: Option<&Path>,
    run_id: &str,
    recipe_ids: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, TransactionState>, ReconcileError> {
    let state = StateRoot::open_readonly(state);
    let mut intents = Vec::new();
    let mut results = BTreeMap::new();
    for id in recipe_ids {
        let recipe = RecipeId::new(id).map_err(|error| {
            ReconcileError::Evidence(format!("invalid recipe id {:?}", error.0))
        })?;
        match RecoveryStore::read_evidence::<Intent>(&state, run_id, &recipe)
            .map_err(|error| ReconcileError::Evidence(error.to_string()))?
        {
            Some(intent) if intent.unavailable.is_some() => {
                return Err(ReconcileError::Evidence(format!(
                    "{recipe}: transaction cannot be verified ({})",
                    intent.unavailable.expect("unavailable evidence"),
                )));
            }
            Some(intent) if intent.format == 1 && !intent.members.is_empty() => {
                intents.push((recipe, intent));
            }
            Some(_) => {
                return Err(ReconcileError::Evidence(format!(
                    "invalid transaction recovery record for {recipe}"
                )));
            }
            None => {
                results.insert(id.to_owned(), TransactionState::NoIntent);
            }
        }
    }
    if !intents.is_empty() {
        let root = crate::pacman_db_root_for(conf)
            .and_then(|path| db_root(&path))
            .map_err(ReconcileError::Evidence)?;
        require_idle(&root)?;
        let db = database(&root).map_err(ReconcileError::Evidence)?;
        for (id, intent) in intents {
            let result = if root == intent.db_root {
                intent.classify(|name| observed_identity(&db, name))
            } else {
                TransactionState::Ambiguous(format!(
                    "pacman database changed from {} to {}",
                    intent.db_root.display(),
                    root.display()
                ))
            };
            results.insert(id.to_string(), result);
        }
        require_idle(&root)?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: EntryIdentity = EntryIdentity::test(11);
    const NEW: EntryIdentity = EntryIdentity::test(12);

    #[test]
    fn pending_same_version_replacement_is_ambiguous() {
        let mut txn = intent(None);
        assert!(matches!(
            txn.classify(|_| Some(installed(OLD))),
            TransactionState::Ambiguous(_)
        ));
        txn.closed_without_commit = true;
        assert_eq!(
            txn.classify(|_| Some(installed(OLD))),
            TransactionState::Untouched
        );
        assert!(matches!(
            txn.classify(|_| Some(installed(NEW))),
            TransactionState::Ambiguous(_)
        ));
        txn.members[0].landed = Some(NEW);
        assert_eq!(
            txn.classify(|_| Some(installed(NEW))),
            TransactionState::Landed {
                packages: vec!["provider".into()],
                vcs_revisions: vec![BTreeMap::new()]
            }
        );
        assert!(matches!(
            txn.classify(|_| Some(installed(OLD))),
            TransactionState::Ambiguous(_)
        ));
    }

    #[test]
    fn replacing_an_already_current_split_output_invalidates_the_group_receipt() {
        let mut txn = intent(Some(NEW));
        txn.members.push(Member {
            name: "split".into(),
            version: "0:1-1".into(),
            archive_sha256: None,
            mtree_sha256: None,
            vcs_revisions: None,
            before: Some(installed(OLD)),
            landed: Some(OLD),
        });
        txn.members.push(Member {
            name: "stock".into(),
            version: "0:1-1".into(),
            archive_sha256: Some("stock-digest".into()),
            mtree_sha256: None,
            vcs_revisions: None,
            before: Some(installed(OLD)),
            landed: Some(NEW),
        });
        assert_eq!(
            txn.classify(|name| Some(installed(if name == "split" { OLD } else { NEW }))),
            TransactionState::Landed {
                packages: vec!["provider".into(), "stock".into()],
                vcs_revisions: vec![BTreeMap::new()]
            }
        );
        assert!(matches!(
            txn.classify(|_| Some(installed(NEW))),
            TransactionState::Ambiguous(_)
        ));
    }

    fn installed(entry: EntryIdentity) -> InstalledIdentity {
        InstalledIdentity {
            version: "0:1-1".into(),
            entry,
        }
    }

    fn intent(landed: Option<EntryIdentity>) -> Intent {
        Intent {
            format: 1,
            db_root: "/pacman".into(),
            unavailable: None,
            closed_without_commit: false,
            members: vec![Member {
                name: "provider".into(),
                version: "0:1-1".into(),
                archive_sha256: Some("archive-digest".into()),
                mtree_sha256: None,
                vcs_revisions: Some(BTreeMap::new()),
                before: Some(installed(OLD)),
                landed,
            }],
        }
    }
}
