use super::controls::{
    button, format_time, help, label, plural, progress, push_more_help, section,
};
use super::refresh::skipped;
use super::settle::image_key;
use super::state::{CatalogDoubts, Look, PanelState, SyncWork, UnsettledState};
use super::{
    CREATED, CTRL_MORE_LINKS, CTRL_REFRESH, DROP_LINK, KEEP_LINK, KEEP_LIST, LINK, MAX_SHOWN_LINKS,
    NOT_CREATED, RETIRE_LIST, SEND, VERB_ABANDON, VERB_LOOK, VERB_RECORD, VERB_REPLACED,
};
use crate::collections::{Refreshed, Unlinked};
use crate::galleries::show;
use crate::plan;
use contract::{Creation, SendKind, Sending};
use rawmakase_extension::protocol::controls::Control;
use std::collections::BTreeMap;

const MAX_SHOWN_UNSETTLED: usize = 10;
const MAX_SHOWN_IMAGES: usize = 20;
/// The app refuses a panel of more than 1000 controls, hidden ones included.
const MAX_SHOWN_CREATIONS: usize = 50;
const MAX_SHOWN_DOUBTS: usize = 50;
/// The most photos or galleries a list in the panel names.
const MAX_ROWS: usize = 50;
const MAX_NAMES: usize = 10;

pub(super) fn controls(state: &PanelState) -> Vec<Control> {
    let mut sync = Vec::new();
    let busy = state.busy_sending();
    if !state.record.all_settled() {
        sync.push(unconfirmed_sends(state));
    }
    if let Err(why) = &state.record.creations
        && matches!(state.record.unsettled, UnsettledState::Known(_))
    {
        sync.push(help(&format!(
            "Couldn't read which galleries are unconfirmed: {why}"
        )));
    }
    let pending = state.record.creations.as_deref().unwrap_or_default();
    if !pending.is_empty() {
        sync.push(unconfirmed_galleries(state, pending, busy));
    }
    let has_doubts = state
        .doubts
        .as_ref()
        .is_some_and(|d| !d.lists.is_empty() || !d.links.is_empty());
    if has_doubts || matches!(state.sync_error, Some((SyncWork::Doubt, _))) {
        sync.push(doubts_section(state, busy));
    }
    match &state.refreshed {
        Some(Ok(done)) => sync.extend(refreshed_controls(state, done, busy)),
        Some(Err(why)) => {
            push_work(state, SyncWork::Link, &mut sync);
            sync.push(help(why));
        }
        None => push_work(state, SyncWork::Link, &mut sync),
    }
    sync.push(button(CTRL_REFRESH, "Refresh", state.refreshing));
    if state.refreshing {
        sync.push(progress());
    }
    sync.push(help(if state.refreshing {
        "Close Preferences and it goes ahead."
    } else {
        "Lists what changed in the Library's collections under SmugMug. Then select Needs publishing and Needs republishing there, and export with Sync galleries."
    }));
    sync
}

fn push_work(state: &PanelState, which: SyncWork, out: &mut Vec<Control>) {
    if state.deciding == Some(which) {
        out.push(progress());
    }
    if let Some((w, why)) = &state.sync_error
        && *w == which
    {
        out.push(help(why));
    }
}

fn unconfirmed_sends(state: &PanelState) -> Control {
    let mut out = Vec::new();
    match &state.record.unsettled {
        UnsettledState::Unknown(why) => {
            out.push(label(
                "Pending",
                "Unknown — couldn't read unconfirmed sends",
            ));
            out.push(help(why));
        }
        UnsettledState::Known(list) => {
            let n = list.len();
            out.push(label(
                "Pending",
                &format!("{n} unconfirmed {}", plural(n, "send", "sends")),
            ));
            out.push(help(
                "SmugMug never confirmed these, so nothing more is sent for their photos until you say what happened. Look on SmugMug, check the page, then choose.",
            ));
            for sending in list.iter().take(MAX_SHOWN_UNSETTLED) {
                send_controls(
                    sending,
                    state.looks.get(&sending.id),
                    state.deciding.is_some(),
                    &mut out,
                );
            }
            push_more_help(&mut out, n, MAX_SHOWN_UNSETTLED);
        }
    }
    push_work(state, SyncWork::Send, &mut out);
    section("Unconfirmed sends", out)
}

