//! Durable saved-run documents. The CLI owns the replay schema and the
//! caller holds the run lock for writes. History readers use the same run
//! directory ID even when positional history indexes are compacted.

use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use gsa_model::RecipeId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{store, StateError, StateRoot};

const RECOVERY_DIR: &str = "recovery";
const MANIFEST: &str = "recovery.json";
pub const RECOVERY_VERSION: u32 = 1;

#[derive(Deserialize)]
pub struct RecoveryRetention {
    version: u32,
    #[serde(default)]
    finished: bool,
    pub parent: Option<String>,
}

impl RecoveryRetention {
    pub fn is_finished(&self) -> bool {
        self.version == RECOVERY_VERSION && self.finished
    }
}

pub struct RecoveryStore;

impl RecoveryStore {
    /// Reserve the run ID exclusively and publish its first replay manifest.
    pub fn create<T: Serialize>(
        state: &StateRoot,
        id: &str,
        manifest: &T,
        err: &mut dyn Write,
    ) -> Result<(), StateError> {
        check_id(id)?;
        let parent =
            Directory::open(state.path(), state.path().to_path_buf())?.ok_or_else(|| {
                StateError::Io(format!("missing state root {}", state.path().display()))
            })?;
        match fs::DirBuilder::new()
            .mode(0o755)
            .create(parent.at(RECOVERY_DIR))
        {
            Ok(()) => parent.sync()?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error("create", &parent.path.join(RECOVERY_DIR), error)),
        }
        let (runs, uid) = writable_runs(state)?;
        let path = runs.dir.at(id);
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&path)
            .map_err(|error| {
                StateError::Create(format!(
                    "cannot reserve recovery run {id} at {}: {error}",
                    runs.dir.path.join(id).display()
                ))
            })?;
        let dir = runs
            .dir
            .child(id)?
            .ok_or_else(|| StateError::Io(format!("new recovery run {id} is missing")))?;
        write_document(&dir, MANIFEST, uid, manifest, err)?;
        runs.dir.sync()?;
        // A new state root may have acquired recovery/ during this invocation.
        runs.state.sync()?;
        if let Some(parent) = state
            .path()
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            sync_directory(parent)?;
        }
        Ok(())
    }

    /// Read without creating directories, changing permissions or adopting
    /// someone else's saved state. A regular user may read root-owned state.
    pub fn read<T: DeserializeOwned>(state: &StateRoot, id: &str) -> Result<Option<T>, StateError> {
        let Some((dir, uid)) = run_dir(state, id)? else {
            return Ok(None);
        };
        read_document(&dir, MANIFEST, uid)
    }

    /// Replace a previously published manifest after a progress checkpoint.
    pub fn replace<T: Serialize>(
        state: &StateRoot,
        id: &str,
        manifest: &T,
        err: &mut dyn Write,
    ) -> Result<(), StateError> {
        let (dir, uid) = writable_run(state, id)?;
        if open_document(&dir, MANIFEST, uid)?.is_none() {
            return Err(StateError::Io(format!("recovery run {id} has no manifest")));
        }
        write_document(&dir, MANIFEST, uid, manifest, err)
    }

    /// Read durable evidence for one managed package's install transaction.
    pub fn read_evidence<T: DeserializeOwned>(
        state: &StateRoot,
        id: &str,
        recipe: &RecipeId,
    ) -> Result<Option<T>, StateError> {
        let name = evidence_name(recipe)?;
        let Some((dir, uid)) = run_dir(state, id)? else {
            return Ok(None);
        };
        read_document(&dir, &name, uid)
    }

    /// Publish install evidence under the same run lock as its manifest.
    pub fn write_evidence<T: Serialize>(
        state: &StateRoot,
        id: &str,
        recipe: &RecipeId,
        evidence: &T,
        err: &mut dyn Write,
    ) -> Result<(), StateError> {
        let name = evidence_name(recipe)?;
        let (dir, uid) = writable_run(state, id)?;
        if open_document(&dir, MANIFEST, uid)?.is_none() {
            return Err(StateError::Io(format!("recovery run {id} has no manifest")));
        }
        write_document(&dir, &name, uid, evidence, err)
    }

    /// Only a completed manifest in the current schema is eligible for removal.
    pub fn is_finished(state: &StateRoot, id: &str) -> Result<bool, StateError> {
        Ok(Self::read::<RecoveryRetention>(state, id)?
            .is_some_and(|manifest| manifest.is_finished()))
    }

    /// Remove a completed saved run while the maintenance caller holds the
    /// run lock. Pending and foreign-version manifests are kept.
    pub fn remove_finished(state: &StateRoot, id: &str) -> Result<(), StateError> {
        check_id(id)?;
        let (runs, uid) = writable_runs(state)?;
        let dir = checked_child(&runs.dir, id, uid)?
            .ok_or_else(|| StateError::Io(format!("recovery run {id} is missing")))?;
        let finished = read_document::<RecoveryRetention>(&dir, MANIFEST, uid)?
            .is_some_and(|manifest| manifest.is_finished());
        if !finished {
            return Err(StateError::Io(format!(
                "recovery run {id} is not marked finished"
            )));
        }
        fs::remove_dir_all(runs.dir.at(id))
            .map_err(|error| io_error("remove", &dir.path, error))?;
        runs.dir.sync()
    }

    /// Discover saved IDs independently of positional history and its pruning.
    pub fn list(state: &StateRoot) -> Result<Vec<String>, StateError> {
        let Some((runs, uid)) = owned_runs(state)? else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::new();
        for entry in fs::read_dir(runs.dir.at("."))
            .map_err(|error| io_error("list", &runs.dir.path, error))?
        {
            let entry = entry.map_err(|error| io_error("list", &runs.dir.path, error))?;
            let Some(id) = entry.file_name().into_string().ok() else {
                continue;
            };
            if valid_id(&id)
                && let Some(dir) = checked_child(&runs.dir, &id, uid)?
                && open_document(&dir, MANIFEST, uid)?.is_some()
            {
                ids.push(id);
            }
        }
        ids.sort_by_cached_key(|id| {
            id.split('-')
                .map(|part| part.parse::<u128>().unwrap_or(u128::MAX))
                .collect::<Vec<_>>()
        });
        Ok(ids)
    }
}

