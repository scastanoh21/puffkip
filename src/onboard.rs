//! Local installation inventory and owner-specific migration plans.
//! No manager invocation or agent setup during discovery.
use crate::{
    distribution,
    ownership::{self, Inventory, Owner},
    schedule, service, shims,
};
use std::{
    env, io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, clap::ValueEnum, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Target {
    Release,
    #[value(alias = "brew")]
    Homebrew,
}

#[derive(clap::Args)]
pub struct Options {
    /// Preview a handoff. No package manager will be invoked.
    #[arg(long, value_enum)]
    to: Option<Target>,
    /// Retire unchanged Puffkip integrations before removing a non-release binary.
    #[arg(long, conflicts_with = "to")]
    detach: bool,
    /// Confirm only a requested detach.
    #[arg(long, requires = "detach", conflicts_with = "dry_run")]
    yes: bool,
    /// Read-only inventory and next steps (the default).
    #[arg(long)]
    dry_run: bool,
}

fn inventory(staging: bool) -> io::Result<Inventory> {
    let home = distribution::home()?;
    let link = home.join(".local/bin/puffkip");
    let exe = if staging && link.try_exists()? {
        link
    } else {
        env::current_exe()?
    };
    let mut path = env::var_os("PATH").unwrap_or_default();
    if let Some(prefix) = env::var_os("HOMEBREW_PREFIX")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        path = env::join_paths(
            env::split_paths(&path).chain([prefix.join("opt/puffkip/bin"), prefix.join("bin")]),
        )
        .map_err(io::Error::other)?;
    }
    ownership::inspect(&home, &exe, &path)
}

pub(crate) fn brew_link(exe: &Path) -> Option<PathBuf> {
    let real = exe.canonicalize().ok()?;
    let package = real.parent()?.parent()?.parent()?;
    let cellar = package.parent()?;
    if package.file_name()? != "puffkip" || cellar.file_name()? != "Cellar" {
        return None;
    }
    let link = cellar.parent()?.join("opt/puffkip/bin/puffkip");
    (link.canonicalize().ok()? == real).then_some(link)
}

fn check(i: &Inventory) -> io::Result<()> {
    if i.conflict {
        return Err(io::Error::other(
            "Competing or unverified installation. Run puffkip onboard and resolve the conflict first.",
        ));
    }
    Ok(())
}
const BREW: &str = "Homebrew owns this copy. Use brew upgrade puffkip or brew uninstall puffkip. Run puffkip onboard for migration steps.";
pub(crate) fn require_single() -> io::Result<()> {
    let i = inventory(false)?;
    check(&i)?;
    if !matches!(service::target_for(i.active.clone())?, "current" | "absent") {
        return Err(io::Error::other(
            "Service target differs. Check puffkip onboard before setup.",
        ));
    }
    if i.owner == Owner::Homebrew && (brew_link(&i.active).is_none() || schedule::installed()?) {
        return Err(io::Error::other(
            "Restore the Homebrew opt link and retire any release updater before setup. Run puffkip onboard.",
        ));
    }
    Ok(())
}
pub(crate) fn before_update() -> io::Result<()> {
    let i = inventory(false)?;
    if i.owner == Owner::Homebrew {
        return Err(io::Error::other(BREW));
    }
    check(&i)
}
pub(crate) fn require_release() -> io::Result<()> {
    let i = inventory(false)?;
    if i.owner == Owner::Homebrew {
        return Err(io::Error::other(BREW));
    }
    check(&i)?;
    if i.owner != Owner::Release {
        return Err(io::Error::other(
            "Use the verified release entry at ~/.local/bin/puffkip. Check puffkip onboard.",
        ));
    }
    Ok(())
}
pub(crate) fn before_install() -> io::Result<()> {
    let i = inventory(true)?;
    if i.brew.is_some() {
        return Err(io::Error::other(BREW));
    }
    check(&i)?;
    if i.release.is_none() && (schedule::installed()? || service::target_for(i.active)? != "absent")
    {
        return Err(io::Error::other(
            "Existing updater or service definition. Inspect puffkip onboard before installing.",
        ));
    }
    Ok(())
}

