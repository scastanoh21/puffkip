//! The scheduler lock owns migration and destructive maintenance.
use crate::{runtime, store::State};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub(crate) const FENCE: &[u8] = br#"{"version":2,"storage":"puffkip.db"}"#;
pub(crate) fn err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}
pub(crate) fn private(path: &Path) -> io::Result<()> {
    let m = path.symlink_metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !m.is_file()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || (m.len() == 0
            && !["-journal", "-wal", "-shm"]
                .iter()
                .any(|suffix| path.to_string_lossy().ends_with(suffix)))
    {
        return Err(io::Error::other("expected private nonempty database file"));
    }
    Ok(())
}
pub(crate) fn replace(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    use io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(name)).map_err(|e| e.error)?;
    File::open(dir)?.sync_all()
}
fn connect(path: &Path, write: bool) -> io::Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    // macOS /tmp and /var are aliases. Keep NOFOLLOW on the file itself.
    let path = path
        .parent()
        .unwrap()
        .canonicalize()?
        .join(path.file_name().unwrap());
    let c =
        Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW).map_err(err)?;
    c.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(err)?;
    c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")
        .map_err(err)?;
    if write {
        c.execute_batch("PRAGMA secure_delete=ON; PRAGMA synchronous=FULL;")
            .map_err(err)?;
    }
    Ok(c)
}
pub(crate) fn open(dir: &Path, write: bool) -> io::Result<Connection> {
    let file = dir.join("puffkip.db");
    private(&file)?;
    for side in ["puffkip.db-journal", "puffkip.db-wal", "puffkip.db-shm"] {
        match private(&dir.join(side)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    let c = connect(&file, write)?;
    let v: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(err)?;
    if v != 1 {
        return Err(io::Error::other(
            "database damaged or incompatible, restore a verified stopped backup",
        ));
    }
    Ok(c)
}
pub(crate) fn check(c: &Connection) -> io::Result<()> {
    if c.query_row("PRAGMA integrity_check(1)", [], |r| r.get::<_, String>(0))
        .map_err(err)?
        != "ok"
    {
        return Err(io::Error::other(
            "database damaged or incompatible, restore a verified stopped backup",
        ));
    }
    Ok(())
}
pub(crate) fn reader() -> io::Result<Connection> {
    open(&runtime::existing_directory()?, false)
}
pub(crate) fn create(path: &Path) -> io::Result<Connection> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    connect(path, true)
}
pub(crate) const SCHEMA:&str="
PRAGMA user_version=1;
CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE jobs(ticket INTEGER PRIMARY KEY,phase TEXT NOT NULL,bytes TEXT NOT NULL,created INTEGER,project TEXT,work TEXT,data TEXT NOT NULL,launch TEXT,attribution TEXT,recovered INTEGER NOT NULL);
CREATE TABLE events(seq INTEGER PRIMARY KEY,ticket INTEGER NOT NULL,data TEXT NOT NULL);
CREATE TABLE incidents(seq INTEGER PRIMARY KEY,ticket INTEGER NOT NULL,kind TEXT NOT NULL,created INTEGER);
CREATE TABLE projects(project TEXT PRIMARY KEY,updated INTEGER NOT NULL);
CREATE TABLE profiles(project TEXT,work TEXT,data TEXT NOT NULL,PRIMARY KEY(project,work));
CREATE TABLE samples(project TEXT,work TEXT,slot INTEGER,data TEXT NOT NULL,PRIMARY KEY(project,work,slot));
CREATE TABLE nested(id TEXT PRIMARY KEY,ticket INTEGER NOT NULL);
CREATE TABLE retired(bit INTEGER PRIMARY KEY);
";
pub(crate) fn hex(id: [u8; 32]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for b in id {
        write!(&mut result, "{b:02x}").unwrap();
    }
    result
}
pub(crate) fn salt() -> io::Result<[u8; 32]> {
    let file = runtime::existing_directory()?.join("puffkip.db");
    private(&file)?;
    let c = connect(&file, false)?;
    let salt: Vec<u8> = c
        .query_row(
            "SELECT CAST(value AS BLOB) FROM meta WHERE key='project_salt'",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    let salt = salt
        .try_into()
        .map_err(|_| io::Error::other("invalid project salt"))?;
    Ok(salt)
}
pub(crate) fn key(path: &Path) -> io::Result<[u8; 32]> {
    crate::project::digest(path, &salt()?)
}
pub(crate) fn project(path: &Path) -> io::Result<String> {
    key(path).map(hex)
}
#[derive(clap::Subcommand)]
pub enum Command {
    /// Reclaim free pages in a stopped, verified database.
    Compact,
    /// Hand off an idle queue to the previous JSON format.
    ExportLegacy {
        #[arg(long)]
        yes: bool,
    },
}
pub fn execute(cmd: Command, json: bool) -> io::Result<i32> {
    let dir = runtime::existing_directory()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("stop the daemon before database maintenance"))?;
    let maintenance = open(&dir, true)?;
    check(&maintenance)?;
    // Checkpoint before a single-file rename, including after a crash.
    maintenance
        .execute_batch("PRAGMA journal_mode=DELETE")
        .map_err(err)?;
    drop(maintenance);
    let state = State::snapshot(&dir)?;
    match cmd {
        Command::Compact => {
            let c = open(&dir, true)?;
            c.execute_batch("VACUUM").map_err(err)?;
            check(&c)?;
        }
        Command::ExportLegacy { yes: true } => state.export(&dir)?,
        _ => return Err(io::Error::other("confirm export with --yes")),
    }
    if json {
        println!("{}", serde_json::json!({"host":state.host,"ok":true}))
    } else {
        println!("{} · database maintenance complete", state.host)
    }
    Ok(0)
}