fn evidence_name(recipe: &RecipeId) -> Result<String, StateError> {
    // RecipeId's derived deserialization does not call its constructor.
    let recipe = RecipeId::new(recipe.as_str())
        .map_err(|_| StateError::Io("invalid recovery evidence recipe ID".into()))?;
    Ok(format!("transaction-{recipe}.json"))
}

fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.contains('-')
        && id
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn check_id(id: &str) -> Result<(), StateError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(StateError::Io(format!("invalid recovery run ID {id:?}")))
    }
}

fn io_error(operation: &str, path: &Path, error: Error) -> StateError {
    StateError::Io(format!(
        "cannot {operation} recovery state at {}: {error}",
        path.display()
    ))
}

fn sync_directory(dir: &Path) -> Result<(), StateError> {
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|error| io_error("sync", dir, error))
}

// Linux flags. Directory handles anchor each open to the directory whose
// owner was checked even if the user-owned state parent is renamed.
const O_NONBLOCK: i32 = 0o4000;
const O_DIRECTORY: i32 = 0o200000;
const O_NOFOLLOW: i32 = 0o400000;

struct Directory {
    file: File,
    path: PathBuf,
}

impl Directory {
    fn open(path: &Path, label: PathBuf) -> Result<Option<Self>, StateError> {
        let file = open_optional(path, &label, O_NOFOLLOW | O_DIRECTORY)?;
        Ok(file.map(|file| Self { file, path: label }))
    }

