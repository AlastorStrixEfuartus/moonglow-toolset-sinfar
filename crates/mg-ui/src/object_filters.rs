//! Editor-only Outliner choices. Live indices follow GIT edits. On disk we
//! identify an instance by its kind, blueprint, tag and placement, never by
//! an index that another object could inherit after an external edit.
use crate::{Moonglow, tree::Placed};
use mg_area::ObjectKind;
use mg_core::{ResRef, ResType};
use mg_gff::{Struct, Value};
use mg_resman::ResKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Flags {
    pub hidden: bool,
    pub unselectable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Toggle {
    Eye,
    Cursor,
}

impl Toggle {
    pub(crate) fn restricted(self, flags: Flags) -> bool {
        match self {
            Self::Eye => flags.hidden,
            Self::Cursor => flags.unselectable,
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct Filters {
    pub objects: BTreeMap<Placed, Flags>,
    unreadable: Option<PathBuf>,
    pub changed: bool,
}

impl Filters {
    pub(crate) fn flags(&self, key: Placed) -> Flags {
        self.objects.get(&key).copied().unwrap_or_default()
    }

    pub(crate) fn apply(&self, model: &mut mg_area::AreaModel) {
        for o in &mut model.objects {
            let flags = self.flags((o.kind, o.index));
            o.editor_hidden = flags.hidden;
            o.editor_unselectable = flags.unselectable;
        }
    }
}

pub(crate) fn allowed(app: &Moonglow, area: ResRef, key: Placed) -> bool {
    !app.object_filters.get(&area).is_some_and(|f| f.objects.contains_key(&key))
}

#[derive(Debug, Hash, Eq, PartialEq, Serialize, Deserialize)]
struct Instance {
    list: String,
    template: String,
    tag: Vec<u8>,
    position: [u32; 3],
}

impl Instance {
    fn new(kind: ObjectKind, s: &Struct) -> Self {
        Self {
            list: kind.list().into(),
            template: s.resref("TemplateResRef").map(|r| r.to_string()).unwrap_or_default(),
            tag: s.string("Tag").unwrap_or_default().into(),
            position: mg_rules::placement::position_fields(kind).map(|name| match s.get(name) {
                Some(Value::Float(f)) => f.to_bits(),
                Some(Value::Double(f)) => (*f as f32).to_bits(),
                _ => 0,
            }),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    object: Instance,
    flags: Flags,
}

fn locations(root: &Struct, entries: &[Entry]) -> HashMap<Instance, Option<Placed>> {
    let mut found = HashMap::new();
    for kind in ObjectKind::ALL {
        if !entries.iter().any(|e| e.object.list == kind.list()) {
            continue;
        }
        for (i, s) in root.list(kind.list()).unwrap_or_default().iter().enumerate() {
            found
                .entry(Instance::new(kind, s))
                .and_modify(|at| *at = None)
                .or_insert(Some((kind, i)));
        }
    }
    found
}

fn restore(root: &Struct, entries: &[Entry]) -> BTreeMap<Placed, Flags> {
    let found = locations(root, entries);
    entries
        .iter()
        .filter_map(|entry| {
            let key = found.get(&entry.object).copied().flatten()?;
            (entry.flags != Flags::default()).then_some((key, entry.flags))
        })
        .collect()
}

fn file(app: &Moonglow, area: ResRef) -> Option<PathBuf> {
    let dir = app.open_tabs_dir.as_ref()?.join("outliner");
    let folder = mg_module::locks::file(&dir, &app.module_path()?).with_extension("");
    let name = mg_core::sha1::hex(area.to_string().as_bytes());
    Some(folder.join(format!("area-{name}.json")))
}

pub(crate) fn prepare(app: &mut Moonglow, area: ResRef) {
    if app.object_filters.contains_key(&area) {
        return;
    }
    let mut filters = Filters::default();
    if let Some(path) = file(app, area) {
        let read = std::fs::read(&path)
            .and_then(|bytes| Ok(serde_json::from_slice::<Vec<Entry>>(&bytes)?));
        match read {
            Ok(entries) => {
                let Some(ws) = app.ws.as_mut() else { return };
                let Ok(doc) = ws.doc(&ResKey::new(area, ResType::GIT)) else { return };
                filters.objects = restore(&doc.root, &entries);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                app.log.warn(format!(
                    "Outliner settings kept for this session only. {}: {e}",
                    path.display()
                ));
                filters.unreadable = Some(path);
            }
        }
    }
    app.object_filters.insert(area, filters);
}

/// Set a single column to the same value for a selection or a sweep.
/// Crossing an already painted row a second time has no effect.
pub(crate) fn set(
    app: &mut Moonglow,
    area: ResRef,
    keys: impl IntoIterator<Item = Placed>,
    column: Toggle,
    restricted: bool,
) -> bool {
    let Some(filters) = app.object_filters.get_mut(&area) else { return false };
    let mut changed = false;
    for key in keys {
        let mut flags = filters.flags(key);
        if column.restricted(flags) == restricted {
            continue;
        }
        match column {
            Toggle::Eye => flags.hidden = restricted,
            Toggle::Cursor => flags.unselectable = restricted,
        }
        if flags == Flags::default() {
            filters.objects.remove(&key);
        } else {
            filters.objects.insert(key, flags);
        }
        changed = true;
    }
    if changed {
        filters.changed = true;
        if let Some(view) = app.area_views.get_mut(&area) {
            view.apply_filters(filters);
        }
    }
    changed
}

/// Count the GIT lists themselves, including closed kinds and offscreen rows.
pub(crate) fn set_all(app: &mut Moonglow, area: ResRef, column: Toggle, restricted: bool) {
    let Some(ws) = app.ws.as_mut() else { return };
    let Ok(doc) = ws.doc(&ResKey::new(area, ResType::GIT)) else { return };
    let counts =
        ObjectKind::ALL.map(|kind| (kind, doc.root.list(kind.list()).map_or(0, |v| v.len())));
    let keys = counts.into_iter().flat_map(|(kind, n)| (0..n).map(move |i| (kind, i)));
    if set(app, area, keys, column, restricted) {
        save(app, area);
    }
}

pub(crate) fn save(app: &mut Moonglow, area: ResRef) {
    let Some(path) = file(app, area) else { return };
    let Some(filters) = app.object_filters.get_mut(&area) else { return };
    if filters.unreadable.as_ref() == Some(&path) {
        return;
    }
    let Some(ws) = app.ws.as_mut() else { return };
    let Ok(doc) = ws.doc(&ResKey::new(area, ResType::GIT)) else { return };
    let mut entries: Vec<_> = filters
        .objects
        .iter()
        .filter_map(|(&(kind, i), &flags)| {
            let s = doc.root.list(kind.list())?.get(i)?;
            Some(Entry { object: Instance::new(kind, s), flags })
        })
        .collect();
    // If two instances are indistinguishable now, do not persist a rule
    // that might attach to the wrong one after the other is deleted.
    let found = locations(&doc.root, &entries);
    entries.retain(|e| found.get(&e.object).is_some_and(Option::is_some));
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap())?;
        mg_module::write_replacing(&path, &serde_json::to_vec_pretty(&entries)?)
    };
    match write() {
        Ok(()) => filters.changed = false,
        Err(e) => app.log.warn(format!("Could not save Outliner settings for {area}: {e}")),
    }
}

pub(crate) fn saved(app: &mut Moonglow) {
    // Refresh identities on save, including Save As and a first save.
    let areas: Vec<_> = app
        .object_filters
        .iter()
        .filter(|(_, f)| f.changed || !f.objects.is_empty())
        .map(|(&area, _)| area)
        .collect();
    for area in areas {
        save(app, area);
    }
}
