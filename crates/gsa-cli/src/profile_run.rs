//! Resolve custom profiles once for planning, staging and continuation.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use gsa_model::TopologyRecord;
use gsa_recipe::{RecipeDb, Srcinfo};

use crate::args::Invocation;
use crate::custom_profile::Settings;
use crate::output::{line, Line};
use crate::select::Selection;

struct Chosen {
    name: String,
    digest: String,
    settings: Settings,
    srcinfo: String,
    protected: ProtectedInputs,
}

#[derive(Default)]
pub(crate) struct Profiles {
    choices: BTreeMap<String, Result<Chosen, String>>,
}

impl Profiles {
    pub(crate) fn load(inv: &Invocation, records: &[TopologyRecord]) -> Result<Self, String> {
        if inv.standalone_root.is_some() {
            if !inv.recipe_profiles.is_empty() || !inv.recipe_profile_pins.is_empty() {
                return Err(
                    "custom recipe profiles require a catalog or workspace recipe ID".into(),
                );
            }
            return Ok(Self::default());
        }
        for id in inv.recipe_profiles.keys() {
            if !records.iter().any(|record| record.id.as_str() == id) {
                return Err(format!(
                    "custom recipe {id}: unknown catalog or workspace recipe ID"
                ));
            }
        }
        let store = crate::custom_recipe::store()?;
        if inv.recipe_profiles.is_empty()
            && inv.recipe_profile_pins.is_empty()
            && !store.exists()?
        {
            return Ok(Self::default());
        }
        let mut choices = BTreeMap::new();
        for record in records {
            let id = record.id.as_str();
            let name = match inv.recipe_profiles.get(id) {
                Some(profile) if profile == "stock" => continue,
                Some(profile) => Ok(Some(profile.clone())),
                None => store.default(id),
            };
            let choice = name.and_then(|name| {
                let Some(name) = name else { return Ok(None) };
                let profile = store.load(id, &name)?;
                let srcinfo = std::str::from_utf8(profile.validated_srcinfo()?)
                    .map_err(|error| {
                        format!("custom recipe {id}/{name}: invalid .SRCINFO: {error}")
                    })?
                    .to_owned();
                Ok(Some(Chosen {
                    name,
                    digest: profile.digest(),
                    settings: profile.settings().clone(),
                    srcinfo,
                    protected: ProtectedInputs::default(),
                }))
            });
            match choice {
                Ok(Some(profile)) => {
                    choices.insert(id.to_owned(), Ok(profile));
                }
                Err(error) => {
                    choices.insert(id.to_owned(), Err(error));
                }
                Ok(None) => {}
            }
        }
        Ok(Self { choices })
    }

    pub(crate) fn has_overlays(&self) -> bool {
        self.choices.values().any(Result::is_ok)
    }

    pub(crate) fn overlay_db(&mut self, mut db: RecipeDb) -> RecipeDb {
        for (id, choice) in &mut self.choices {
            let Ok(profile) = choice else { continue };
            let meta = db.get(id).expect("profile ID is a topology record");
            let result = db.override_srcinfo(&meta.id, &profile.srcinfo, profile.settings.checks);
            if let Err(error) = result {
                *choice = Err(format!("custom recipe {id}: {error}"));
                continue;
            }
            let after = db
                .get(id)
                .expect("overridden recipe remains in the database");
            profile.protected = ProtectedInputs::between(
                meta.srcinfo
                    .as_ref()
                    .expect("override requires base metadata"),
                after.srcinfo.as_ref().expect("override supplied metadata"),
            );
        }
        db
    }