    fn at(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd())).join(name)
    }

    fn child(&self, name: &str) -> Result<Option<Self>, StateError> {
        Self::open(&self.at(name), self.path.join(name))
    }

    fn checked_owner(&self, expected: impl FnOnce(u32) -> bool) -> Result<u32, StateError> {
        let meta = self
            .file
            .metadata()
            .map_err(|error| io_error("inspect", &self.path, error))?;
        if !expected(meta.uid()) || meta.mode() & 0o022 != 0 {
            return Err(StateError::Ownership(format!(
                "recovery directory {} must be owned and writable only by the state owner",
                self.path.display()
            )));
        }
        Ok(meta.uid())
    }

    fn sync(&self) -> Result<(), StateError> {
        self.file
            .sync_all()
            .map_err(|error| io_error("sync", &self.path, error))
    }
}

struct Runs {
    state: Directory,
    dir: Directory,
}

fn open_optional(path: &Path, label: &Path, flags: i32) -> Result<Option<File>, StateError> {
    match OpenOptions::new().read(true).custom_flags(flags).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("open", label, error)),
    }
}

fn open_document(dir: &Directory, name: &str, uid: u32) -> Result<Option<File>, StateError> {
    let label = dir.path.join(name);
    let Some(file) = open_optional(&dir.at(name), &label, O_NOFOLLOW | O_NONBLOCK)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|error| io_error("inspect", &label, error))?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(StateError::Ownership(format!(
            "recovery document {} must be a regular file owned and writable only by the state owner",
            label.display()
        )));
    }
    Ok(Some(file))
}

fn checked_child(parent: &Directory, id: &str, uid: u32) -> Result<Option<Directory>, StateError> {
    let Some(child) = parent.child(id)? else {
        return Ok(None);
    };
    child.checked_owner(|found| found == uid)?;
    Ok(Some(child))
}

fn owned_runs(state: &StateRoot) -> Result<Option<(Runs, u32)>, StateError> {
    let Some(state) = Directory::open(state.path(), state.path().to_path_buf())? else {
        return Ok(None);
    };
    let Some(dir) = state.child(RECOVERY_DIR)? else {
        return Ok(None);
    };
    let uid = dir.checked_owner(|uid| uid == 0 || uid == gsa_sched::signals::current_uid())?;
    Ok(Some((Runs { state, dir }, uid)))
}

fn writable_runs(state: &StateRoot) -> Result<(Runs, u32), StateError> {
    let (runs, uid) = owned_runs(state)?.ok_or_else(|| {
        StateError::Io(format!(
            "recovery state directory {} is missing",
            state.path().display()
        ))
    })?;
    require_writer(&runs.dir.path, uid)?;
    Ok((runs, uid))
}

fn run_dir(state: &StateRoot, id: &str) -> Result<Option<(Directory, u32)>, StateError> {
    check_id(id)?;
    let Some((runs, uid)) = owned_runs(state)? else {
        return Ok(None);
    };
    Ok(checked_child(&runs.dir, id, uid)?.map(|dir| (dir, uid)))
}

fn writable_run(state: &StateRoot, id: &str) -> Result<(Directory, u32), StateError> {
    let (dir, uid) = run_dir(state, id)?
        .ok_or_else(|| StateError::Io(format!("recovery run {id} is missing")))?;
    require_writer(&dir.path, uid)?;
    Ok((dir, uid))
}

