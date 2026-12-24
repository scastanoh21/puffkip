//! The shell bootstrap streams one verified binary. All changes to the
//! installation are serialized here, including offline rollback.
mod maintenance;
mod signature;
use crate::{
    brand::{SLUG, VERSION},
    protocol::Phase,
    runtime,
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

fn invalid(msg: &str) -> io::Error {
    io::Error::other(msg)
}

fn managed_dir(path: &Path, create: bool) -> io::Result<()> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
    }
    let meta = path.symlink_metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "refusing symlink, foreign or writable installation directory",
        ));
    }
    Ok(())
}

pub fn home() -> io::Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").ok_or_else(|| invalid("missing HOME"))?);
    if !home.is_absolute() || home == Path::new("/") {
        return Err(invalid("expected absolute user HOME"));
    }
    managed_dir(&home, false)?;
    Ok(home)
}

pub(crate) fn stopped() -> io::Result<Option<File>> {
    let dir = match runtime::existing_directory() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    lock.try_lock()
        .map_err(|_| invalid("drain and stop the daemon before changing versions"))?;
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("state.json"))
    {
        Ok(file) => {
            let state: crate::store::State = if dir.join("puffkip.db").try_exists()? {
                crate::store::State::snapshot(&dir)?
            } else {
                serde_json::from_reader(file)?
            };
            if state
                .jobs
                .iter()
                .any(|j| matches!(j.phase, Phase::Running | Phase::Queued | Phase::Uncertain))
            {
                return Err(invalid(
                    "resolve outstanding reservations before changing versions",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    Ok(Some(lock))
}

struct Install {
    root: PathBuf,
    link: PathBuf,
    previous: PathBuf,
    _lock: File,
}
fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

impl Install {
    fn open(create: bool) -> io::Result<Self> {
        let install = Self::inspect(create)?;
        install
            ._lock
            .try_lock()
            .map_err(|_| invalid("another installation operation is active"))?;
        Ok(install)
    }
    fn inspect(create: bool) -> io::Result<Self> {
        let local = home()?.join(".local");
        let root = local.join("opt").join(SLUG);
        for dir in [&local, &local.join("bin"), &local.join("opt"), &root] {
            managed_dir(dir, create)?;
        }
        let lock = File::open(&root)?;

        Ok(Self {
            link: local.join("bin").join(SLUG),
            previous: root.join("previous"),
            root,
            _lock: lock,
        })
    }

    fn verify(&self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        if path.parent() != Some(&self.root)
            || !name.starts_with(&format!("{SLUG}-"))
            || !path.symlink_metadata()?.is_file()
            || !name.ends_with(&format!("-{}", digest(&fs::read(path)?)))
        {
            return Err(invalid("unmanaged or modified binary, refusing changes"));
        }
        Ok(())
    }

    fn target(&self, link: &Path) -> io::Result<Option<PathBuf>> {
        match fs::read_link(link) {
            Ok(path) => {
                self.verify(&path)?;
                Ok(Some(path))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => Err(invalid("refusing to overwrite an unmanaged file")),
        }
    }

    fn point(&self, link: &Path, target: &Path) -> io::Result<()> {
        let staging = self.root.join(format!(".link-{}", std::process::id()));
        symlink(target, &staging)?;
        if let Err(e) = fs::rename(&staging, link) {
            let _ = fs::remove_file(staging);
            return Err(e);
        }
        Ok(())
    }

    fn activate(&self, next: &Path) -> io::Result<()> {
        if !crate::integrations::tracked()? {
            return self.switch(next);
        }
        if next
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .starts_with("puffkip-0.4.")
        {
            return Err(invalid(
                "disable managed integrations, instructions and shims before rollback to 0.4",
            ));
        }
        let current = self.target(&self.link)?;
        let previous = self.target(&self.previous)?;
        self.switch(next)?;
        // Refresh from the selected version, including during rollback. The
        // new process sees the stable link and uses its own embedded assets.
        let result = Command::new(&self.link)
            .args(["doctor", "--fix", "--yes"])
            .status();
        if result.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        if current.as_deref() != Some(next) {
            match current {
                Some(old) => self.point(&self.link, &old)?,
                None => fs::remove_file(&self.link)?,
            }
            match previous {
                Some(old) => self.point(&self.previous, &old)?,
                None if self.previous.is_symlink() => fs::remove_file(&self.previous)?,
                None => (),
            }
        }
        Err(invalid(
            "integration refresh failed, installation links restored",
        ))
    }
    fn switch(&self, next: &Path) -> io::Result<()> {
        self.verify(next)?;
        let current = self.target(&self.link)?;
        if current.as_deref() == Some(next) {
            return Ok(());
        }
        let previous = self.target(&self.previous)?;
        if let Some(ref path) = current {
            self.point(&self.previous, path)?;
        }
        if let Err(e) = self.point(&self.link, next) {
            if let Some(old) = previous {
                self.point(&self.previous, &old)?;
            } else if current.is_some() {
                fs::remove_file(&self.previous)?;
            }
            return Err(e);
        }
        Ok(())
    }
}

/// The daemon never accepts an executable path from the socket. The updater
/// owns the install lock and has already activated the verified stable link.
pub(crate) fn handoff_binary(target: Option<&str>) -> io::Result<PathBuf> {
    let install = Install::inspect(false)?;
    // On macOS current_exe may name the stable symlink, now pointing
    // to the candidate. Ask the kernel which image is actually running.
    let current = maintenance::executable(std::process::id())?.canonicalize()?;
    let (source, destination) = if target.is_some() {
        (&install.previous, &install.link)
    } else {
        (&install.link, &install.previous)
    };
    if fs::read_link(source)?.canonicalize()? != current {
        return Err(invalid("handoff source differs from running daemon"));
    }
    let next = install
        .target(destination)?
        .ok_or_else(|| invalid("missing handoff target"))?;
    if next.canonicalize()? == current
        || target.is_some_and(|name| next.file_name() != Some(name.as_ref()))
    {
        return Err(invalid("handoff target changed"));
    }
    Ok(next)
}

pub fn install(archive_hash: &str) -> io::Result<i32> {
    if archive_hash.len() != 64 || !archive_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("expected SHA-256"));
    }
    crate::onboard::before_install()?;
    let _state = stopped()?;
    let install = Install::open(true)?;
    let _ = install.target(&install.link)?;
    let _ = install.target(&install.previous)?;
    let dest = stage(&install, &env::current_exe()?, VERSION)?;
    install.activate(&dest)?;
    println!(
        "Installed {SLUG} {VERSION} at {}\nArchive SHA-256 {archive_hash}\nRun {SLUG} onboard for next steps. Agent setup is optional.",
        install.link.display()
    );
    Ok(0)
}

fn stage(install: &Install, binary: &Path, version: &str) -> io::Result<PathBuf> {
    let bytes = fs::read(binary)?;
    let dest = install
        .root
        .join(format!("{SLUG}-{version}-{}", digest(&bytes)));
    if !dest.try_exists()? {
        let tmp = install.root.join(format!(".binary-{}", std::process::id()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&tmp)?;
        let result = output
            .write_all(&bytes)
            .and_then(|()| output.sync_all())
            .and_then(|()| fs::hard_link(&tmp, &dest));
        fs::remove_file(tmp)?;
        result?;
    }
    install.verify(&dest)?;
    Ok(dest)
}

pub fn rollback(wait: u64) -> io::Result<i32> {
    crate::onboard::require_release()?;
    let install = Install::open(false)?;
    let next = install
        .target(&install.previous)?
        .ok_or_else(|| invalid("no previous version"))?;
    let name = next.file_name().unwrap_or_default().to_string_lossy();
    if (name.starts_with("puffkip-0.5.") || name.starts_with("puffkip-0.4."))
        && crate::schedule::installed()?
    {
        return Err(invalid(
            "before rollback to an older CLI run puffkip updates disable --yes",
        ));
    }
    if let Some(version) = name
        .strip_prefix("puffkip-")
        .and_then(|v| v.split('-').next())
        && crate::latest::compare(version, "0.9.0")?.is_lt()
        && runtime::existing_directory().is_ok_and(|dir| dir.join("puffkip.db").exists())
    {
        return Err(invalid(
            "drain and stop, then use puffkip db export-legacy --yes before JSON rollback",
        ));
    }
    maintenance::replace(&install, &next, wait, false)?;
    println!("Restored {}", next.display());
    Ok(0)
}

pub fn uninstall(apply: bool) -> io::Result<i32> {
    crate::onboard::require_release()?;
    let install = Install::open(false)?;
    if crate::schedule::installed()? {
        return Err(invalid(
            "disable scheduled updates first with puffkip updates disable --yes",
        ));
    }
    let current = install
        .target(&install.link)?
        .ok_or_else(|| invalid("no managed installation"))?;
    let previous = install.target(&install.previous)?;
    println!(
        "Remove managed binaries and {}. Keep scheduler state.",
        install.link.display()
    );
    if !apply {
        crate::integrations::cleanup(false)?;
        crate::setup::cleanup(true)?;
        println!("Preview only. Use --yes to uninstall.");
        return Ok(0);
    }
    let _state = stopped()?;
    let home = home()?;
    for path in [
        home.join("Library/LaunchAgents")
            .join(format!("{}.plist", crate::brand::SERVICE)),
        home.join(".config/systemd/user")
            .join(format!("{}.service", crate::brand::SERVICE)),
    ] {
        if path.try_exists()? {
            return Err(invalid("run service remove before uninstalling"));
        }
    }
    crate::integrations::cleanup(true)?;
    crate::setup::cleanup(false)?;
    fs::remove_file(&install.link)?;
    if previous.is_some() {
        fs::remove_file(&install.previous)?;
    }
    fs::remove_file(current)?;
    for item in fs::read_dir(&install.root)? {
        let path = item?.path();
        if install.verify(&path).is_ok() {
            fs::remove_file(path)?;
        }
    }
    // Leave the directory and any files we do not own untouched.
    Ok(0)
}

#[derive(clap::Args, Default)]
pub struct Update {
    /// Query release metadata without downloading or installing anything.
    #[arg(long,conflicts_with_all=["from","run"])]
    check: bool,
    #[arg(long,alias="archive",conflicts_with_all=["repo","run"])]
    from: Option<PathBuf>,
    #[arg(long)]
    repo: Option<String>,
    #[arg(long)]
    version: Option<String>,
    /// Download an Actions artifact by run ID instead of a release.
    #[arg(long, conflicts_with = "version")]
    run: Option<u64>,
    /// Return immediately and write the detached update result to a private log.
    #[arg(long, conflicts_with = "check")]
    background: bool,
    /// Maximum idle wait in seconds for releases without a compatible handoff.
    #[arg(long,default_value_t=45,value_parser=clap::value_parser!(u64).range(0..=600))]
    wait_seconds: u64,
}

fn fetch(
    opts: &Update,
    dir: &Path,
    trust: &signature::Trust,
) -> io::Result<(String, signature::Evidence)> {
    // Keep platform selection, checksum sidecar validation, publisher
    // authentication and binary probing identical to bootstrap. The updater
    // alone activates the staged file.
    let (verify, _) = include_str!("../install.sh")
        .split_once(r#""$tmp/puffkip" __install "$hash""#)
        .ok_or_else(|| invalid("missing bootstrap verification boundary"))?;
    let script = format!(
        r#"{verify}cp "$tmp/puffkip" "$stage/binary"
printf '%s' "$selected" > "$stage/version"
printf '%s' "$signed" > "$stage/signature"
}}
{{ main "$@"; }}
"#
    );
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &script, "install.sh"])
        .env("stage", dir)
        .env(
            "PUFFKIP_REQUIRE_SIGNATURE",
            if trust.require { "1" } else { "0" },
        )
        .env_remove("PUFFKIP_MINISIGN_PUBKEY")
        .env_remove("PUFFKIP_REPO");
    if let Some(key) = &trust.key {
        command.env("PUFFKIP_MINISIGN_PUBKEY", key);
    }
    if let Some(path) = &trust.path {
        command.env("PATH", path);
    }
    if let Some(file) = &opts.from {
        command.arg("--from").arg(file);
    }
    if let Some(repo) = &opts.repo {
        command.arg("--repo").arg(repo);
    }
    if let Some(run) = opts.run {
        command.arg("--run").arg(run.to_string());
    }
    if let Some(version) = &opts.version {
        command.arg("--version").arg(version);
    }
    let status = command.status()?;
    if status.code() == Some(3) {
        return Err(signature::unverified(trust.require));
    }
    if !status.success() {
        return Err(invalid("could not verify update archive"));
    }
    let evidence = signature::Evidence::parse(&fs::read_to_string(dir.join("signature"))?)?;
    Ok((fs::read_to_string(dir.join("version"))?, evidence))
}

fn background(json: bool) -> io::Result<i32> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    let (log, path) = tempfile::Builder::new()
        .prefix("update-")
        .suffix(".log")
        .tempfile_in(runtime::directory()?)?
        .keep()
        .map_err(|e| e.error)?;
    let mut command = Command::new(env::current_exe()?);
    command
        .args(env::args_os().skip(1).filter(|arg| arg != "--background"))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and does not access Rust process state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    if json {
        println!("{}", serde_json::json!({"pid":child.id(),"log":path}));
    } else {
        println!(
            "Update started (PID {}). Log: {}",
            child.id(),
            path.display()
        );
    }
    Ok(0)
}

