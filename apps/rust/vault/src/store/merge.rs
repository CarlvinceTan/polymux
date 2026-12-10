//! Go's `mergeInto`: folds one KeePass database into another the way KeePass merges.
//! Per entry the newer modification wins and the older version joins its history;
//! a deletion beats an older edit. Group deletions and moves are not merged.

use super::{revision_of, set_value};
use chrono::NaiveDateTime;
use keepass::{
    Database,
    db::{Entry, EntryId, GroupId, GroupRef},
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

type Data = Vec<(String, keepass::db::Value<Vec<u8>>)>;

/// Every distinct version of both sides, oldest first, within the history limit, each with
/// the attachment bytes it carries (read from the database its entry came from). The losing
/// version becomes history.
fn merge_history(
    limit: isize,
    dst: &Database,
    loser: &Entry,
    src: &Database,
    winner: &Entry,
) -> Vec<(Entry, Data)> {
    let mut versions: Vec<(Entry, Data)> = Vec::new();
    let mut add = |mut entry: Entry, data: Data| {
        entry.history = None;
        if !versions
            .iter()
            .any(|(v, _)| modified(v) == modified(&entry))
        {
            versions.push((entry, data));
        }
    };
    for (source, db) in [(loser, dst), (winner, src)] {
        if let Some(history) = &source.history {
            for entry in history.get_entries() {
                add(entry.clone(), db.attachment_data(entry));
            }
        }
    }
    add(loser.clone(), dst.attachment_data(loser));
    versions.sort_by_key(|(entry, _)| modified(entry));
    if limit >= 0 && versions.len() > limit as usize {
        versions.drain(..versions.len() - limit as usize);
    }
    versions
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
            let history = merge_history(limit, dst, &local, src, &merged);
            let live = src.attachment_data(&merged);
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
            }
            dst.replace_attachments(*id, live);
            dst.replace_history(*id, history);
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
            drop(entry);
            let live = src.attachment_data(&from);
            let history: Vec<(Entry, Data)> = from
                .history
                .as_ref()
                .map(|source| {
                    source
                        .get_entries()
                        .iter()
                        .map(|version| (version.clone(), src.attachment_data(version)))
                        .collect()
                })
                .unwrap_or_default();
            dst.replace_attachments(*id, live);
            dst.replace_history(*id, history);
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
