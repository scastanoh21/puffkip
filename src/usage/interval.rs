//! Pure cumulative I/O deltas attributed to stable ticket trees.
use super::{Identity, Rows, owner, same_process};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug, Eq, PartialEq)]
pub(super) struct Delta {
    pub read: u64,
    pub written: u64,
    pub measured: u32,
    pub missed: u32,
}

fn miss(delta: &mut Delta) {
    delta.missed = delta.missed.saturating_add(1);
}

fn roots_by_ticket(roots: &[(u64, Identity)]) -> BTreeMap<u64, &Identity> {
    let mut map = BTreeMap::new();
    for (ticket, identity) in roots {
        map.entry(*ticket).or_insert(identity);
    }
    map
}

fn unique_root(ticket: u64, roots: &[(u64, Identity)]) -> bool {
    let Some(root) = roots
        .iter()
        .find(|(candidate, _)| *candidate == ticket)
        .map(|(_, identity)| identity)
    else {
        return false;
    };
    roots
        .iter()
        .all(|(other, identity)| *other == ticket || !same_process(root, identity))
}

fn ambiguous_tickets(roots: &[(u64, Identity)]) -> BTreeSet<u64> {
    let mut ambiguous = BTreeSet::new();
    for (index, (ticket, identity)) in roots.iter().enumerate() {
        let conflict =
            roots
                .iter()
                .enumerate()
                .any(|(other_index, (other_ticket, other_identity))| {
                    other_index != index
                        && other_ticket != ticket
                        && same_process(identity, other_identity)
                });
        if conflict {
            ambiguous.insert(*ticket);
        }
    }
    ambiguous
}

fn members(rows: &Rows, roots: &[(u64, Identity)]) -> BTreeMap<u64, BTreeSet<u32>> {
    let mut members: BTreeMap<u64, BTreeSet<u32>> = BTreeMap::new();
    for (&pid, row) in rows {
        if row.vanished {
            continue;
        }
        let Some(ticket) = owner(row, rows, roots) else {
            continue;
        };
        if unique_root(ticket, roots) {
            members.entry(ticket).or_default().insert(pid);
        }
    }
    members
}

fn vanished_members(rows: &Rows, roots: &[(u64, Identity)]) -> BTreeMap<u64, BTreeSet<u32>> {
    let mut vanished: BTreeMap<u64, BTreeSet<u32>> = BTreeMap::new();
    for (&pid, row) in rows {
        if !row.vanished {
            continue;
        }
        let Some(ticket) = owner(row, rows, roots) else {
            continue;
        };
        if unique_root(ticket, roots) {
            vanished.entry(ticket).or_default().insert(pid);
        }
    }
    vanished
}