pub fn update(mut opts: Update, json: bool, automatic: bool) -> io::Result<i32> {
    crate::onboard::before_update()?;
    if opts.background {
        return background(json);
    }
    if !automatic && opts.repo.is_none() && opts.from.is_none() {
        opts.repo = env::var("PUFFKIP_REPO").ok().filter(|s| !s.is_empty());
    }
    if opts.from.is_none() && opts.run.is_none() {
        let latest = match &opts.version {
            Some(tag) => tag.strip_prefix('v').unwrap_or(tag).to_owned(),
            None => crate::latest::resolve(opts.repo.as_deref())?,
        };
        let available = crate::latest::compare(&latest, VERSION)?.is_gt();
        if automatic {
            let _guard = schedule_guard()?;
            if !crate::schedule::matches_mode(if opts.check { "notify" } else { "apply" })? {
                return Err(invalid("schedule changed during lookup"));
            }
            save_notice(&latest)?
        }
        if opts.check || !available {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"current":VERSION,"latest":latest,"available":available})
                )
            } else {
                println!(
                    "Installed {VERSION} · selected {latest} · {}",
                    if available {
                        "update available"
                    } else {
                        "no upgrade needed"
                    }
                )
            }
            return Ok(0);
        }
        opts.version = Some(latest);
    }
    // A timer has no operator to judge the source. It installs only what a
    // pinned key or build provenance authenticates. Refuse before downloading
    // when no verifier is usable, and again on the evidence actually obtained.
    let trust = if automatic {
        signature::Trust::unattended(&home()?)?
    } else {
        signature::Trust::operator(&home()?)?
    };
    trust.preflight()?;
    let dir = tempfile::Builder::new()
        .prefix("puffkip-update-")
        .tempdir()?;
    let (selected, evidence) = fetch(&opts, dir.path(), &trust)?;
    signature::gate(trust.require, evidence)?;
    if crate::latest::compare(&selected, VERSION)?.is_lt() {
        return Err(invalid("refusing a downgrade, use rollback"));
    }
    crate::onboard::require_release()?;
    let install = Install::open(false)?;
    if automatic && !crate::schedule::matches_mode("apply")? {
        return Err(invalid("automatic updates disabled during download"));
    }
    let next = stage(&install, &dir.path().join("binary"), &selected)?;
    if maintenance::replace(&install, &next, opts.wait_seconds, automatic)? {
        println!("Updated {SLUG} to {selected}");
    }
    Ok(0)
}

