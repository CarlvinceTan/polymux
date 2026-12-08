//! Go's `mergeInto`: folds one KeePass database into another the way KeePass merges.
//! Per entry the newer modification wins and the older version joins its history;
//! a deletion beats an older edit. Group deletions and moves are not merged.

use super::{revision_of, set_value};
use chrono::NaiveDateTime;
use keepass::{
    Database,
    db::{Entry, EntryId, GroupId, GroupRef, History},
};
use std::collections::HashMap;
use uuid::Uuid;

fn modified(entry: &Entry) -> Option<NaiveDateTime> {
    entry.times.last_modification
}

fn gone(at: Option<NaiveDateTime>, deleted: Option<&NaiveDateTime>) -> bool {
    deleted.is_some_and(|deleted| at.is_none_or(|at| at <= *deleted))
}

/// Every group and entry id with its parent, depth first, as Go's walk visits them.
fn walk(
    group: GroupRef<'_>,
    groups: &mut Vec<(GroupId, GroupId)>,
    entries: &mut Vec<(EntryId, GroupId)>,
) {
    entries.extend(group.entry_ids().map(|id| (id, group.id())));
    for child in group.groups() {
        groups.push((child.id(), group.id()));
        walk(child, groups, entries);
    }
}

fn layout(db: &Database) -> (Vec<(GroupId, GroupId)>, Vec<(EntryId, GroupId)>) {
    let (mut groups, mut entries) = (Vec::new(), Vec::new());
    walk(db.root(), &mut groups, &mut entries);
    (groups, entries)
}

/// Copies what an entry holds, except its identity, place and history.
fn copy_content(into: &mut Entry, from: &Entry) {
    into.fields = from.fields.clone();
    into.autotype = from.autotype.clone();
    into.tags = from.tags.clone();
    into.times = from.times.clone();
    into.custom_data = from.custom_data.clone();
    into.foreground_color = from.foreground_color.clone();
    into.background_color = from.background_color.clone();
    into.override_url = from.override_url.clone();
    into.quality_check = from.quality_check;
}

/// The attachments of `from` in `src`, re-added to `id` in `dst`.
fn copy_attachments(dst: &mut Database, id: EntryId, src: &Database, from: EntryId) {
    let Some(source) = src.entry(from) else {
        return;
    };
    let items: Vec<_> = source
        .attachments_named()
        .map(|(name, item)| (name.to_owned(), item.data.clone()))
        .collect();
    let names: Vec<String> = dst
        .entry(id)
        .map(|entry| {
            entry
                .attachments_named()
                .map(|(name, _)| name.to_owned())
                .collect()
        })
        .unwrap_or_default();
    let Some(mut target) = dst.entry_mut(id) else {
        return;
    };
    for name in names {
        target.remove_attachment_by_name(&name);
    }
    for (name, data) in items {
        target.add_attachment(name, data);
    }
}

/// Every distinct version of both sides, oldest first, within the history limit.
/// The losing version becomes history.
fn merge_history(limit: isize, loser: &Entry, winner: &Entry) -> History {
    let mut versions: Vec<Entry> = Vec::new();
    let mut add = |mut entry: Entry| {
        entry.history = None;
        if !versions.iter().any(|v| modified(v) == modified(&entry)) {
            versions.push(entry);
        }
    };
    for source in [loser, winner] {
        if let Some(history) = &source.history {
            for entry in history.get_entries() {
                add(entry.clone());
            }
        }
    }
    add(loser.clone());
    versions.sort_by_key(modified);
    if limit >= 0 && versions.len() > limit as usize {
        versions.drain(..versions.len() - limit as usize);
    }
    let mut history = History::default();
    // add_entry prepends, so the oldest goes in last.
    for version in versions.into_iter().rev() {
        history.add_entry(version);
    }
    history
}

/// Folds `src` into `dst`, reporting whether `dst` changed.
pub(super) fn merge_into(dst: &mut Database, src: &Database) -> bool {
    let mut changed = false;
    let mut deleted: HashMap<Uuid, NaiveDateTime> = HashMap::new();
    for list in [&dst.deleted_objects, &src.deleted_objects] {
        for (id, at) in list {
            if let Some(at) = at
                && deleted.get(id).is_none_or(|known| at > known)
            {
                deleted.insert(*id, *at);
            }
        }
    }
    let src_deleted: HashMap<Uuid, NaiveDateTime> = src
        .deleted_objects
        .iter()
        .filter_map(|(id, at)| at.map(|at| (*id, at)))
        .collect();

    let (src_groups, src_entries) = layout(src);
    for (id, parent) in src_groups {
        if dst.group(id).is_some() {
            continue;
        }
        let Some(from) = src.group(id) else { continue };
        let target = if dst.group(parent).is_some() {
            parent
        } else {
            dst.root().id()
        };
        let Some(mut target) = dst.group_mut(target) else {
            continue;
        };
        if let Ok(mut group) = target.add_group_with_id(id) {
            group.name = from.name.clone();
            group.notes = from.notes.clone();
            group.tags = from.tags.clone();
            group.times = from.times.clone();
            group.custom_data = from.custom_data.clone();
            group.is_expanded = from.is_expanded;
            group.default_autotype_sequence = from.default_autotype_sequence.clone();
            group.enable_autotype = from.enable_autotype;
            group.enable_searching = from.enable_searching;
            changed = true;
        }
    }

    let limit = dst.meta.history_max_items.unwrap_or(0);
    let (_, have) = layout(dst);
    let have: Vec<EntryId> = have.into_iter().map(|(id, _)| id).collect();
    for (id, parent) in &src_entries {
        let Some(from) = src.entry(*id) else { continue };
        if have.contains(id) {
            let Some(local) = dst.entry(*id).map(|entry| (*entry).clone()) else {
                continue;
            };
            if modified(&from) <= modified(&local) {
                continue;
            }
            let mut merged: Entry = (*from).clone();
            let history = merge_history(limit, &local, &merged);
            let revision = revision_of(&local);
            if revision_of(&merged) <= revision {
                set_value(
                    &mut merged,
                    "polymux.revision",
                    &(revision + 1).to_string(),
                    false,
                );
            }
            if let Some(mut entry) = dst.entry_mut(*id) {
                copy_content(&mut entry, &merged);
                entry.history = Some(history);
            }
            copy_attachments(dst, *id, src, *id);
            changed = true;
        } else {
            // An entry edited after another device deleted it comes back, as in KeePass.
            if gone(modified(&from), deleted.get(&id.uuid())) {
                continue;
            }
            let target = if dst.group(*parent).is_some() {
                *parent
            } else {
                dst.root().id()
            };
            let Some(mut group) = dst.group_mut(target) else {
                continue;
            };
            let Ok(mut entry) = group.add_entry_with_id(*id) else {
                continue;
            };
            copy_content(&mut entry, &from);
            let mut history = History::default();
            if let Some(source) = &from.history {
                for version in source.get_entries().iter().rev() {
                    history.add_entry(version.clone());
                }
            }
            entry.history = Some(history);
            copy_attachments(dst, *id, src, *id);
            changed = true;
        }
    }

    let (_, now) = layout(dst);
    for (id, _) in now {
        let Some(entry) = dst.entry(id) else { continue };
        if gone(modified(&entry), src_deleted.get(&id.uuid())) {
            if let Some(entry) = dst.entry_mut(id) {
                entry.remove();
            }
            changed = true;
        }
    }

    let before = dst.deleted_objects.len();
    dst.deleted_objects = deleted.into_iter().map(|(id, at)| (id, Some(at))).collect();
    if dst.deleted_objects.len() != before {
        changed = true;
    }
    changed
}