    /// Freeze the exact selected inputs. Only selected recipes can fail or
    /// contribute pins, so an unused, unfinished profile cannot block a build.
    pub(crate) fn select(
        &self,
        inv: &mut Invocation,
        selection: &Selection,
        err: &mut dyn Write,
    ) -> Result<BTreeMap<String, (String, String)>, String> {
        let mut selected = BTreeMap::new();
        let mut pins = BTreeMap::new();
        for (_, id) in &selection.listed {
            let id = id.as_str();
            let profile = self.choice(id)?;
            if let Some(profile) = profile {
                selected.insert(
                    id.to_owned(),
                    (profile.name.clone(), profile.digest.clone()),
                );
            }
            let actual = profile.map_or("stock", |profile| profile.digest.as_str());
            if let Some(expected) = inv.recipe_profile_pins.get(id) {
                Self::check_pin(id, expected, actual)?;
            } else if !inv.recipe_profile_pins.is_empty() {
                return Err(format!(
                    "custom recipe {id}: replay selected a recipe without a saved profile pin; start a fresh plan"
                ));
            }
            pins.insert(id.to_owned(), actual.to_owned());
        }
        if inv.standalone_root.is_none() {
            inv.recipe_profile_pins = pins;
        }
        for (id, (name, digest)) in &selected {
            let profile = self.choices[id]
                .as_ref()
                .expect("selected profiles validated above");
            let _ = writeln!(
                err,
                "{}",
                line(
                    Line::Note,
                    format!(
                        "{id}: custom recipe profile {name} ({digest}){}",
                        settings_summary(&profile.settings)
                    )
                )
            );
        }
        Ok(selected)
    }

    pub(crate) fn check_replay(&self, inv: &Invocation) -> Result<(), String> {
        for (id, expected) in &inv.recipe_profile_pins {
            let actual = self
                .choice(id)?
                .map_or("stock", |profile| profile.digest.as_str());
            Self::check_pin(id, expected, actual)?;
        }
        Ok(())
    }

    fn check_pin(id: &str, expected: &str, actual: &str) -> Result<(), String> {
        if expected == actual {
            Ok(())
        } else {
            Err(format!(
                "custom recipe {id}: replay input changed ({expected} → {actual}); start a fresh plan"
            ))
        }
    }

    fn choice(&self, id: &str) -> Result<Option<&Chosen>, String> {
        match self.choices.get(id) {
            Some(Ok(profile)) => Ok(Some(profile)),
            Some(Err(error)) if error.contains("fresh plan") => Err(error.clone()),
            Some(Err(error)) => Err(format!(
                "{error}; validate the profile and start a fresh plan"
            )),
            None => Ok(None),
        }
    }

    pub(crate) fn checks(&self, id: &str) -> Option<bool> {
        self.choices.get(id)?.as_ref().ok()?.settings.checks
    }

    pub(crate) fn protected(
        &self,
        selected: &BTreeMap<String, (String, String)>,
    ) -> BTreeMap<String, ProtectedInputs> {
        selected
            .keys()
            .filter_map(|id| {
                let profile = self.choices.get(id)?.as_ref().ok()?;
                Some((id.clone(), profile.protected.clone()))
            })
            .collect()
    }
}

fn settings_summary(settings: &Settings) -> String {
    let mut fields = Vec::new();
    if let Some(value) = &settings.toolchain {
        fields.push(format!("toolchain={value}"));
    }
    if let Some(value) = &settings.extra_cflags {
        fields.push(format!("extra_cflags={value:?}"));
    }
    if let Some(value) = &settings.extra_ldflags {
        fields.push(format!("extra_ldflags={value:?}"));
    }
    if let Some(value) = settings.checks {
        fields.push(format!("checks={value}"));
    }
    if let Some(value) = settings.debug {
        fields.push(format!("debug={value}"));
    }
    if let Some(value) = settings.jobs {
        fields.push(format!("jobs ceiling={value}"));
    }
    if fields.is_empty() {
        String::new()
    } else {
        format!(" [{}]", fields.join(", "))
    }
}

#[derive(Clone, Default)]
pub(crate) struct ProtectedInputs(Vec<(String, usize, Option<String>)>);