pub(crate) fn schedule_guard() -> io::Result<File> {
    let install = Install::open(false)?;
    if install.target(&install.link)?.as_deref()
        != Some(env::current_exe()?.canonicalize()?.as_path())
    {
        return Err(invalid(
            "manage updates with the installed ~/.local/bin/puffkip",
        ));
    }
    Ok(install._lock)
}

pub(crate) fn notice_removal(home: &Path) -> io::Result<Option<crate::changes::Change>> {
    use crate::changes::{Change, Node, read};
    let path = home.join(".puffkip/update-notice.json");
    let before = read(&path)?;
    Ok(parse_notice(&before).is_ok().then_some(Change {
        path,
        before,
        after: Node::Missing,
    }))
}
fn save_notice(version: &str) -> io::Result<()> {
    use crate::changes::{Change, Node, read};
    let path = home()?.join(".puffkip/update-notice.json");
    let before = read(&path)?;
    if before != Node::Missing {
        parse_notice(&before)?;
    }
    let after = Node::File(serde_json::to_vec(
        &serde_json::json!({"puffkip_latest":version}),
    )?);
    crate::changes::commit(&[Change {
        path,
        before,
        after,
    }])
}
fn parse_notice(node: &crate::changes::Node) -> io::Result<String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Notice {
        puffkip_latest: String,
    }
    let crate::changes::Node::File(data) = node else {
        return Err(invalid("unexpected update notice"));
    };
    let latest = serde_json::from_slice::<Notice>(data)?.puffkip_latest;
    crate::latest::compare(&latest, VERSION)?;
    Ok(latest)
}
pub fn notice() -> Option<String> {
    let path = home().ok()?.join(".puffkip/update-notice.json");
    let version = parse_notice(&crate::changes::read(&path).ok()?).ok()?;
    (crate::latest::compare(&version, VERSION).ok()?.is_gt()
        && crate::schedule::installed().ok()?)
    .then(|| format!("Puffkip {version} available · run puffkip update"))
}
pub fn scheduled(mode: &str) -> io::Result<i32> {
    if !crate::schedule::matches_mode(mode)? {
        return Err(invalid("scheduled updates not enabled for this mode"));
    }

    update(
        Update {
            check: mode == "notify",
            ..Update::default()
        },
        false,
        true,
    )
}
