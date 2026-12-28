//! User-owned, package-specific overlays for verified recipes.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const MANIFEST: &str = "profile.toml";
const RECEIPT: &str = ".validation";
const SCRIPT: &str = "PKGBUILD";
const PATCH: &str = "PKGBUILD.patch";
const METADATA: &str = ".SRCINFO";
const FILE_LIMIT: u64 = 16 * 1024 * 1024;
const PROFILE_LIMIT: usize = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_ASSETS: usize = 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub toolchain: Option<String>,
    pub extra_cflags: Option<String>,
    pub extra_ldflags: Option<String>,
    pub checks: Option<bool>,
    pub debug: Option<bool>,
    pub jobs: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    base: String,
    #[serde(default)]
    build: Settings,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    inputs: String,
    metadata: String,
}

pub(crate) fn root(home: &Path, xdg_data_home: Option<&Path>) -> PathBuf {
    xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("gsa/custom-recipe")
}

#[derive(Clone, Debug)]
pub(crate) struct Store {
    path: PathBuf,
}

impl Store {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn exists(&self) -> Result<bool, String> {
        optional_directory(&self.path).map(|root| root.is_some())
    }

    pub(crate) fn list(&self, recipe: Option<&str>) -> Result<Vec<(String, String)>, String> {
        if let Some(recipe) = recipe {
            validate_recipe(recipe)?;
        }
        let Some(root) = optional_directory(&self.path)? else {
            return Ok(Vec::new());
        };
        let recipes = match recipe {
            Some(recipe) => vec![recipe.to_owned()],
            None => subdirectories(&root)?,
        };
        let mut rows = Vec::new();
        for recipe in recipes.into_iter().filter(|name| valid_recipe_id(name)) {
            let Some(dir) = optional_directory(&fd_path(&root).join(&recipe))? else {
                continue;
            };
            for name in subdirectories(&dir)?
                .into_iter()
                .filter(|name| valid_profile_name(name))
            {
                rows.push((recipe.clone(), name));
            }
        }
        Ok(rows)
    }

    pub(crate) fn default(&self, recipe: &str) -> Result<Option<String>, String> {
        validate_recipe(recipe)?;
        let Some(root) = optional_directory(&self.path)? else {
            return Ok(None);
        };
        let Some(dir) = optional_directory(&fd_path(&root).join(recipe))? else {
            return Ok(None);
        };
        let Some(bytes) = optional_file(&fd_path(&dir).join("default"), true)? else {
            return Ok(None);
        };
        let name = utf8(&bytes, "default profile")?.trim();
        validate_profile(name)?;
        Ok(Some(name.to_owned()))
    }