fn require_writer(path: &Path, uid: u32) -> Result<(), StateError> {
    if uid != gsa_sched::signals::current_uid() {
        return Err(StateError::Ownership(format!(
            "only the state owner can write recovery state at {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_document<T: DeserializeOwned>(
    dir: &Directory,
    name: &str,
    uid: u32,
) -> Result<Option<T>, StateError> {
    let Some(file) = open_document(dir, name, uid)? else {
        return Ok(None);
    };
    let path = dir.path.join(name);
    serde_json::from_reader(std::io::BufReader::new(file))
        .map(Some)
        .map_err(|error| {
            StateError::Io(format!(
                "cannot decode recovery document {}: {error}",
                path.display()
            ))
        })
}

fn write_document<T: Serialize>(
    dir: &Directory,
    name: &str,
    uid: u32,
    value: &T,
    err: &mut dyn Write,
) -> Result<(), StateError> {
    let path = dir.path.join(name);
    open_document(dir, name, uid)?;
    let data = serde_json::to_vec(value).map_err(|error| {
        StateError::Io(format!(
            "cannot encode recovery document {}: {error}",
            path.display()
        ))
    })?;
    store::replace_body(&dir.at(name), &data, err).map_err(|error| {
        StateError::Io(format!(
            "cannot publish recovery document {}: {error}",
            path.display()
        ))
    })?;
    dir.sync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(name: &str) -> StateRoot {
        let dir =
            std::env::temp_dir().join(format!("gsa-recovery-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        StateRoot::open(&dir).unwrap()
    }

    #[test]
    fn recovery_manifest_keeps_its_id_across_checkpoints() {
        let state = scratch("checkpoint");
        let id = "1234-5678-9";
        let initial = json!({"pending": ["one", "two"]});
        let checkpoint = json!({"pending": ["two"]});
        assert_eq!(
            RecoveryStore::read::<serde_json::Value>(&state, id).unwrap(),
            None
        );
        RecoveryStore::create(&state, id, &initial, &mut Vec::new()).unwrap();
        assert!(RecoveryStore::create(&state, id, &checkpoint, &mut Vec::new()).is_err());
        assert_eq!(
            RecoveryStore::read::<serde_json::Value>(&state, id).unwrap(),
            Some(initial)
        );
        RecoveryStore::replace(&state, id, &checkpoint, &mut Vec::new()).unwrap();
        assert_eq!(
            RecoveryStore::read::<serde_json::Value>(&state, id).unwrap(),
            Some(checkpoint)
        );
        assert_eq!(RecoveryStore::list(&state).unwrap(), vec![id]);
    }

    #[test]
    fn corrupt_and_redirected_manifests_are_refused() {
        let state = scratch("corrupt");
        let id = "1234-5678";
        RecoveryStore::create(&state, id, &json!({"keep": true}), &mut Vec::new()).unwrap();
        let manifest = state.path().join(RECOVERY_DIR).join(id).join(MANIFEST);
        std::fs::write(&manifest, "{").unwrap();
        let error = RecoveryStore::read::<serde_json::Value>(&state, id).unwrap_err();
        assert!(error
            .to_string()
            .contains("cannot decode recovery document"));
        assert!(RecoveryStore::read::<serde_json::Value>(&state, "../outside").is_err());

        let outside = state.path().join("outside");
        std::fs::write(&outside, "sentinel").unwrap();
        std::fs::remove_file(&manifest).unwrap();
        std::os::unix::fs::symlink(&outside, &manifest).unwrap();
        assert!(RecoveryStore::read::<serde_json::Value>(&state, id).is_err());
        assert!(
            RecoveryStore::replace(&state, id, &json!({"keep": false}), &mut Vec::new()).is_err()
        );
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "sentinel");
    }

    #[test]
    fn root_runs_can_live_below_a_user_owned_state_directory() {
        if gsa_sched::signals::current_uid() != 0 {
            return;
        }
        use std::os::unix::fs::chown;
        let state = scratch("mixed-owners");
        chown(state.path(), Some(1000), None).unwrap();
        let id = "1234-5678";
        let manifest = json!({"keep": true});
        RecoveryStore::create(&state, id, &manifest, &mut Vec::new()).unwrap();
        assert_eq!(
            RecoveryStore::read::<serde_json::Value>(&state, id).unwrap(),
            Some(manifest)
        );
        chown(state.path().join(RECOVERY_DIR), Some(1000), None).unwrap();
        assert!(RecoveryStore::read::<serde_json::Value>(&state, id).is_err());
        assert!(RecoveryStore::create(&state, "1234-5679", &json!({}), &mut Vec::new()).is_err());
    }
}
