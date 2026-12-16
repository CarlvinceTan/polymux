pub(crate) mod attachment;
pub(crate) mod autotype;
pub(crate) mod color;
pub(crate) mod custom_data;
pub(crate) mod entry;
pub(crate) mod group;
pub(crate) mod history;
pub(crate) mod icon;
pub(crate) mod meta;
pub(crate) mod times;
pub(crate) mod value;

use std::collections::HashMap;

pub use attachment::{Attachment, AttachmentId, AttachmentMut, AttachmentRef};
pub use autotype::{AutoType, AutoTypeAssociation, DataTransferObfuscation};
pub use color::{Color, ParseColorError};
pub use custom_data::{CustomDataItem, CustomDataValue};
pub use entry::{DestinationGroupNotFoundError, Entry, EntryId, EntryMut, EntryRef, EntryTrack};
pub use group::{
    DuplicateEntryIdError, DuplicateGroupIdError, Group, GroupId, GroupMut, GroupRef, GroupTrack,
    MoveGroupError,
};
pub use history::History;
pub use icon::{
    CustomIcon, CustomIconId, CustomIconMut, CustomIconNotFoundError, CustomIconRef, Icon,
};
pub use meta::{MemoryProtection, Meta};
pub use times::Times;
pub use value::Value;

use crate::config::DatabaseConfig;

use chrono::NaiveDateTime;
use uuid::Uuid;

/// A decrypted KeePass database
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serialization", derive(serde::Serialize))]
pub struct Database {
    /// Configuration settings of the database such as encryption and compression algorithms
    pub config: DatabaseConfig,

    /// Metadata of the KeePass database
    pub meta: Meta,

    /// Root node of the KeePass database
    pub(crate) root: GroupId,

    /// All attachments in the database, stored in a flat HashMap
    pub(crate) attachments: HashMap<AttachmentId, Attachment>,

    /// All custom icons in the database, stored in a flat HashMap
    pub(crate) custom_icons: HashMap<CustomIconId, CustomIcon>,

    /// All entries in the database, stored in a flat HashMap
    pub(crate) entries: HashMap<EntryId, Entry>,

    /// All groups in the database, stored in a flat HashMap
    pub(crate) groups: HashMap<GroupId, Group>,

    /// References to previously-deleted objects and their deletion times.
    pub deleted_objects: HashMap<Uuid, Option<NaiveDateTime>>,
}