    pub(crate) fn set_default(&self, recipe: &str, name: Option<&str>) -> Result<(), String> {
        validate_recipe(recipe)?;
        let path = self.path.join(recipe).join("default");
        match name {
            Some(name) => {
                self.load(recipe, name)?.validated_srcinfo()?;
                atomic_write(&path, format!("{name}\n").as_bytes())
            }
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(path_error(&path, error)),
            },
        }
    }

    pub(crate) fn init(
        &self,
        recipe: &str,
        name: &str,
        base_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_recipe(recipe)?;
        validate_profile(name)?;
        let pkgbuild = read_file(&base_dir.join(SCRIPT), false)?;
        let srcinfo = read_file(&base_dir.join(METADATA), false)?;
        let manifest = Manifest {
            base: base_fingerprint(&pkgbuild, &srcinfo),
            build: Settings::default(),
        };
        let body = toml::to_string(&manifest).map_err(|error| error.to_string())?;
        let package_path = self.path.join(recipe);
        fs::create_dir_all(&package_path).map_err(|error| path_error(&package_path, error))?;
        let path = package_path.join(name);
        fs::create_dir(&path).map_err(|error| path_error(&path, error))?;
        let result = (|| {
            let files = path.join("files");
            fs::create_dir(&files).map_err(|error| path_error(&files, error))?;
            write_new(&path.join(MANIFEST), body.as_bytes(), 0o600)?;
            write_new(&path.join("PKGBUILD.base"), &pkgbuild, 0o600)?;
            Ok(path.clone())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&path);
        }
        result
    }

    /// Advance an existing profile to a verified base when its patch still
    /// applies. Keep the old validation receipt so the changed inputs require
    /// a separate validation after the rebase.
    pub(crate) fn rebase(&self, recipe: &str, name: &str, base_dir: &Path) -> Result<(), String> {
        let mut profile = self.load(recipe, name)?;
        let pkgbuild = read_file(&base_dir.join(SCRIPT), false)?;
        let metadata = read_file(&base_dir.join(METADATA), false)?;
        if let Some(patch) = &profile.patch {
            patched_pkgbuild(&pkgbuild, patch)?;
        }
        profile.manifest.base = base_fingerprint(&pkgbuild, &metadata);
        let body = toml::to_string(&profile.manifest).map_err(|error| error.to_string())?;
        atomic_write(&profile.path.join("PKGBUILD.base"), &pkgbuild)?;
        atomic_write(&profile.path.join(MANIFEST), body.as_bytes())
    }

    pub(crate) fn load(&self, recipe: &str, name: &str) -> Result<Profile, String> {
        validate_recipe(recipe)?;
        validate_profile(name)?;
        let path = self.path.join(recipe).join(name);
        self.load_profile(recipe, name, &path)
            .map_err(|error| path_error(&path, error))
    }

    fn load_profile(&self, recipe: &str, name: &str, path: &Path) -> Result<Profile, String> {
        let root = directory(&self.path)?;
        let package = directory(&fd_path(&root).join(recipe))?;
        let dir = directory(&fd_path(&package).join(name))?;
        let pinned = fd_path(&dir);
        let manifest_bytes = read_file(&pinned.join(MANIFEST), true)?;
        let manifest: Manifest = toml::from_str(utf8(&manifest_bytes, MANIFEST)?)
            .map_err(|error| format!("{}: {error}", path.join(MANIFEST).display()))?;
        if !valid_digest(&manifest.base) {
            return Err(format!(
                "{}: invalid base digest",
                path.join(MANIFEST).display()
            ));
        }
        manifest.build.validate()?;
        let patch = optional_file(&pinned.join(PATCH), true)?;
        let mut assets = Vec::new();
        if let Some(dir) = optional_directory(&pinned.join("files"))? {
            read_assets(&dir, Path::new(""), &mut assets, &mut 0, 0)?;
        }
        let metadata = optional_file(&pinned.join(METADATA), true)?;
        let receipt = optional_file(&pinned.join(RECEIPT), true)?
            .map(|bytes| toml::from_str(utf8(&bytes, RECEIPT)?).map_err(|error| error.to_string()))
            .transpose()?;
        let mut hash = Sha256::new();
        hash_field(&mut hash, b"gsa-custom-recipe-v1");
        hash_field(&mut hash, &manifest_bytes);
        hash_field(&mut hash, &[u8::from(patch.is_some())]);
        hash_field(&mut hash, patch.as_deref().unwrap_or_default());
        for asset in &assets {
            hash_field(&mut hash, asset.path.as_os_str().as_encoded_bytes());
            hash_field(&mut hash, &asset.mode.to_le_bytes());
            hash_field(&mut hash, &asset.bytes);
        }
        Ok(Profile {
            path: path.to_path_buf(),
            manifest,
            patch,
            assets,
            metadata,
            receipt,
            inputs: format!("{:x}", hash.finalize()),
        })
    }
}

impl Settings {
    fn validate(&self) -> Result<(), String> {
        if self
            .toolchain
            .as_deref()
            .is_some_and(|value| !matches!(value, "gcc" | "clang"))
        {
            return Err("profile toolchain must be gcc or clang".into());
        }
        if self.jobs == Some(0) {
            return Err("profile jobs must be greater than zero".into());
        }
        for value in [self.extra_cflags.as_deref(), self.extra_ldflags.as_deref()]
            .into_iter()
            .flatten()
        {
            if value.chars().any(char::is_control) {
                return Err("profile compiler flags must be single-line text".into());
            }
        }
        Ok(())
    }
}

