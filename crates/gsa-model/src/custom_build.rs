//! Typed build policy carried in the engine's sparse worker stage.

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

use crate::toolchain::Toolchain;

const POLICY_DIR: &str = "config/custom-build";
const POLICY_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub digest: String,
    pub toolchain: Option<Toolchain>,
    pub extra_cflags: Option<String>,
    pub extra_ldflags: Option<String>,
    pub checks: Option<bool>,
    pub debug: Option<bool>,
    pub jobs: Option<u32>,
}

pub(crate) fn validate_digest(digest: &str) -> Result<(), String> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("invalid custom build digest (expected 64 lowercase hex digits)".into())
    }
}

impl Policy {
    pub fn layout(
        &self,
        stock: &crate::config::BuildLayout,
    ) -> Result<crate::config::BuildLayout, String> {
        stock.for_profile(&self.digest)
    }

    fn validate(&self) -> Result<(), String> {
        validate_digest(&self.digest)?;
        if self.jobs == Some(0) {
            return Err("custom build jobs must be positive".into());
        }
        if [&self.extra_cflags, &self.extra_ldflags]
            .into_iter()
            .flatten()
            .any(|flags| flags.chars().any(char::is_control))
        {
            return Err("custom build flags contain a control character".into());
        }
        Ok(())
    }
}

fn marker(root: &Path, relative: &Path) -> PathBuf {
    root.join(POLICY_DIR).join(relative).join("policy.json")
}

/// Publish policy outside the recipe's payload. Catalog staging calls this
/// as the build user before making the complete worker stage visible.
pub fn write_policy(root: &Path, relative: &Path, policy: &Policy) -> Result<(), String> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!(
            "invalid custom build recipe path {}",
            relative.display()
        ));
    }
    policy.validate()?;
    let path = marker(root, relative);
    let data = serde_json::to_vec(policy).map_err(|e| e.to_string())?;
    if data.len() as u64 > POLICY_LIMIT {
        return Err("custom build policy exceeds the file size limit".into());
    }
    fs::create_dir_all(path.parent().expect("recipe policy parent"))
        .and_then(|()| OpenOptions::new().create_new(true).write(true).open(&path))
        .and_then(|mut file| file.write_all(&data))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn open_regular(path: &Path) -> Result<Option<File>, String> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(format!("cannot open {}: {error}", path.display())),
    };
    if !file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?
        .is_file()
    {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(Some(file))
}

/// Read policy from an engine worker stage. Ordinary recipe directories
/// carry their native settings and never interpret a payload file as policy.
pub fn read_policy(recipe_dir: &Path) -> Result<Option<Policy>, String> {
    for root in recipe_dir.ancestors().skip(1) {
        match fs::symlink_metadata(root.join(POLICY_DIR)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "cannot read custom build policy under {}: {error}",
                    root.display()
                ));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a custom build policy directory",
                    root.join(POLICY_DIR).display()
                ));
            }
        }
        let root_marker = root.join("config").join(crate::config::RECIPE_STORE_MARKER);
        let Some(root_marker) = open_regular(&root_marker)? else {
            continue;
        };
        let mut stamp = String::new();
        root_marker
            .take(128)
            .read_to_string(&mut stamp)
            .map_err(|e| e.to_string())?;
        if stamp != crate::config::WORKER_STORE_MARKER {
            continue;
        }
        let relative = recipe_dir.strip_prefix(root).expect("recipe ancestor");
        let path = marker(root, relative);
        let Some(file) = open_regular(&path)? else {
            return Ok(None);
        };
        let mut data = Vec::new();
        file.take(POLICY_LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if data.len() as u64 > POLICY_LIMIT {
            return Err(format!(
                "{} exceeds the custom build policy size limit",
                path.display()
            ));
        }
        let policy: Policy = serde_json::from_slice(&data)
            .map_err(|error| format!("invalid custom build policy {}: {error}", path.display()))?;
        policy
            .validate()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        return Ok(Some(policy));
    }
    Ok(None)
}

/// Profile builds and bundled builds have independent compiler markers.
pub fn marker_id<'a>(recipe: &'a str, policy: Option<&Policy>) -> Cow<'a, str> {
    match policy {
        Some(policy) => Cow::Owned(format!("{recipe}@{}", policy.digest)),
        None => Cow::Borrowed(recipe),
    }
}