pub(super) fn compute(
    prev: &Rows,
    rows: &Rows,
    old_roots: &[(u64, Identity)],
    roots: &[(u64, Identity)],
) -> BTreeMap<u64, Delta> {
    let old_members = members(prev, old_roots);
    let new_members = members(rows, roots);
    let vanished = vanished_members(rows, roots);
    let old_root_by_ticket = roots_by_ticket(old_roots);
    let new_root_by_ticket = roots_by_ticket(roots);
    let old_ambiguous = ambiguous_tickets(old_roots);
    let new_ambiguous = ambiguous_tickets(roots);
    let mut tickets = BTreeSet::new();
    tickets.extend(old_root_by_ticket.keys().copied());
    tickets.extend(new_root_by_ticket.keys().copied());
    tickets.extend(old_members.keys().copied());
    tickets.extend(new_members.keys().copied());
    tickets.extend(vanished.keys().copied());

    let mut deltas = BTreeMap::new();
    for ticket in tickets {
        let mut delta = Delta::default();
        let old_set = old_members.get(&ticket);
        let new_set = new_members.get(&ticket);
        if let Some(old_set) = old_set {
            for pid in old_set {
                if !new_set.is_some_and(|set| set.contains(pid)) {
                    miss(&mut delta);
                }
            }
        }
        if let Some(new_set) = new_set {
            for pid in new_set {
                if !old_set.is_some_and(|set| set.contains(pid)) {
                    miss(&mut delta);
                }
            }
        }
        if let Some(vanished_set) = vanished.get(&ticket) {
            for pid in vanished_set {
                // Only count vanished members that were not already counted via old_set \ new_set.
                if !old_set.is_some_and(|set| set.contains(pid)) {
                    miss(&mut delta);
                }
            }
        }
        if let (Some(old_set), Some(new_set)) = (old_set, new_set) {
            let stable_root = matches!(
                (
                    old_root_by_ticket.get(&ticket),
                    new_root_by_ticket.get(&ticket)
                ),
                (Some(old_root), Some(new_root)) if same_process(old_root, new_root)
            );
            for pid in old_set.intersection(new_set) {
                let Some(old_row) = prev.get(pid) else {
                    miss(&mut delta);
                    continue;
                };
                let Some(new_row) = rows.get(pid) else {
                    miss(&mut delta);
                    continue;
                };
                if !stable_root || !same_process(&old_row.id, &new_row.id) {
                    miss(&mut delta);
                    continue;
                }
                let Some(diff) = old_row
                    .io
                    .as_ref()
                    .zip(new_row.io.as_ref())
                    .and_then(|(old, new)| super::counters::difference_detail(old, new))
                else {
                    miss(&mut delta);
                    continue;
                };
                let (Some(next_read), Some(next_written), Some(next_measured)) = (
                    delta.read.checked_add(diff.read),
                    delta.written.checked_add(diff.written),
                    delta.measured.checked_add(1),
                ) else {
                    miss(&mut delta);
                    continue;
                };
                delta.read = next_read;
                delta.written = next_written;
                delta.measured = next_measured;
                if diff.partial {
                    miss(&mut delta);
                }
            }
        }

        let old_leader_missing = old_root_by_ticket.get(&ticket).is_some_and(|root| {
            !prev
                .get(&root.pid)
                .is_some_and(|row| !row.vanished && same_process(&row.id, root))
        });
        let new_leader_missing = new_root_by_ticket.get(&ticket).is_some_and(|root| {
            !rows
                .get(&root.pid)
                .is_some_and(|row| !row.vanished && same_process(&row.id, root))
        });
        let unstable_root = matches!(
            (
                old_root_by_ticket.get(&ticket),
                new_root_by_ticket.get(&ticket)
            ),
            (Some(old_root), Some(new_root)) if !same_process(old_root, new_root)
        );
        let ambiguous = old_ambiguous.contains(&ticket) || new_ambiguous.contains(&ticket);
        let stale_ticket = !new_root_by_ticket.contains_key(&ticket);
        if (old_leader_missing || new_leader_missing || unstable_root || ambiguous || stale_ticket)
            && delta.missed == 0
        {
            miss(&mut delta);
        }
        deltas.insert(ticket, delta);
    }
    deltas
}

#[cfg(test)]
mod tests {
    use super::{Delta, compute};
    use crate::identity::Identity;
    use crate::usage::{Row, Rows};

    fn identity(pid: u32, parent: u32, started: u64) -> Identity {
        Identity {
            pid,
            parent,
            group: pid,
            boot: "synthetic".into(),
            started,
        }
    }

    fn row(pid: u32, parent: u32, started: u64, io: Option<(u64, u64)>) -> Row {
        Row {
            id: identity(pid, parent, started),
            rss: None,
            private: None,
            cpu_ns: None,
            io: io.map(super::super::counters::single),
            vanished: false,
        }
    }

    fn table(rows: Vec<Row>) -> Rows {
        rows.into_iter().map(|row| (row.id.pid, row)).collect()
    }