struct Asset {
    path: PathBuf,
    bytes: Vec<u8>,
    mode: u32,
}

pub(crate) struct Profile {
    path: PathBuf,
    manifest: Manifest,
    patch: Option<Vec<u8>>,
    assets: Vec<Asset>,
    metadata: Option<Vec<u8>>,
    receipt: Option<Receipt>,
    inputs: String,
}

impl Profile {
    pub(crate) fn settings(&self) -> &Settings {
        &self.manifest.build
    }

    pub(crate) fn digest(&self) -> String {
        self.digest_with(self.metadata.as_deref().unwrap_or_default())
    }

    pub(crate) fn validated_srcinfo(&self) -> Result<&[u8], String> {
        if let (Some(metadata), Some(receipt)) = (&self.metadata, &self.receipt)
            && receipt.inputs == self.inputs
            && receipt.metadata == digest(metadata)
        {
            return Ok(metadata);
        }
        Err(format!(
            "{}: profile inputs changed or have not been validated; validate the profile and start a fresh plan",
            self.path.display()
        ))
    }

    /// Check the verified base before reading effective metadata in the planner.
    pub(crate) fn check_base(&self, pkgbuild: &[u8], metadata: &[u8]) -> Result<(), String> {
        if base_fingerprint(pkgbuild, metadata) == self.manifest.base {
            Ok(())
        } else {
            Err(format!(
                "{}: bundled recipe changed; rebase and validate the profile, then start a fresh plan",
                self.path.display()
            ))
        }
    }

    /// Modify a private copy already staged by the caller.
    pub(crate) fn stage_in_place(
        &self,
        stage: &Path,
        require_validated: bool,
    ) -> Result<(), String> {
        let absolute = std::path::absolute(stage).map_err(|error| path_error(stage, error))?;
        if fs::canonicalize(stage).map_err(|error| path_error(stage, error))? != absolute {
            return Err(path_error(
                stage,
                "profile staging path must not traverse symlinks",
            ));
        }
        let pkgbuild = read_file(&stage.join(SCRIPT), false)?;
        let original_metadata = read_file(&stage.join(METADATA), false)?;
        self.check_base(&pkgbuild, &original_metadata)?;
        let metadata = if require_validated {
            let metadata = self.validated_srcinfo()?;
            check_output_names(&original_metadata, metadata)?;
            Some(metadata)
        } else {
            None
        };
        if let Some(patch) = self.patch.as_ref() {
            let effective = patched_pkgbuild(&pkgbuild, patch)?;
            atomic_write(&stage.join(SCRIPT), &effective)?;
        }
        for asset in &self.assets {
            write_asset(stage, asset)?;
        }
        if let Some(metadata) = metadata {
            atomic_write(&stage.join(METADATA), metadata)?;
        }
        Ok(())
    }

    pub(crate) fn record_validation(
        &self,
        base: &Path,
        stage: &Path,
        srcinfo: &[u8],
    ) -> Result<String, String> {
        let previous = read_file(&base.join(METADATA), false)?;
        let pkgbuild = read_file(&base.join(SCRIPT), false)?;
        self.check_base(&pkgbuild, &previous)?;
        let expected = match &self.patch {
            Some(patch) => patched_pkgbuild(&pkgbuild, patch)?,
            None => pkgbuild,
        };
        if read_file(&stage.join(SCRIPT), false)? != expected {
            return Err(format!(
                "{}: staged PKGBUILD changed during validation",
                self.path.display()
            ));
        }
        check_output_names(&previous, srcinfo)?;
        let receipt = Receipt {
            inputs: self.inputs.clone(),
            metadata: digest(srcinfo),
        };
        let body = toml::to_string(&receipt).map_err(|error| error.to_string())?;
        atomic_write(&self.path.join(METADATA), srcinfo)?;
        atomic_write(&self.path.join(RECEIPT), body.as_bytes())?;
        Ok(self.digest_with(srcinfo))
    }

