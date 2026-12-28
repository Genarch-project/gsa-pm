//! Build-user management of named custom recipe profiles.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::args::{CustomRecipeCommand, Invocation};
use crate::custom_profile::{self, Store};
use crate::exit::Exit;

pub(crate) fn store() -> Result<Store, String> {
    let home = gsa_model::config::build_user_home()?;
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    Ok(Store::new(custom_profile::root(&home, data.as_deref())))
}

pub(crate) fn build_policy(
    profile: &custom_profile::Profile,
) -> Result<gsa_model::custom_build::Policy, String> {
    let settings = profile.settings();
    Ok(gsa_model::custom_build::Policy {
        digest: profile.digest(),
        toolchain: settings
            .toolchain
            .as_deref()
            .map(gsa_model::toolchain::Toolchain::parse)
            .transpose()?,
        extra_cflags: settings.extra_cflags.clone(),
        extra_ldflags: settings.extra_ldflags.clone(),
        checks: settings.checks,
        debug: settings.debug,
        jobs: settings.jobs,
    })
}

pub(crate) fn run(inv: &Invocation, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if gsa_model::privilege::effective_uid() == 0 {
        return Exit::refuse_note("custom recipe management must run without sudo").render(err);
    }
    crate::exit::render(manage(inv, out, err).map_err(Exit::refuse_note), err)
}

fn manage(inv: &Invocation, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let store = store()?;
    let action = inv.custom_recipe.as_ref().expect("custom recipe action");
    let (recipe, name) = match action {
        CustomRecipeCommand::List(recipe) => {
            for (id, name) in store.list(recipe.as_deref())? {
                let is_default = store.default(&id)?.as_deref() == Some(&name);
                let kind = if is_default { "default" } else { "local" };
                writeln!(out, "{id} {name} {kind}").map_err(|error| error.to_string())?;
            }
            return Ok(0);
        }
        CustomRecipeCommand::Default { recipe, profile } => {
            store.set_default(recipe, (profile != "stock").then_some(profile.as_str()))?;
            writeln!(out, "{recipe} {profile} default").map_err(|error| error.to_string())?;
            return Ok(0);
        }
        CustomRecipeCommand::Init { recipe, profile }
        | CustomRecipeCommand::Validate { recipe, profile }
        | CustomRecipeCommand::Rebase { recipe, profile } => (recipe, profile),
    };
    let url = crate::catalog::manifest_url()?;
    let catalog = url
        .as_deref()
        .map(|url| crate::catalog::resolve_for_build(url, err))
        .transpose()?;
    let local = if catalog.is_none() {
        Some(crate::resolve_root().map_err(|failure| failure.message())?)
    } else {
        None
    };
    let project = match (&catalog, &local) {
        (Some(catalog), _) => catalog.project(std::path::Path::new(""))?,
        (_, Some(root)) => gsa_topo::load_project(root).map_err(|error| error.to_string())?,
        _ => unreachable!(),
    };
    let record = project
        .topology
        .records
        .iter()
        .find(|record| record.id.as_str() == recipe)
        .ok_or_else(|| format!("unknown recipe {recipe}. Use its recipe ID"))?;
    let interactive = crate::prompt::interactive(inv.machine_requested());
    let staged = crate::catalog::stage(
        catalog.as_ref(),
        std::iter::once(recipe.clone()),
        &project.topology,
        &crate::external::ExternalPlan::default(),
        local.as_deref(),
        interactive,
        err,
    )?;
    let base = staged.path().join(&record.path);
    if matches!(action, CustomRecipeCommand::Init { .. }) {
        let path = store.init(recipe, name, &base)?;
        writeln!(out, "{}", path.display()).map_err(|error| error.to_string())?;
        return Ok(0);
    }

    if matches!(action, CustomRecipeCommand::Rebase { .. }) {
        store.rebase(recipe, name, &base)?;
        writeln!(out, "{recipe} {name} rebased; validate before building")
            .map_err(|error| error.to_string())?;
        return Ok(0);
    }

    let profile = store.load(recipe, name)?;
    let original = staged.path().join(".gsa-profile-validation-base");
    fs::create_dir(&original).map_err(|error| error.to_string())?;
    for name in ["PKGBUILD", ".SRCINFO"] {
        let input = base.join(name);
        let (bytes, _) = crate::catalog::read_regular(&input, 16 * 1024 * 1024)
            .ok_or_else(|| format!("cannot read validation base {}", input.display()))?;
        fs::write(original.join(name), bytes).map_err(|error| error.to_string())?;
    }
    profile.stage_in_place(&base, false)?;
    let policy = build_policy(&profile)?;
    gsa_model::custom_build::write_policy(
        staged.path(),
        std::path::Path::new(&record.path),
        &policy,
    )?;
    let compiler = match crate::prepare::resolve_toolchain(recipe, record.toolchain(), &base) {
        crate::prepare::CompilerFamily::Resolved(compiler) => compiler,
        unresolved => {
            return Err(unresolved
                .refusal()
                .expect("unresolved profile toolchain")
                .1
                .to_owned())
        }
    };
    let config = gsa_model::makepkg_conf::install_with_profile(&original, compiler, Some(&policy))?;
    // Metadata evaluation sources executable recipe material as the build user.
    // Validate is an explicit request to evaluate the selected local profile.
    let output = Command::new("makepkg")
        .arg("--printsrcinfo")
        .arg("--config")
        .arg(config)
        .env("PACKAGER", gsa_model::makepkg_conf::PACKAGER)
        .env("GIT_CONFIG_COUNT", "0")
        .current_dir(&base)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot run makepkg --printsrcinfo: {error}"))?;
    if !output.status.success() {
        return Err(format!("makepkg --printsrcinfo failed ({})", output.status));
    }
    let digest = profile.record_validation(&original, &base, &output.stdout)?;
    writeln!(out, "{recipe} {name} validated {digest}").map_err(|error| error.to_string())?;
    Ok(0)
}