impl Database {
    /// Create a new database with a single root group and no entries, groups, or attachments.
    ///
    /// The root group will be assigned a new random UUID.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::new_with_root_id(GroupId::new())
    }

    /// Create a new database with the given configuration and a single root group.
    ///
    /// The root group will be assigned a new random UUID.
    pub fn with_config(config: DatabaseConfig) -> Self {
        Self::with_data(config, GroupId::new())
    }

    /// Create a new database with the given group UUID
    pub fn new_with_root_id(root_id: GroupId) -> Self {
        let root = Group::with_id(root_id, None);

        let mut groups = HashMap::new();
        groups.insert(root_id, root);

        Database {
            config: DatabaseConfig::default(),
            meta: Meta::default(),
            root: root_id,
            attachments: HashMap::new(),
            custom_icons: HashMap::new(),
            entries: HashMap::new(),
            groups,
            deleted_objects: HashMap::new(),
        }
    }

    pub(crate) fn with_data(config: DatabaseConfig, root_id: GroupId) -> Self {
        let root = Group::with_id(root_id, None);

        let mut groups = HashMap::new();
        groups.insert(root_id, root);

        Database {
            config,
            meta: Meta::default(),
            root: root_id,
            attachments: HashMap::new(),
            custom_icons: HashMap::new(),
            entries: HashMap::new(),
            groups,
            deleted_objects: HashMap::new(),
        }
    }

    /// Get an immutable reference to the root group of the database.
    pub fn root(&self) -> GroupRef<'_> {
        GroupRef::new(self, self.root)
    }

    /// Get a mutable reference to the root group of the database.
    pub fn root_mut(&mut self) -> GroupMut<'_> {
        GroupMut::new(self, self.root)
    }

    /// Get an immutable reference to the recycle bin group, if it exists
    pub fn recycle_bin(&self) -> Option<GroupRef<'_>> {
        let recyclebin_id = self.meta.recyclebin_uuid.map(GroupId::from_uuid)?;
        self.group(recyclebin_id)
    }

    /// Get a mutable reference to the recycle bin group, if it exists
    pub fn recycle_bin_mut(&mut self) -> Option<GroupMut<'_>> {
        let recyclebin_id = self.meta.recyclebin_uuid.map(GroupId::from_uuid)?;
        self.group_mut(recyclebin_id)
    }

    /// Get the number of attachments in the database
    pub fn num_attachments(&self) -> usize {
        self.attachments.len()
    }

    /// Get the number of custom icons in the database
    pub fn num_custom_icons(&self) -> usize {
        self.custom_icons.len()
    }

    /// Get the number of entries in the database
    pub fn num_entries(&self) -> usize {
        self.entries.len()
    }

    /// Get the number of groups in the database, including the root group and the recycle bin (if it exists)
    pub fn num_groups(&self) -> usize {
        self.groups.len()
    }

    /// Iterate over all attachments with immutable access.
    pub fn iter_all_attachments(&self) -> impl Iterator<Item = AttachmentRef<'_>> + '_ {
        self.attachments
            .keys()
            .map(move |id| AttachmentRef::new(self, *id))
    }

    /// Iterate over all attachments with mutable access. The provided closure is
    /// called for each `AttachmentMut` and borrows are limited to the closure body.
    pub fn foreach_attachment_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(AttachmentMut<'_>),
    {
        let ids: Vec<AttachmentId> = self.attachments.keys().copied().collect();
        for id in ids {
            f(AttachmentMut::new(self, id));
        }
    }

    /// Iterate over all entries with immutable access.
    pub fn iter_all_entries(&self) -> impl Iterator<Item = EntryRef<'_>> + '_ {
        self.entries.keys().map(move |id| EntryRef::new(self, *id))
    }

    /// Iterate over all entries with mutable access. The provided closure is
    /// called for each `EntryMut` and borrows are limited to the closure body.
    pub fn foreach_entry_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(EntryMut<'_>),
    {
        let ids: Vec<EntryId> = self.entries.keys().copied().collect();
        for id in ids {
            f(EntryMut::new(self, id));
        }
    }

    /// Iterate over all custom icons with immutable access.
    pub fn iter_all_custom_icons(&self) -> impl Iterator<Item = CustomIconRef<'_>> + '_ {
        self.custom_icons
            .keys()
            .map(move |id| CustomIconRef::new(self, *id))
    }

    /// Iterate over all custom icons with mutable access. The provided closure is
    /// called for each `CustomIconMut` and borrows are limited to the closure body.
    pub fn foreach_custom_icon_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(CustomIconMut<'_>),
    {
        let ids: Vec<CustomIconId> = self.custom_icons.keys().copied().collect();
        for id in ids {
            f(CustomIconMut::new(self, id));
        }
    }

    /// Iterate over all groups with immutable access. This includes the root group and the recycle
    /// bin (if it exists).
    pub fn iter_all_groups(&self) -> impl Iterator<Item = GroupRef<'_>> + '_ {
        self.groups.keys().map(move |id| GroupRef::new(self, *id))
    }

    /// Iterate over all groups with mutable access. The provided closure is
    /// called for each `GroupMut` and borrows are limited to the closure body.
    pub fn foreach_group_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(GroupMut<'_>),
    {
        let ids: Vec<GroupId> = self.groups.keys().copied().collect();
        for id in ids {
            f(GroupMut::new(self, id));
        }
    }

    /// Get an immutable reference to the attachment with the given ID, if it exists
    pub fn attachment(&self, id: AttachmentId) -> Option<AttachmentRef<'_>> {
        self.attachments
            .contains_key(&id)
            .then(move || AttachmentRef::new(self, id))
    }

    /// Get a mutable reference to the attachment with the given ID, if it exists
    pub fn attachment_mut(&mut self, id: AttachmentId) -> Option<AttachmentMut<'_>> {
        self.attachments
            .contains_key(&id)
            .then(move || AttachmentMut::new(self, id))
    }

    /// Get an immutable reference to the custom icon with the given ID, if it exists
    pub fn custom_icon(&self, id: CustomIconId) -> Option<CustomIconRef<'_>> {
        self.custom_icons
            .contains_key(&id)
            .then(move || CustomIconRef::new(self, id))
    }

    /// Get a mutable reference to the custom icon with the given ID, if it exists
    pub fn custom_icon_mut(&mut self, id: CustomIconId) -> Option<CustomIconMut<'_>> {
        self.custom_icons
            .contains_key(&id)
            .then(move || CustomIconMut::new(self, id))
    }

    /// Get an immutable reference to the entry with the given ID, if it exists
    pub fn entry(&self, id: EntryId) -> Option<EntryRef<'_>> {
        self.entries
            .contains_key(&id)
            .then(move || EntryRef::new(self, id))
    }

    /// Get a mutable reference to the entry with the given ID, if it exists
    pub fn entry_mut(&mut self, id: EntryId) -> Option<EntryMut<'_>> {
        self.entries
            .contains_key(&id)
            .then(move || EntryMut::new(self, id))
    }

    /// Get an immutable reference to the group with the given ID, if it exists
    pub fn group(&self, id: GroupId) -> Option<GroupRef<'_>> {
        self.groups
            .contains_key(&id)
            .then(move || GroupRef::new(self, id))
    }

    /// Get a mutable reference to the group with the given ID, if it exists
    pub fn group_mut(&mut self, id: GroupId) -> Option<GroupMut<'_>> {
        self.groups
            .contains_key(&id)
            .then(move || GroupMut::new(self, id))
    }
}

// Polymux: attachment helpers. The pool's back-references are empty after a parse, so these
// work from what the entries themselves list.
impl Database {
    /// An entry's attachments as (name, data), in the order the entry lists them.
    pub fn attachment_data(&self, entry: &Entry) -> Vec<(String, Value<Vec<u8>>)> {
        entry
            .attachments
            .iter()
            .filter_map(|(name, id)| {
                self.attachments
                    .get(id)
                    .map(|attachment| (name.clone(), attachment.data.clone()))
            })
            .collect()
    }