    fn digest_with(&self, metadata: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash_field(&mut hash, self.inputs.as_bytes());
        hash_field(&mut hash, metadata);
        format!("{:x}", hash.finalize())
    }
}

fn check_output_names(base: &[u8], effective: &[u8]) -> Result<(), String> {
    let outputs = |bytes: &[u8]| -> Result<_, String> {
        let info =
            gsa_recipe::parse_srcinfo_bytes(bytes, METADATA).map_err(|error| error.to_string())?;
        let base = info.pkgbase.ok_or("recipe has no pkgbase")?;
        Ok((
            base,
            info.pkgnames
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        ))
    };
    if outputs(base)? != outputs(effective)? {
        return Err(
            "custom recipe profiles must preserve pkgbase and all split output names".into(),
        );
    }
    Ok(())
}

pub(crate) fn valid_recipe_id(name: &str) -> bool {
    name.len() <= 255 && !matches!(name, "." | "..") && gsa_model::RecipeId::new(name).is_ok()
}

pub(crate) fn valid_profile_name(name: &str) -> bool {
    !matches!(name, "stock" | "default")
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !name.contains('+')
        && valid_recipe_id(name)
}

fn validate_recipe(name: &str) -> Result<(), String> {
    if valid_recipe_id(name) {
        Ok(())
    } else {
        Err(format!("invalid recipe ID {name:?}"))
    }
}

fn validate_profile(name: &str) -> Result<(), String> {
    if valid_profile_name(name) {
        Ok(())
    } else {
        Err(format!("invalid custom recipe profile name {name:?}"))
    }
}

fn base_fingerprint(pkgbuild: &[u8], metadata: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash_field(&mut hash, pkgbuild);
    hash_field(&mut hash, metadata);
    format!("{:x}", hash.finalize())
}

fn hash_field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, b'a'..=b'f'))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn path_error(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

fn utf8<'a>(bytes: &'a [u8], label: &str) -> Result<&'a str, String> {
    std::str::from_utf8(bytes).map_err(|error| format!("{label}: {error}"))
}

fn profile_uid() -> u32 {
    gsa_model::privilege::build_user()
        .filter(|_| gsa_model::privilege::effective_uid() == 0)
        .map_or_else(gsa_model::privilege::effective_uid, |user| user.uid)
}

// Each trusted directory component is pinned before opening a child. A user
// moving inputs during a privileged run cannot redirect reads through a symlink.
fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn optional_directory(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(path_error(path, error)),
    };
    let metadata = file.metadata().map_err(|error| path_error(path, error))?;
    if metadata.uid() != profile_uid() {
        return Err(path_error(
            path,
            "profile directory must belong to the build user",
        ));
    }
    Ok(Some(file))
}

fn directory(path: &Path) -> Result<File, String> {
    optional_directory(path)?.ok_or_else(|| path_error(path, "profile directory does not exist"))
}

fn file_data(path: &Path, profile: bool) -> Result<Option<(Vec<u8>, u32)>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_PATH)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(path_error(path, error)),
    };
    let meta = file.metadata().map_err(|error| path_error(path, error))?;
    if !meta.is_file() || (profile && meta.uid() != profile_uid()) {
        return Err(path_error(
            path,
            "expected a regular file owned by the build user",
        ));
    }
    let mut data = Vec::new();
    File::open(fd_path(&file))
        .map_err(|error| path_error(path, error))?
        .take(FILE_LIMIT + 1)
        .read_to_end(&mut data)
        .map_err(|error| path_error(path, error))?;
    if data.len() as u64 > FILE_LIMIT {
        return Err(path_error(path, "file exceeds profile input size limit"));
    }
    Ok(Some((data, meta.mode() & 0o755)))
}

fn read_file(path: &Path, profile: bool) -> Result<Vec<u8>, String> {
    optional_file(path, profile)?.ok_or_else(|| path_error(path, "required file is absent"))
}