impl ProtectedInputs {
    fn between(base: &Srcinfo, custom: &Srcinfo) -> Self {
        let before = prepared_fields(base);
        let after = prepared_fields(custom);
        let mut protected = Vec::new();
        for key in before
            .keys()
            .chain(after.keys())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let old = before.get(key).map_or(&[][..], Vec::as_slice);
            let new = after.get(key).map_or(&[][..], Vec::as_slice);
            for index in 0..old.len().max(new.len()) {
                if old.get(index) != new.get(index) {
                    protected.push((
                        key.to_string(),
                        index,
                        new.get(index).map(|value| (*value).to_owned()),
                    ));
                }
            }
        }
        Self(protected)
    }

    pub(crate) fn check(&self, path: &Path) -> Result<(), String> {
        if self.0.is_empty() {
            return Ok(());
        }
        let (bytes, _) = crate::catalog::read_regular(path, 16 * 1024 * 1024)
            .ok_or_else(|| format!("{}: cannot read prepared .SRCINFO", path.display()))?;
        let info = gsa_recipe::parse_srcinfo_bytes(&bytes, &path.display().to_string())
            .map_err(|error| error.to_string())?;
        self.check_info(&info)
    }

    fn check_info(&self, info: &Srcinfo) -> Result<(), String> {
        let fields = prepared_fields(info);
        for (key, index, expected) in &self.0 {
            let actual = fields
                .get(key.as_str())
                .and_then(|items| items.get(*index))
                .copied();
            if actual != expected.as_deref() {
                return Err(format!(
                    "recipe preparation would overwrite custom {key} entry {}",
                    index + 1
                ));
            }
        }
        Ok(())
    }
}

fn prepared_fields(info: &Srcinfo) -> BTreeMap<&str, Vec<&str>> {
    let mut fields = BTreeMap::from([
        ("pkgver", info.pkgver.as_deref().into_iter().collect()),
        ("pkgrel", info.pkgrel.as_deref().into_iter().collect()),
        ("epoch", info.epoch.as_deref().into_iter().collect()),
        ("source", info.source.iter().map(String::as_str).collect()),
    ]);
    for (name, values) in &info.other {
        let key = name.split_once('_').map_or(name.as_str(), |(base, _)| base);
        if key == "source"
            || matches!(
                key,
                "md5sums"
                    | "sha1sums"
                    | "sha224sums"
                    | "sha256sums"
                    | "sha384sums"
                    | "sha512sums"
                    | "b2sums"
                    | "cksums"
            )
        {
            fields.insert(name, values.iter().map(String::as_str).collect());
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(sources: &[&str], checksums: &[&str]) -> Srcinfo {
        let mut metadata = "pkgbase = example\npkgver = 1\npkgrel = 1\n".to_owned();
        for value in sources {
            metadata.push_str(&format!("source = {value}\n"));
        }
        for value in checksums {
            metadata.push_str(&format!("sha256sums = {value}\n"));
        }
        metadata.push_str("pkgname = example\n");
        gsa_recipe::parse_srcinfo(&metadata, "fixture").unwrap()
    }

    #[test]
    fn preparation_preserves_local_source_and_checksum_entries() {
        let base = info(&["upstream-v1"], &["upstream-v1-digest"]);
        let customized = info(
            &["upstream-v1", "local.patch"],
            &["upstream-v1-digest", "local-digest"],
        );
        let guard = ProtectedInputs::between(&base, &customized);
        let refreshed = info(
            &["upstream-v2", "local.patch"],
            &["upstream-v2-digest", "local-digest"],
        );
        assert_eq!(guard.check_info(&refreshed), Ok(()));
        let overwritten = info(
            &["upstream-v2", "local.patch"],
            &["upstream-v2-digest", "wrong-digest"],
        );
        assert_eq!(
            guard.check_info(&overwritten),
            Err("recipe preparation would overwrite custom sha256sums entry 2".into())
        );
    }

    #[test]
    fn replay_names_a_switched_default() {
        let message = Profiles::check_pin("example", "recorded-digest", "stock").unwrap_err();
        assert!(message.contains("recorded-digest → stock"));
        assert!(message.contains("start a fresh plan"));
    }
}
