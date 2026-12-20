//! Best-effort, local display cache. Never used for identity or admission.
use crate::{
    aliases,
    changes::{self, Change, Node},
    database, origin, runtime,
};
use std::{collections::BTreeMap, io, path::Path};
type Names = BTreeMap<String, String>;
const MAX: usize = 512;
fn enabled() -> bool {
    std::env::var_os("PUFFKIP_PRIVATE").is_none()
}
fn safe(name: &str) -> bool {
    !name.starts_with('.') && name.len() <= 128 && aliases::label_shape_is_safe(name)
}
fn read(path: &Path) -> io::Result<(Node, Names)> {
    if let Ok(meta) = path.symlink_metadata() {
        database::private(path)?;
        if meta.len() > 128 * 1024 {
            return Err(io::Error::other("oversize display cache"));
        }
    }
    let before = changes::read(path)?;
    let entries: Names = match &before {
        Node::Missing => Names::new(),
        Node::File(data) => serde_json::from_slice(data)?,
        Node::Link(_) => return Err(io::Error::other("invalid display cache")),
    };
    if entries.len() > MAX
        || entries
            .iter()
            .any(|(id, name)| !origin::valid_id(id) || !safe(name))
    {
        return Err(io::Error::other("invalid display cache"));
    }
    Ok((before, entries))
}
pub(crate) fn remember(id: &str) -> io::Result<()> {
    if !enabled() || !origin::valid_id(id) {
        return Ok(());
    }
    let Some(name) = crate::origin_git::local_name(id).filter(|n| safe(n)) else {
        return Ok(());
    };
    let dir = runtime::existing_directory()?;
    let path = dir.join("worktrees.json");
    let (before, mut names) = read(&path)?;
    if names.get(id) == Some(&name) {
        return Ok(());
    }
    if names.len() >= MAX {
        names.pop_first();
    }
    names.insert(id.into(), name);
    changes::commit(&[Change {
        path,
        before,
        after: Node::File(serde_json::to_vec(&names)?),
    }])
}
pub(crate) fn labels(dir: &Path) -> Names {
    let mut labels = aliases::nicknames(dir).unwrap_or_default();
    if enabled()
        && let Ok((_, names)) = read(&dir.join("worktrees.json"))
    {
        let mut counts = BTreeMap::new();
        for name in names.values() {
            *counts.entry(name).or_insert(0) += 1;
        }
        for (id, name) in &names {
            labels.entry(format!("W-{id}")).or_insert_with(|| {
                if counts[name] > 1 {
                    format!("{name} · {}", aliases::short('W', id, &[]))
                } else {
                    name.clone()
                }
            });
        }
    }
    labels
}