fn optional_file(path: &Path, profile: bool) -> Result<Option<Vec<u8>>, String> {
    Ok(file_data(path, profile)?.map(|(bytes, _)| bytes))
}

fn sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, String> {
    let mut entries = fs::read_dir(dir)
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
        .map_err(|error| path_error(dir, error))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn subdirectories(dir: &File) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in sorted_entries(&fd_path(dir))? {
        if entry
            .file_type()
            .map_err(|error| path_error(&entry.path(), error))?
            .is_dir()
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn read_assets(
    dir: &File,
    parent: &Path,
    assets: &mut Vec<Asset>,
    size: &mut usize,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("custom recipe files are nested too deeply".into());
    }
    for entry in sorted_entries(&fd_path(dir))? {
        let name = entry.file_name();
        if name.as_encoded_bytes().contains(&b'\n')
            || matches!(name.to_str(), Some(".git" | SCRIPT | METADATA | "gsa.toml"))
            || (depth == 0 && build_output(&name))
        {
            return Err(path_error(
                &parent.join(&name),
                "reserved custom recipe asset path",
            ));
        }
        let relative = parent.join(name);
        if entry
            .file_type()
            .map_err(|error| path_error(&relative, error))?
            .is_dir()
        {
            let child = directory(&entry.path())?;
            read_assets(&child, &relative, assets, size, depth + 1)?;
        } else {
            let (bytes, mode) = file_data(&entry.path(), true)?.ok_or_else(|| {
                path_error(&relative, "asset disappeared while reading the profile")
            })?;
            *size += bytes.len();
            if *size > PROFILE_LIMIT || assets.len() >= MAX_ASSETS {
                return Err("custom recipe files exceed profile input size or count limit".into());
            }
            assets.push(Asset {
                path: relative,
                bytes,
                mode,
            });
        }
    }
    Ok(())
}

fn build_output(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    matches!(bytes, b"src" | b"pkg" | b"build" | b".git")
        || bytes.windows(9).any(|window| window == b".pkg.tar.")
        || bytes.ends_with(b".pkg.tar")
}

fn write_asset(stage: &Path, asset: &Asset) -> Result<(), String> {
    let mut path = stage.to_path_buf();
    if let Some(parent) = asset.path.parent() {
        for component in parent.components() {
            path.push(component.as_os_str());
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(path_error(&path, "profile asset collides with base recipe")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&path).map_err(|error| path_error(&path, error))?;
                }
                Err(error) => return Err(path_error(&path, error)),
            }
        }
    }
    let path = stage.join(&asset.path);
    match fs::symlink_metadata(&path) {
        Ok(_) => return Err(path_error(&path, "profile asset collides with base recipe")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(path_error(&path, error)),
    }
    write_new(&path, &asset.bytes, asset.mode)
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|error| path_error(path, error))?;
    let result = file
        .set_permissions(fs::Permissions::from_mode(mode))
        .and_then(|()| file.write_all(bytes))
        .map_err(|error| path_error(path, error));
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "gsa-tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    write_new(&tmp, bytes, 0o644)?;
    let result = fs::rename(&tmp, path).map_err(|error| path_error(path, error));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn patched_pkgbuild(pkgbuild: &[u8], patch: &[u8]) -> Result<Vec<u8>, String> {
    // Keep Git away from the staged recipe tree and any repository
    // configuration or files it might contain.
    let mut pattern = b"/tmp/gsa-pkgbuild-patch-XXXXXX\0".to_vec();
    // mkdtemp creates a private directory and mutates the six trailing Xs
    // in this writable, NUL-terminated C string.
    if unsafe { libc::mkdtemp(pattern.as_mut_ptr().cast()) }.is_null() {
        return Err(format!(
            "{PATCH}: cannot create private patch workspace: {}",
            io::Error::last_os_error()
        ));
    }
    pattern.pop();
    use std::os::unix::ffi::OsStringExt;
    let temp = PathBuf::from(std::ffi::OsString::from_vec(pattern));
    let script = temp.join(SCRIPT);
    let result = write_new(&script, pkgbuild, 0o600)
        .and_then(|()| apply_patch(&temp, patch))
        .and_then(|()| read_file(&script, false));
    let cleanup = fs::remove_dir_all(&temp).map_err(|error| path_error(&temp, error));
    let effective = result?;
    cleanup?;
    Ok(effective)
}