    #[test]
    fn complete_trace_sums_members_exactly() {
        let roots = [(1, identity(10, 1, 1))];
        let prev = table(vec![
            row(10, 1, 1, Some((100, 200))),
            row(11, 10, 2, Some((50, 60))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((130, 260))),
            row(11, 10, 2, Some((70, 90))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 50,
                written: 90,
                measured: 2,
                missed: 0,
            }
        );
    }

    #[test]
    fn first_interval_is_unknown_and_zero_delta_is_measured() {
        let roots = [(1, identity(10, 1, 1))];
        let empty = table(vec![]);
        let first = table(vec![row(10, 1, 1, Some((100, 200)))]);
        let deltas = compute(&empty, &first, &[], &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 0,
                missed: 1,
            }
        );
        let second = table(vec![row(10, 1, 1, Some((100, 200)))]);
        let deltas = compute(&first, &second, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 1,
                missed: 0,
            }
        );
    }

    #[test]
    fn vanished_and_new_children_are_counted_as_missed() {
        let roots = [(1, identity(10, 1, 1))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(11, 10, 2, Some((5, 5))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((10, 20))),
            row(12, 10, 3, Some((7, 8))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 10,
                written: 20,
                measured: 1,
                missed: 2,
            }
        );
    }

    #[test]
    fn reset_in_either_counter_ignores_member() {
        let roots = [(1, identity(10, 1, 1))];
        for (old_io, new_io) in [
            (Some((100, 200)), Some((120, 150))),
            (Some((100, 200)), Some((50, 250))),
        ] {
            let prev = table(vec![row(10, 1, 1, old_io)]);
            let current = table(vec![row(10, 1, 1, new_io)]);
            let deltas = compute(&prev, &current, &roots, &roots);
            assert_eq!(
                deltas[&1],
                Delta {
                    read: 0,
                    written: 0,
                    measured: 0,
                    missed: 1,
                }
            );
        }
    }

    #[test]
    fn permission_missing_io_is_ignored_but_missed() {
        let roots = [(1, identity(10, 1, 1))];
        let prev = table(vec![row(10, 1, 1, Some((10, 20)))]);
        let current = table(vec![row(10, 1, 1, None)]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 0,
                missed: 1,
            }
        );
    }

    #[test]
    fn pid_reuse_is_ignored_but_missed() {
        let roots = [(1, identity(10, 1, 1))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(11, 10, 2, Some((10, 10))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((5, 5))),
            row(11, 10, 3, Some((100, 100))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 5,
                written: 5,
                measured: 1,
                missed: 1,
            }
        );
    }

    #[test]
    fn unstable_root_prevents_member_deltas() {
        let old_roots = [(1, identity(10, 1, 1))];
        let new_roots = [(1, identity(10, 1, 2))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(11, 10, 3, Some((0, 0))),
        ]);
        let current = table(vec![
            row(10, 1, 2, Some((100, 100))),
            row(11, 10, 3, Some((50, 50))),
        ]);
        let deltas = compute(&prev, &current, &old_roots, &new_roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 0,
                missed: 2,
            }
        );
    }

    #[test]
    fn overlapping_trees_use_nearest_owner_once() {
        let roots = [(1, identity(10, 1, 1)), (2, identity(20, 10, 2))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(20, 10, 2, Some((0, 0))),
            row(21, 20, 3, Some((0, 0))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((5, 5))),
            row(20, 10, 2, Some((7, 7))),
            row(21, 20, 3, Some((11, 11))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(deltas.len(), 2);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 5,
                written: 5,
                measured: 1,
                missed: 0,
            }
        );
        assert_eq!(
            deltas[&2],
            Delta {
                read: 18,
                written: 18,
                measured: 2,
                missed: 0,
            }
        );
    }

    #[test]
    fn ambiguous_identical_roots_are_not_attributed() {
        let roots = [(1, identity(10, 1, 1)), (2, identity(10, 1, 1))];
        let prev = table(vec![row(10, 1, 1, Some((0, 0)))]);
        let current = table(vec![row(10, 1, 1, Some((5, 5)))]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(deltas.len(), 2);
        for ticket in [1, 2] {
            assert_eq!(
                deltas[&ticket],
                Delta {
                    read: 0,
                    written: 0,
                    measured: 0,
                    missed: 1,
                }
            );
        }
    }

    #[test]
    fn cross_tree_transfer_is_not_attributed() {
        let roots = [(1, identity(10, 1, 1)), (2, identity(20, 1, 2))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(20, 1, 2, Some((0, 0))),
            row(30, 10, 3, Some((100, 200))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((5, 5))),
            row(20, 1, 2, Some((7, 7))),
            row(30, 20, 3, Some((150, 260))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 5,
                written: 5,
                measured: 1,
                missed: 1,
            }
        );
        assert_eq!(
            deltas[&2],
            Delta {
                read: 7,
                written: 7,
                measured: 1,
                missed: 1,
            }
        );
    }

    #[test]
    fn overflow_does_not_wrap_and_counts_missed() {
        let roots = [(1, identity(10, 1, 1))];
        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(11, 10, 2, Some((0, 0))),
        ]);
        let current = table(vec![
            row(10, 1, 1, Some((u64::MAX, 0))),
            row(11, 10, 2, Some((1, 0))),
        ]);
        let deltas = compute(&prev, &current, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: u64::MAX,
                written: 0,
                measured: 1,
                missed: 1,
            }
        );
    }

    #[test]
    fn missing_leader_never_claims_complete() {
        let roots = [(1, identity(10, 1, 1))];
        let empty = table(vec![]);
        let deltas = compute(&empty, &empty, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 0,
                missed: 1,
            }
        );

        let prev = table(vec![
            row(10, 1, 1, Some((0, 0))),
            row(11, 10, 2, Some((0, 0))),
        ]);
        let deltas = compute(&prev, &empty, &roots, &roots);
        assert_eq!(
            deltas[&1],
            Delta {
                read: 0,
                written: 0,
                measured: 0,
                missed: 2,
            }
        );
    }
}
