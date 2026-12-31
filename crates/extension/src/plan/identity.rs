//! Collection paths, list and link identity checks, and doubt reporting.
use super::{NEVER, OWN, Photos, ROOT};
use crate::galleries::show;
use contract::{CatalogView, CollectionEntry, OwnList};
use std::collections::{BTreeMap, BTreeSet};

/// An active own list whose id exists, but not as a collection with its
/// remembered name directly in the SmugMug set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListDoubt {
    pub(crate) collection: i64,
    pub(crate) role: String,
    pub(crate) seen: String,
    pub(crate) current_name: String,
    pub(crate) current_parent: Option<i64>,
    pub(crate) current_kind: String,
    pub(crate) in_root: bool,
}

/// A linked collection whose id exists, but was renamed without keeping at
/// least half of its gallery's published photos in the catalog (or is no
/// longer a collection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkDoubt {
    pub(crate) collection: i64,
    pub(crate) album: String,
    pub(crate) photos: Photos,
    pub(crate) gallery: String,
    pub(crate) seen: String,
    pub(crate) current_name: String,
    pub(crate) current_parent: Option<i64>,
    pub(crate) current_kind: String,
}

/// Whether an active remembered own list is still itself.
pub(super) fn list_is_itself(view: &CatalogView, id: i64, list: &OwnList) -> bool {
    view.collections.get(&id).is_some_and(|c| {
        c.kind == "collection"
            && c.name == list.seen
            && c.parent
                .and_then(|p| view.collections.get(&p))
                .is_some_and(is_root)
    })
}

/// Whether a remembered link is still itself (when its collection exists).
pub(super) fn link_is_itself(view: &CatalogView, id: i64, album: &str) -> bool {
    let Some(c) = view.collections.get(&id) else {
        return false;
    };
    if c.kind != "collection" {
        return false;
    }
    if view.remembered.link_names.get(&id).map(String::as_str) == Some(c.name.as_str()) {
        return true;
    }
    let Some(gallery) = view.galleries.iter().find(|g| g.album == album) else {
        return false;
    };
    let total = gallery.images.len();
    if total == 0 {
        return false;
    }
    let members = view.members.get(&id);
    let present = gallery
        .images
        .keys()
        .filter(|p| members.is_some_and(|m| m.contains(p)))
        .count();
    present * 2 >= total
}

/// Active own lists that currently exist in the catalog but are in doubt.
pub(crate) fn list_doubts(view: &CatalogView) -> Vec<ListDoubt> {
    let mut out = Vec::new();
    for (&id, list) in &view.remembered.lists {
        if !list.active {
            continue;
        }
        let Some(c) = view.collections.get(&id) else {
            continue;
        };
        if list_is_itself(view, id, list) {
            continue;
        }
        let in_root = c.kind == "collection"
            && c.parent
                .and_then(|p| view.collections.get(&p))
                .is_some_and(is_root);
        out.push(ListDoubt {
            collection: id,
            role: list.name.clone(),
            seen: list.seen.clone(),
            current_name: c.name.clone(),
            current_parent: c.parent,
            current_kind: c.kind.clone(),
            in_root,
        });
    }
    out
}

/// Linked collections that currently exist in the catalog but are in doubt.
pub(crate) fn link_doubts(view: &CatalogView) -> Vec<LinkDoubt> {
    let mut out = Vec::new();
    for (&id, album) in &view.remembered.links {
        let Some(c) = view.collections.get(&id) else {
            continue;
        };
        if link_is_itself(view, id, album) {
            continue;
        }
        let seen = view
            .remembered
            .link_names
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let gallery = view
            .galleries
            .iter()
            .find(|g| g.album == *album)
            .and_then(|g| g.path.as_deref())
            .map(show)
            .filter(|s| !s.is_empty())
            .or_else(|| (!seen.is_empty()).then(|| seen.clone()))
            .unwrap_or_else(|| "the gallery".into());
        out.push(LinkDoubt {
            collection: id,
            album: album.clone(),
            photos: view.members.get(&id).cloned().unwrap_or_default(),
            gallery,
            seen,
            current_name: c.name.clone(),
            current_parent: c.parent,
            current_kind: c.kind.clone(),
        });
    }
    out
}

/// Short description of why a list is in doubt.
pub(crate) fn list_doubt_text(d: &ListDoubt) -> String {
    if d.in_root {
        format!("{} is now called {}.", d.seen, d.current_name)
    } else if d.current_kind == "collection" && d.current_name == d.seen {
        format!("{} was moved out of the SmugMug set.", d.seen)
    } else if d.current_kind == "collection" {
        format!(
            "{} is now called {} outside the SmugMug set.",
            d.seen, d.current_name
        )
    } else {
        format!("{} is no longer a collection.", d.seen)
    }
}