fn apply_patch(stage: &Path, patch: &[u8]) -> Result<(), String> {
    let body = utf8(patch, PATCH)?;
    let mut lines = body.lines();
    if let Some(first) = lines.next() {
        let old = if first == "diff --git a/PKGBUILD b/PKGBUILD" {
            lines.by_ref().find(|line| !line.starts_with("index "))
        } else {
            Some(first)
        };
        if old.is_some_and(|line| {
            matches!(
                line.split('\t').next(),
                Some("--- a/PKGBUILD" | "--- PKGBUILD")
            )
        }) && lines.next().is_some_and(|line| {
            matches!(
                line.split('\t').next(),
                Some("+++ b/PKGBUILD" | "+++ PKGBUILD")
            )
        }) && lines.next().is_some_and(|line| line.starts_with("@@ "))
        {
            // Inspect the entire patch before applying it, including any
            // additional diffs. Only the checked recipe file may be touched.
            let strip = if old.is_some_and(|line| line.starts_with("--- a/")) {
                "-p1"
            } else {
                "-p0"
            };
            let stat = git_apply(stage, patch, &[strip, "--numstat", "-z"])?;
            let mut fields = stat.splitn(3, |byte| *byte == b'\t');
            let added = fields.next().unwrap_or_default();
            let removed = fields.next().unwrap_or_default();
            if !added.is_empty()
                && !removed.is_empty()
                && added.iter().all(u8::is_ascii_digit)
                && removed.iter().all(u8::is_ascii_digit)
                && fields.next() == Some(b"PKGBUILD\0")
            {
                git_apply(stage, patch, &[strip])?;
                return Ok(());
            }
        }
    }
    Err(format!(
        "{PATCH}: expected exactly one unified diff for PKGBUILD"
    ))
}