fn send_controls(sending: &Sending, look: Option<&Look>, busy: bool, out: &mut Vec<Control>) {
    let send_button = |verb: &str, key: &str, title: &str| {
        button(&format!("{verb}{SEND}{}{key}", sending.id), title, busy)
    };
    let kind = match sending.what {
        SendKind::Upload => "Upload",
        SendKind::Replace { .. } => "Replacement",
    };
    let gallery = sending.gallery.as_ref().unwrap_or(&sending.album);
    let time = format_time(sending.started);
    let file = &sending.file_name;
    out.push(label(kind, &format!("{gallery} · {file} · {time}")));
    if let Some(link) = &sending.link {
        out.push(label("Page", link));
    } else if let SendKind::Replace { image, .. } = &sending.what {
        out.push(label("Image", image));
    }
    out.push(send_button(VERB_LOOK, "", "Look on SmugMug"));
    let Some(look) = look else { return };

    out.push(help(&look.says));
    match sending.what {
        SendKind::Upload => {
            for (image, free) in look.images.iter().take(MAX_SHOWN_IMAGES) {
                let page = image.url.as_ref().unwrap_or(&image.uri);
                out.push(label("Image", page));
                out.push(if *free {
                    send_button(VERB_RECORD, &format!("-{}", image_key(image)), "This is it")
                } else {
                    help("Already recorded for another photo or gallery.")
                });
            }
            push_more_help(out, look.images.len(), MAX_SHOWN_IMAGES);
            out.push(help(
                "Open the gallery and check first. If the photo did arrive, sending it again can publish it twice.",
            ));
            out.push(send_button(
                VERB_ABANDON,
                "",
                "It isn't there, allow sending again",
            ));
        }
        SendKind::Replace { .. } => {
            out.push(help(
                "Open the photo's page and check which version it shows first.",
            ));
            out.push(send_button(VERB_REPLACED, "", "The new version is there"));
            out.push(send_button(
                VERB_ABANDON,
                "",
                "It wasn't replaced, allow sending again",
            ));
        }
    }
}

fn unconfirmed_galleries(state: &PanelState, pending: &[Creation], busy: bool) -> Control {
    let mut out = vec![help(
        "SmugMug never confirmed creating these. Look for them on your site first: after you say it isn't there, the next export creates it once more. If it is there, refresh afterwards and link it.",
    )];
    for creation in pending.iter().take(MAX_SHOWN_CREATIONS) {
        let what = if creation.folder { "Folder" } else { "Gallery" };
        let time = format_time(creation.started);
        out.push(label(what, &format!("{} · {time}", creation.shown)));
        let id = creation.id;
        out.push(button(&format!("{CREATED}{id}"), "It's there", busy));
        out.push(button(
            &format!("{NOT_CREATED}{id}"),
            "It isn't there",
            busy,
        ));
    }
    push_more_help(&mut out, pending.len(), MAX_SHOWN_CREATIONS);
    push_work(state, SyncWork::Creation, &mut out);
    section("Unconfirmed galleries", out)
}

fn doubts_section(state: &PanelState, busy: bool) -> Control {
    let empty = CatalogDoubts::default();
    let doubts = state.doubts.as_ref().unwrap_or(&empty);
    let mut items = Vec::new();
    for d in doubts.lists.iter().take(MAX_SHOWN_DOUBTS) {
        items.push(label("List", &plan::list_doubt_text(d)));
        if d.in_root {
            items.push(button(
                &format!("{KEEP_LIST}{}", d.collection),
                "It's still the list",
                busy,
            ));
        }
        items.push(button(
            &format!("{RETIRE_LIST}{}", d.collection),
            "It's my own collection",
            busy,
        ));
    }
    let rest = MAX_SHOWN_DOUBTS.saturating_sub(doubts.lists.len());
    for d in doubts.links.iter().take(rest) {
        let text = if d.current_kind == "collection" {
            format!(
                "{} used to be {}. Nothing is sent for it until you choose.",
                d.current_name, d.gallery
            )
        } else {
            format!(
                "{} (was {}) is no longer a collection.",
                d.current_name, d.gallery
            )
        };
        items.push(label("Gallery", &text));
        if d.current_kind == "collection" {
            items.push(button(
                &format!("{KEEP_LINK}{}", d.collection),
                &format!("Still {}", d.gallery),
                busy,
            ));
        }
        items.push(button(
            &format!("{DROP_LINK}{}", d.collection),
            "Something else",
            busy,
        ));
    }
    let total = doubts.lists.len() + doubts.links.len();
    push_more_help(&mut items, total, MAX_SHOWN_DOUBTS);
    push_work(state, SyncWork::Doubt, &mut items);
    section("Collections to confirm", items)
}