fn shim_status(home: &Path, active: &Path) -> (&'static str, usize) {
    let dir = home.join(".local/share/puffkip/shims");
    let mut n = 0;
    for tool in shims::MANAGED {
        let file = dir.join(tool);
        match file.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta)
                if meta.is_symlink() && file.canonicalize().as_deref().ok() == Some(active) =>
            {
                n += 1
            }
            _ => return ("foreign_or_stale", n),
        }
    }
    let status = if n == 0 {
        "absent"
    } else if n == shims::MANAGED.len() {
        "extended"
    } else if [shims::STANDARD, shims::STANDARD_LINKS]
        .iter()
        .any(|links| n == links.len() && links.iter().all(|t| dir.join(t).is_file()))
    {
        "standard"
    } else {
        "partial"
    };
    (status, n)
}

pub fn execute(options: Options, json: bool) -> io::Result<i32> {
    let i = inventory(false)?;
    let home = distribution::home()?;
    let target = i
        .release
        .clone()
        .or_else(|| brew_link(&i.active))
        .unwrap_or_else(|| i.active.clone());
    let service = service::target_for(target.clone()).unwrap_or("unverified");
    let updates = schedule::configured_mode().unwrap_or("unverified");
    let (shims, count) = shim_status(&home, &i.active);
    let conflict = i.conflict
        || matches!(service, "different" | "unverified")
        || updates == "unverified"
        || (i.owner != Owner::Release && updates != "off")
        || (i.owner == Owner::Homebrew && brew_link(&i.active).is_none());
    let owner = match i.owner {
        Owner::Release => "release",
        Owner::Homebrew => "homebrew",
        Owner::Standalone => "standalone",
    };
    let mut steps = Vec::new();
    if conflict {
        steps.push("Stop here. Choose one installation owner. Inspect competing paths, service and updater definitions. Never overwrite foreign files.");
    }
    if shims == "foreign_or_stale" {
        steps.push("Inspect puffkip shims list. Keep foreign links and resolve stale entries before enabling shims.");
    }
    let migrate = matches!(
        (i.owner, options.to),
        (Owner::Release, Some(Target::Homebrew)) | (Owner::Homebrew, Some(Target::Release))
    );
    if migrate || options.detach {
        steps.push(
            "Drain the queue and resolve outstanding jobs. Preserve the private state directory.",
        );
        if updates != "off" {
            steps.push("Use the original release CLI to run puffkip updates disable --yes.");
        }
        if service != "absent" {
            steps.push("Verify the service target. Use its owner to run puffkip service remove, then check again.");
        }
        steps.push("Stop any foreground daemon before changing ownership.");
        match i.owner {
            Owner::Release=>steps.push("Preview puffkip uninstall, then use puffkip uninstall --yes to remove only owned resources."),
            _=>steps.push("Review puffkip onboard --detach, then run puffkip onboard --detach --yes to remove owned integrations."),
        }
        if i.owner == Owner::Homebrew {
            steps.push(
                "Use brew uninstall puffkip when ready. Keep a verified archive for rollback.",
            );
        }
    }
    if !options.detach {
        match (i.owner,options.to){
            (Owner::Release,None|Some(Target::Release))=>steps.push("Owner commands are puffkip update --check, puffkip update, puffkip rollback and puffkip uninstall."),
            (Owner::Homebrew,None|Some(Target::Homebrew))=>steps.push("Use brew upgrade puffkip or brew uninstall puffkip. Leave Puffkip updates disabled."),
            (_,Some(Target::Homebrew))=>steps.push("Homebrew evaluation only. Review a generated local formula in an isolated prefix. No public formula is offered."),
            _=>steps.push("Review the release installer and use sh install.sh --from ARCHIVE. Put $HOME/.local/bin first on PATH."),
        }
        steps.push("Recheck puffkip onboard, then puffkip doctor. Use puffkip top --demo without a daemon.");
        steps.push("Optional agent setup is separate. Preview puffkip init --auto --dry-run before choosing integrations.");
    }
    if options.yes {
        if conflict || i.owner == Owner::Release || service != "absent" || updates != "off" {
            return Err(io::Error::other(
                "Cannot detach here. Resolve conflicts and inspect puffkip onboard --detach first.",
            ));
        }
        if json {
            return Err(io::Error::other(
                "Run confirmed detach without --json to review cleanup output.",
            ));
        }
        let _lock = distribution::stopped()?;
        crate::integrations::cleanup(true)?;
        crate::setup::cleanup(false)?;
        println!("Kept the executable and private queue state.");
        return Ok(0);
    }
    if json {
        println!(
            "{}",
            serde_json::json!({"preview":true,"owner":owner,"active":i.active,"release":i.release,"homebrew":i.brew,"competitors":i.competitors,
            "conflict":conflict,"service":service,"expected_service_target":target,"updates":updates,"shims":shims,"shim_count":count,"to":options.to,"steps":steps})
        );
    } else {
        println!("Puffkip · preview only\nActive {:?} ({owner})", i.active);
        if let Some(p) = &i.release {
            println!("Release entry {p:?}")
        }
        if let Some(p) = &i.brew {
            println!("Homebrew entry {p:?}")
        }
        for p in &i.competitors {
            println!("Competing entry {p:?}")
        }
        println!(
            "Shims {shims} ({count}) · updater {updates}\nService definition {service} · expected {target:?}"
        );
        for step in steps {
            println!("  • {step}")
        }
    }
    if options.detach && !conflict && !json && i.owner != Owner::Release {
        crate::integrations::cleanup(false)?;
        crate::setup::cleanup(true)?;
    }
    Ok(if conflict { 2 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn link_tools(shims: &Path, active: &Path, tools: &[&str]) {
        for &tool in tools {
            symlink(active, shims.join(tool)).expect("synthetic shim link");
        }
    }

    #[test]
    fn shim_status_counts_all_managed_tools_including_polyglot_links() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path().canonicalize().expect("canonical temporary root");
        let home = root.join("home");
        let shims_dir = home.join(".local/share/puffkip/shims");
        fs::create_dir_all(&shims_dir).expect("synthetic shim directory");
        let active = root.join("puffkip");
        fs::write(&active, b"synthetic executable").expect("synthetic executable");

        assert_eq!(shim_status(&home, &active), ("absent", 0));

        link_tools(&shims_dir, &active, shims::STANDARD);
        assert_eq!(
            shim_status(&home, &active),
            ("standard", shims::STANDARD.len())
        );

        link_tools(&shims_dir, &active, &["npx"]);
        assert_eq!(
            shim_status(&home, &active),
            ("standard", shims::STANDARD_LINKS.len())
        );

        link_tools(&shims_dir, &active, &["npm", "yarn", "bun", "go"]);
        // Standard plus every polyglot link is partial until node and rustc exist.
        assert_eq!(
            shim_status(&home, &active),
            ("partial", shims::STANDARD.len() + shims::POLYGLOT.len())
        );

        link_tools(&shims_dir, &active, &["node", "rustc"]);
        assert_eq!(
            shim_status(&home, &active),
            ("extended", shims::MANAGED.len())
        );

        fs::remove_file(shims_dir.join("go")).expect("remove go shim");
        assert_eq!(
            shim_status(&home, &active),
            ("partial", shims::MANAGED.len() - 1)
        );

        let other = root.join("other");
        fs::write(&other, b"synthetic other executable").expect("synthetic other");
        symlink(&other, shims_dir.join("go")).expect("stale go link");
        assert_eq!(
            shim_status(&home, &active),
            // Tools listed after the stale link are not counted.
            ("foreign_or_stale", shims::MANAGED.len() - 2)
        );
    }
}
