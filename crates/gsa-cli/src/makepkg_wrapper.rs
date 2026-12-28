//! Local makepkg builds use native configuration and transaction handling.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use gsa_model::RecipeId;
use gsa_recipe::toolchain::{infer, Inference};
use gsa_sched::budget::{host_facts, Baselines, Budget, Override};
use gsa_sched::resources::{self, Estimate, History, Key};
use gsa_sched::supervisor::SupEvent;

const WORKERS: &str = "--internal-makepkg-workers";
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn receive_signal(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

pub fn dispatch(args: &[OsString]) -> Option<i32> {
    let action = args.first()?;
    if action == WORKERS {
        let [_, file, driver, make, ninja] = args else {
            return Some(2);
        };
        let jobs = workers(Path::new(file), driver);
        let (Some(make), Some(ninja)) = (make.to_str(), ninja.to_str()) else {
            return Some(2);
        };
        println!("{jobs}");
        for flags in [make, ninja] {
            let flags = gsa_build::makepkg::strip_job_flags(flags);
            if flags.is_empty() {
                println!("-j{jobs}");
            } else {
                println!("{flags} -j{jobs}");
            }
        }
        return Some(0);
    }
    if action != crate::MAKEPKG_WRAPPER_ACTION {
        return None;
    }
    // Refuse before touching the recipe, configuration or terminal.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("error: run gsa -Bm as a regular user, without sudo");
        return Some(10);
    }
    Some(run(&args[1..]).unwrap_or_else(|error| {
        eprintln!("error: makepkg: {error}");
        1
    }))
}