/// What waits for an export, and what the last refresh did. The app gives the
/// labels on the left little room, so gallery names go on the right.
fn refreshed_controls(state: &PanelState, done: &Refreshed, busy: bool) -> Vec<Control> {
    let mut out = Vec::new();
    let mut row = |title: &str, total: String, lines: Vec<String>| {
        let more = lines.len().saturating_sub(MAX_ROWS);
        let mut text = std::iter::once(total)
            .chain(lines.into_iter().take(MAX_ROWS))
            .collect::<Vec<_>>();
        if more > 0 {
            text.push(format!("and {more} more"));
        }
        out.push(label(title, &text.join("\n")));
    };
    let photos = |n: usize| format!("{n} {}", plural(n, "photo", "photos"));
    let by_gallery = |list: &BTreeMap<String, Vec<String>>| {
        let total = photos(list.values().map(Vec::len).sum());
        let line = |(gallery, names): (&String, &Vec<String>)| {
            let new = if done.create.contains(gallery) {
                " (new, unlisted)"
            } else {
                ""
            };
            format!("{gallery}{new}: {}", named(names))
        };
        (total, list.iter().map(line).collect::<Vec<_>>())
    };

    let (total, lines) = by_gallery(&done.publish);
    row("To publish", total, lines);
    let edited = done
        .edited
        .iter()
        .map(|(photo, galleries)| format!("{photo}: {}", named(galleries)));
    row("To republish", photos(done.edited.len()), edited.collect());
    if done.aside > 0 {
        let note = "Held back from new Sync uploads. To publish one, add it to Needs publishing.";
        row(plan::NEVER, photos(done.aside), vec![note.into()]);
    }
    if done.ignored > 0 {
        let note = "Already missing from a gallery when syncing began, so left that way. Nothing to do. To send one, add it to Needs publishing.";
        row("Old gaps", photos(done.ignored), vec![note.into()]);
    }
    if !done.link_doubts.is_empty() {
        row(
            "In doubt",
            format!("{} left out", done.link_doubts.len()),
            done.link_doubts.clone(),
        );
    }
    if !done.duplicate_lists.is_empty() {
        let n = done.duplicate_lists.len();
        let total = format!("{n} duplicate {}", plural(n, "list", "lists"));
        row("Lists", total, done.duplicate_lists.clone());
    }
    if !done.blocked_lists.is_empty() {
        let n = done.blocked_lists.len();
        let total = format!("{n} blocked {}", plural(n, "collection", "collections"));
        row("Blocked", total, done.blocked_lists.clone());
    }
    if !done.added.is_empty() {
        let (total, lines) = by_gallery(&done.added);
        row("Added", total, lines);
    }
    let skipped = skipped(done);
    if !skipped.is_empty() {
        row("Skipped", skipped.join("\n"), done.blocked.clone());
    }
    unlinked_controls(&done.unlinked, state.links_from, busy, &mut out);
    push_work(state, SyncWork::Link, &mut out);
    if done.at > 0 {
        out.push(label("Refreshed", &format_time(done.at)));
    }
    out
}

fn unlinked_controls(unlinked: &[Unlinked], links_from: usize, busy: bool, out: &mut Vec<Control>) {
    // Linking some can leave none on the last page.
    let count = unlinked.len();
    let from = if links_from < count { links_from } else { 0 };
    for found in unlinked.iter().skip(from).take(MAX_SHOWN_LINKS) {
        let gallery = show(&found.path);
        out.push(label(
            "Same name",
            &format!(
                "SmugMug already has a gallery {gallery}, which is {}. Nothing is published there unless you link it.\n{}",
                found.privacy, found.url
            ),
        ));
        let id = format!("{LINK}{}", found.collection);
        out.push(button(&id, "Link to this gallery", busy));
    }
    if count > MAX_SHOWN_LINKS {
        let last = count.min(from + MAX_SHOWN_LINKS);
        let shown = format!("{}–{last} of {count} galleries to link", from + 1);
        out.push(label("Same name", &shown));
        out.push(button(CTRL_MORE_LINKS, "Show others", false));
    }
}

fn named(names: &[String]) -> String {
    let mut text = names[..names.len().min(MAX_NAMES)].join(", ");
    if names.len() > MAX_NAMES {
        text += &format!(" and {} more", names.len() - MAX_NAMES);
    }
    text
}