    fn referenced_attachments(&self) -> std::collections::HashSet<AttachmentId> {
        let mut used = std::collections::HashSet::new();
        for entry in self.entries.values() {
            used.extend(entry.attachments.values().copied());
            if let Some(history) = &entry.history {
                for version in &history.entries {
                    used.extend(version.attachments.values().copied());
                }
            }
        }
        used
    }

    fn drop_unreferenced(&mut self, candidates: Vec<AttachmentId>) {
        let used = self.referenced_attachments();
        for id in candidates {
            if !used.contains(&id) {
                self.attachments.remove(&id);
            }
        }
    }

    fn pool_attachment(
        &mut self,
        owner: EntryId,
        version: Option<usize>,
        data: Value<Vec<u8>>,
    ) -> AttachmentId {
        let id = AttachmentId::next_free(self);
        let entries = std::collections::HashSet::from([(owner, version)]);
        self.attachments
            .insert(id, Attachment { id, entries, data });
        id
    }

    /// Makes `data` the live attachments of an entry, in that order, dropping the ones it had.
    pub fn replace_attachments(&mut self, id: EntryId, data: Vec<(String, Value<Vec<u8>>)>) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let old: Vec<AttachmentId> = entry.attachments.values().copied().collect();
        let mut added = indexmap::IndexMap::new();
        for (name, value) in data {
            let attachment = self.pool_attachment(id, None, value);
            added.insert(name, attachment);
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.attachments = added;
        }
        self.drop_unreferenced(old);
    }

    /// Makes `versions` an entry's history, in file order, each version with attachments of
    /// its own from the data given, and drops the attachments the old history held.
    pub fn replace_history(
        &mut self,
        id: EntryId,
        versions: Vec<(Entry, Vec<(String, Value<Vec<u8>>)>)>,
    ) {
        let old: Vec<AttachmentId> = self
            .entries
            .get(&id)
            .and_then(|entry| entry.history.as_ref())
            .map(|history| {
                history
                    .entries
                    .iter()
                    .flat_map(|version| version.attachments.values().copied())
                    .collect()
            })
            .unwrap_or_default();
        let mut entries = Vec::with_capacity(versions.len());
        for (index, (mut version, data)) in versions.into_iter().enumerate() {
            version.history = None;
            let mut listed = indexmap::IndexMap::new();
            for (name, value) in data {
                let attachment = self.pool_attachment(id, Some(index), value);
                listed.insert(name, attachment);
            }
            version.attachments = listed;
            entries.push(version);
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.history = Some(History { entries });
        }
        self.drop_unreferenced(old);
    }

    /// Whether anything in the database can only be written in KDBX 4.1: group tags, a previous
    /// parent group, an entry that opted out of quality checks, custom data or icon timestamps
    /// and icon names.
    pub(crate) fn requires_kdbx41(&self) -> bool {
        let stamped = |items: &HashMap<String, CustomDataItem>| {
            items
                .values()
                .any(|item| item.last_modification_time.is_some())
        };
        let newer = |entry: &Entry| {
            entry.previous_parent_group.is_some()
                || entry.quality_check.is_some()
                || stamped(&entry.custom_data)
        };
        stamped(&self.meta.custom_data)
            || self
                .custom_icons
                .values()
                .any(|icon| icon.name.is_some() || icon.last_modification_time.is_some())
            || self.groups.values().any(|group| {
                group.previous_parent_group.is_some()
                    || !group.tags.is_empty()
                    || stamped(&group.custom_data)
            })
            || self.entries.values().any(|entry| {
                newer(entry)
                    || entry
                        .history
                        .as_ref()
                        .is_some_and(|history| history.entries.iter().any(newer))
            })
    }

    /// Numbers the pool 0..n, which is where a saved file finds an attachment: a gap would
    /// point every later reference at the wrong binary.
    pub(crate) fn compact_attachments(&mut self) {
        let mut ids: Vec<AttachmentId> = self.attachments.keys().copied().collect();
        ids.sort_by_key(|id| id.id());
        if ids.iter().enumerate().all(|(at, id)| id.id() == at) {
            return;
        }
        let map: HashMap<AttachmentId, AttachmentId> = ids
            .iter()
            .enumerate()
            .map(|(at, id)| (*id, AttachmentId::new(at)))
            .collect();
        self.attachments = std::mem::take(&mut self.attachments)
            .into_iter()
            .map(|(id, mut attachment)| {
                let next = map[&id];
                attachment.id = next;
                (next, attachment)
            })
            .collect();
        let renumber = |listed: &mut indexmap::IndexMap<String, AttachmentId>| {
            for id in listed.values_mut() {
                if let Some(next) = map.get(id) {
                    *id = *next;
                }
            }
        };
        for entry in self.entries.values_mut() {
            renumber(&mut entry.attachments);
            if let Some(history) = &mut entry.history {
                for version in &mut history.entries {
                    renumber(&mut version.attachments);
                }
            }
        }
    }
}