fn workers(file: &Path, driver: &OsStr) -> u32 {
    let Ok(recipe) = fs::read_to_string(file) else {
        return 1;
    };
    let scan = gsa_recipe::scan_pkgbuild(&recipe);
    let id = match scan
        .vars
        .get("pkgbase")
        .or_else(|| scan.vars.get("pkgname"))
    {
        Some(gsa_recipe::ScanValue::Scalar(name)) => Some(name.as_str()),
        Some(gsa_recipe::ScanValue::Array(names)) => names.first().map(String::as_str),
        None => None,
    };
    let family = match driver
        .to_str()
        .and_then(|value| value.split_whitespace().last())
    {
        Some(value) if value.contains("clang") => Some("clang"),
        Some(value) if value.contains("gcc") => Some("gcc"),
        _ => match infer(&recipe) {
            Inference::One(family, _) => Some(family.as_str()),
            _ => None,
        },
    };
    let budget = host_facts().and_then(|facts| {
        Budget::resolve(
            gsa_model::DEFAULT_INTENSITY,
            Override::Value(1),
            Override::Auto,
            Baselines::default(),
            facts,
            1,
        )
    });
    let Some(capacity) = budget.ok().and_then(|budget| budget.resources) else {
        return 1;
    };
    let estimate = id
        .zip(family)
        .and_then(|(id, family)| {
            if !History::enabled() {
                return None;
            }
            let user = std::env::current_exe()
                .ok()
                .and_then(|exe| History::user(&exe).ok())
                .unwrap_or_default();
            user.preferred(
                &History::system().unwrap_or_default(),
                &Key::new(id, family),
            )
        })
        .unwrap_or(Estimate {
            bytes: capacity.normal_bytes,
            max_workers: capacity.cpu,
        });
    resources::allocate(capacity.cpu, capacity.memory, true, &[(0, estimate)])[0].1
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let template = std::path::absolute(std::env::temp_dir())?.join("gsa-makepkg.XXXXXXXX");
        let mut bytes =
            std::ffi::CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        bytes.pop();
        Ok(Self(OsString::from_vec(bytes).into()))
    }

    fn library(&self, native: &Path) -> io::Result<PathBuf> {
        let overlay = self.0.join("lib");
        let buildenv = overlay.join("buildenv");
        fs::create_dir(&overlay)?;
        fs::create_dir(&buildenv)?;
        for entry in fs::read_dir(native)? {
            let entry = entry?;
            if entry.file_name() != "buildenv" {
                symlink(entry.path(), overlay.join(entry.file_name()))?;
            }
        }
        for entry in fs::read_dir(native.join("buildenv"))? {
            let entry = entry?;
            symlink(entry.path(), buildenv.join(entry.file_name()))?;
        }
        fs::write(
            buildenv.join("zz-gsa-local.sh"),
            include_str!("makepkg_hook.sh"),
        )?;
        Ok(overlay)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[OsString]) -> io::Result<i32> {
    let mut command = Command::new("makepkg");
    command.args(args);
    let native = std::env::var_os("MAKEPKG_LIBRARY")
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from("/usr/share/makepkg"), PathBuf::from);

    // A nonstandard or unavailable hook layout still gets native makepkg.
    let Ok(scratch) = Scratch::new() else {
        return Err(command.exec());
    };
    let Ok(library) = native
        .canonicalize()
        .and_then(|native| scratch.library(&native))
    else {
        drop(scratch);
        return Err(command.exec());
    };
    let dashboard = crate::dashboard::tty_enabled() && io::stderr().is_terminal();
    command
        .env("MAKEPKG_LIBRARY", library)
        .env("_GSA_BM_DIR", &scratch.0)
        .env("_GSA_BM_EXE", std::env::current_exe()?)
        .env("_GSA_BM_PID", std::process::id().to_string())
        .env("_GSA_BM_DASHBOARD", if dashboard { "yes" } else { "no" });

    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        // A caught disposition is reset by exec in the makepkg child.
        unsafe { libc::signal(signal, receive_signal as *const () as libc::sighandler_t) };
    }
    let mut child = command.spawn()?;
    let mut out = io::stdout().lock();
    let mut phase = None;
    let mut pending = ["build", "check"].to_vec();
    let mut last_tick = Instant::now();
    loop {
        let signal = SIGNAL.swap(0, Ordering::Relaxed);
        if signal != 0 {
            gsa_sched::signals::send_signal(child.id() as i32, signal);
        }
        if dashboard
            && phase.is_none()
            && let Some(index) = pending
                .iter()
                .position(|name| scratch.0.join(format!("{name}.log")).exists())
        {
            phase = Some(Phase::start(&scratch.0, pending.remove(index), &mut out));
        }
        if let Some(active) = phase.as_mut() {
            if active.done.exists() {
                active.view.yield_terminal(&mut out);
                fs::remove_file(&active.done)?;
                phase = None;
            } else if last_tick.elapsed() >= Duration::from_millis(180) {
                active.view.handle(&SupEvent::Tick, "", &mut out);
                out.flush()?;
                last_tick = Instant::now();
            }
        }
        if let Some(status) = child.try_wait()? {
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            if let Some(mut active) = phase {
                active.view.yield_terminal(&mut out);
                if let Ok(mut log) = fs::File::open(active.log) {
                    io::copy(&mut log, &mut out)?;
                }
            }
            out.flush()?;
            return Ok(code);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Phase {
    view: crate::dashboard::View,
    done: PathBuf,
    log: PathBuf,
}

impl Phase {
    fn start(root: &Path, phase: &str, out: &mut dyn Write) -> Self {
        use crate::style::{self, ColorChoice};

        style::init(if root.join("no-color").exists() {
            ColorChoice::Never
        } else {
            ColorChoice::Auto
        });
        let id = fs::read_to_string(root.join(format!("{phase}.name")))
            .ok()
            .and_then(|name| RecipeId::new(name.trim()).ok())
            .unwrap_or_else(|| RecipeId::new("makepkg").unwrap());
        let log = root.join(format!("{phase}.log"));
        let mut view = crate::dashboard::View::local_makepkg(id, log.clone());
        view.handle(
            &SupEvent::Started {
                index: 0,
                jobs: 0,
                core: false,
            },
            phase,
            out,
        );
        Self {
            view,
            done: root.join(format!("{phase}.done")),
            log,
        }
    }
}