fn git_apply(stage: &Path, patch: &[u8], args: &[&str]) -> Result<Vec<u8>, String> {
    let mut process = Command::new("/usr/bin/git");
    process
        .current_dir(stage)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CEILING_DIRECTORIES", stage.parent().unwrap_or(stage))
        .args(["apply", "--whitespace=nowarn"])
        .args(args)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = process.spawn().map_err(|error| path_error(stage, error))?;
    let result = child.stdin.take().expect("stdin is piped").write_all(patch);
    let output = child
        .wait_with_output()
        .map_err(|error| path_error(stage, error))?;
    if !output.status.success() {
        return Err(format!(
            "{PATCH}: {}; update the profile and start a fresh plan",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    result.map_err(|error| path_error(stage, error))?;
    Ok(output.stdout)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn stage(profile: &Profile, base: &Path, stage: &Path, validated: bool) -> Result<(), String> {
        fs::create_dir(stage).unwrap();
        for entry in fs::read_dir(base).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), stage.join(entry.file_name())).unwrap();
        }
        profile.stage_in_place(stage, validated)
    }

    const ORIGINAL: &str = "pkgbase=example\npkgver=1\n";
    const INFO: &str = "pkgbase = example\npkgver = 1\npkgrel = 1\n\tpkgname = example\n";

    fn fixture(name: &str) -> (PathBuf, Store, PathBuf) {
        let root = std::env::temp_dir().join(format!("gsa-profile-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let store = Store::new(root.join("profiles"));
        let base = root.join("base");
        fs::create_dir(&base).unwrap();
        fs::write(base.join("PKGBUILD"), ORIGINAL).unwrap();
        fs::write(base.join(".SRCINFO"), INFO).unwrap();
        (root, store, base)
    }

    #[test]
    fn stage_needs_validation_and_refuses_changed_inputs() {
        let (root, store, base) = fixture("validation");
        store.init("example", "tuned", &base).unwrap();
        let profile_path = root.join("profiles/example/tuned");
        fs::write(profile_path.join("PKGBUILD.patch"), concat!(
            "--- a/PKGBUILD\n+++ b/PKGBUILD\n@@ -1,2 +1,2 @@\n pkgbase=example\n-pkgver=1\n+pkgver=2\n"
        )).unwrap();
        let profile = store.load("example", "tuned").unwrap();
        assert!(profile.validated_srcinfo().is_err());
        let staged = root.join("validate");
        stage(&profile, &base, &staged, false).unwrap();
        assert_eq!(
            fs::read_to_string(staged.join("PKGBUILD")).unwrap(),
            ORIGINAL.replace("=1", "=2")
        );
        let changed = INFO.replace("= 1", "= 2");
        profile
            .record_validation(&base, &staged, changed.as_bytes())
            .unwrap();
        let profile = store.load("example", "tuned").unwrap();
        stage(&profile, &base, &root.join("run"), true).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("run/.SRCINFO")).unwrap(),
            changed
        );
        assert_eq!(fs::read_to_string(base.join("PKGBUILD")).unwrap(), ORIGINAL);
        fs::write(
            profile_path.join("files/local.patch"),
            "edited after validation",
        )
        .unwrap();
        assert!(store
            .load("example", "tuned")
            .unwrap()
            .validated_srcinfo()
            .is_err());
        fs::write(base.join("PKGBUILD"), "new base").unwrap();
        assert!(stage(&profile, &base, &root.join("obsolete"), true)
            .unwrap_err()
            .contains("fresh plan"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn patch_cannot_change_other_files_and_assets_cannot_replace_base_files() {
        let (root, store, base) = fixture("boundaries");
        store.init("example", "tuned", &base).unwrap();
        let path = root.join("profiles/example/tuned");
        fs::write(
            path.join("PKGBUILD.patch"),
            "--- a/.SRCINFO\n+++ b/.SRCINFO\n@@ -1 +1 @@\n-a\n+b\n",
        )
        .unwrap();
        let profile = store.load("example", "tuned").unwrap();
        let alias = root.join("alias");
        symlink(&base, &alias).unwrap();
        assert!(profile
            .stage_in_place(&alias, false)
            .unwrap_err()
            .contains("symlinks"));
        assert!(stage(&profile, &base, &root.join("patch"), false).is_err());
        fs::remove_file(path.join("PKGBUILD.patch")).unwrap();
        fs::write(base.join("existing"), "base").unwrap();
        fs::write(path.join("files/existing"), "asset").unwrap();
        let profile = store.load("example", "tuned").unwrap();
        assert!(stage(&profile, &base, &root.join("asset"), false)
            .unwrap_err()
            .contains("collides"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rebase_requires_a_new_validation() {
        let (root, store, base) = fixture("rebase");
        store.init("example", "tuned", &base).unwrap();
        let profile = store.load("example", "tuned").unwrap();
        let staged = root.join("before");
        stage(&profile, &base, &staged, false).unwrap();
        profile
            .record_validation(&base, &staged, INFO.as_bytes())
            .unwrap();
        store.set_default("example", Some("tuned")).unwrap();
        assert_eq!(store.default("example").unwrap().as_deref(), Some("tuned"));
        assert_eq!(
            store.list(Some("example")).unwrap(),
            [("example".into(), "tuned".into())]
        );

        let new = format!("{ORIGINAL}# catalog update\n");
        fs::write(base.join("PKGBUILD"), &new).unwrap();
        store.rebase("example", "tuned", &base).unwrap();
        let profile = store.load("example", "tuned").unwrap();
        assert!(profile.validated_srcinfo().is_err());
        let staged = root.join("after");
        stage(&profile, &base, &staged, false).unwrap();
        assert_eq!(fs::read_to_string(staged.join("PKGBUILD")).unwrap(), new);
        fs::remove_dir_all(root).unwrap();
    }
}