/// Plain message explaining why Refresh or Sync stopped for list doubts.
pub(crate) fn list_doubt_message(doubts: &[ListDoubt]) -> String {
    let Some(first) = doubts.first() else {
        return String::new();
    };
    let action = if first.in_root {
        "Rename it back"
    } else if first.current_kind == "collection" && first.current_name == first.seen {
        "Move it back"
    } else if first.current_kind == "collection" {
        "Move and rename it back"
    } else {
        "Put it back"
    };
    let head = format!(
        "{} {action}, or choose what it is in Preferences > Extensions > SmugMug.",
        list_doubt_text(first)
    );
    if doubts.len() > 1 {
        format!("{head} ({} more lists to confirm.)", doubts.len() - 1)
    } else {
        head
    }
}

/// Every existing active collection id for the plugin's `name` list that is itself.
pub(super) fn active_lists(view: &CatalogView, name: &str) -> Vec<i64> {
    view.remembered
        .lists
        .iter()
        .filter(|(id, list)| list.active && list.name == name && list_is_itself(view, **id, list))
        .map(|(&id, _)| id)
        .collect()
}

/// The plugin's own list for role `name`, chosen as current.
/// Prefers one still named `name`, then the newest id.
pub(crate) fn own_list(view: &CatalogView, name: &str) -> Option<i64> {
    let mut lists = active_lists(view, name);
    if lists.is_empty() {
        return None;
    }
    lists
        .iter()
        .copied()
        .filter(|id| view.collections.get(id).is_some_and(|c| c.name == name))
        .max()
        .or_else(|| lists.pop())
}

/// The Never published list the person made again after deleting the plugin's.
/// Nothing else can be meant by that name there.
pub(crate) fn remade_never(view: &CatalogView) -> Option<i64> {
    let known = &view.remembered;
    if !known.known || !active_lists(view, NEVER).is_empty() {
        return None;
    }
    let taken = |id| known.lists.contains_key(id) || known.links.contains_key(id);
    let remade = view.collections.iter().find(|(id, c)| {
        let parent = c.parent.and_then(|p| view.collections.get(&p));
        let there = c.name == NEVER && parent.is_some_and(is_root);
        c.kind == "collection" && there && !taken(id)
    });
    remade.map(|(&id, _)| id)
}

/// Plugin lists that currently exist more than once in the catalog.
pub(crate) fn duplicate_lists(view: &CatalogView) -> Vec<(String, Vec<String>)> {
    let mut dups = Vec::new();
    for name in OWN {
        let ids = active_lists(view, name);
        if ids.len() > 1 {
            let names = ids
                .into_iter()
                .filter_map(|id| view.collections.get(&id).map(|c| c.name.clone()))
                .collect();
            dups.push((name.to_owned(), names));
        }
    }
    dups
}

/// Collections under the SmugMug set whose id belonged to an earlier retired
/// plugin list, so nothing is published from them silently.
pub(crate) fn blocked_lists(view: &CatalogView) -> Vec<(i64, Vec<String>, String)> {
    let mut blocked = Vec::new();
    for (&id, list) in &view.remembered.lists {
        if list.active {
            continue;
        }
        if let Some(path) = collection_path(view, id) {
            blocked.push((id, path, list.name.clone()));
        }
    }
    blocked
}

/// Collections that came back after their gallery got another one.
pub(crate) fn replaced(view: &CatalogView) -> Vec<Vec<String>> {
    let known = &view.remembered;
    let former = known
        .former
        .keys()
        .filter(|id| !known.lists.contains_key(id));
    former.filter_map(|&id| collection_path(view, id)).collect()
}

fn is_root(c: &CollectionEntry) -> bool {
    c.kind == "set" && c.parent.is_none() && c.name == ROOT
}

fn collection_path(view: &CatalogView, id: i64) -> Option<Vec<String>> {
    let collection = view.collections.get(&id)?;
    if collection.kind != "collection" {
        return None;
    }
    let mut path = vec![collection.name.clone()];
    let mut parent = collection.parent;
    while let Some(set) = parent.and_then(|id| view.collections.get(&id)) {
        if is_root(set) {
            path.reverse();
            return Some(path);
        }
        if path.len() > view.collections.len() {
            break;
        }
        path.push(set.name.clone());
        parent = set.parent;
    }
    None
}

pub(super) fn places(
    view: &CatalogView,
    doubted_cols: &BTreeSet<i64>,
) -> BTreeMap<i64, Vec<String>> {
    let mut places = BTreeMap::new();
    let known = &view.remembered;
    for &id in view.collections.keys() {
        let not_its =
            known.lists.contains_key(&id) || (known.former.contains_key(&id) && !known.restored);
        if not_its || doubted_cols.contains(&id) {
            continue;
        }
        let Some(path) = collection_path(view, id) else {
            continue;
        };
        let reserved = path.len() == 1 && OWN.contains(&path[0].as_str());
        if !reserved || view.remembered.links.contains_key(&id) {
            places.insert(id, path);
        }
    }
    places
}
