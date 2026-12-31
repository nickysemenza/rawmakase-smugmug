use super::controls::{button_control, format_time, help_control, label_control, plural};
use super::refresh::skipped;
use super::settle::image_key;
use super::state::Look;
use super::{
    CTRL_MORE_LINKS, LINK, MAX_SHOWN_IMAGES, MAX_SHOWN_LINKS, SEND, VERB_ABANDON, VERB_LOOK,
    VERB_RECORD, VERB_REPLACED,
};
use crate::collections::Refreshed;
use crate::galleries::show;
use crate::plan;
use contract::{SendKind, Sending};
use rawmakase_extension::protocol::controls::Control;
use std::collections::BTreeMap;

/// The most photos or galleries a list in the panel names.
const MAX_ROWS: usize = 50;
const MAX_NAMES: usize = 10;

/// What waits for an export, and what the last refresh did. The app gives the
/// labels on the left little room, so gallery names go on the right.
pub(super) fn refreshed_controls(done: &Refreshed, links_from: usize, busy: bool) -> Vec<Control> {
    let mut out = Vec::new();
    let mut row = |label: &str, total: String, lines: Vec<String>| {
        let more = lines.len().saturating_sub(MAX_ROWS);
        let mut text = std::iter::once(total)
            .chain(lines.into_iter().take(MAX_ROWS))
            .collect::<Vec<_>>();
        if more > 0 {
            text.push(format!("and {more} more"));
        }
        out.push(label_control(label, &text.join("\n")));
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
    let edited = done.edited.iter();
    let edited = edited.map(|(photo, galleries)| format!("{photo}: {}", named(galleries)));
    row("To republish", photos(done.edited.len()), edited.collect());
    if done.aside > 0 {
        let help = "Held back from new Sync uploads. To publish one, add it to Needs publishing.";
        row(plan::NEVER, photos(done.aside), vec![help.into()]);
    }
    if done.ignored > 0 {
        let help = "Already missing from a gallery when syncing began, so left that way. Nothing to do. To send one, add it to Needs publishing.";
        row("Old gaps", photos(done.ignored), vec![help.into()]);
    }
    if !done.link_doubts.is_empty() {
        let total = format!("{} left out", done.link_doubts.len(),);
        row("In doubt", total, done.link_doubts.clone());
    }
    if !done.duplicate_lists.is_empty() {
        let total = format!(
            "{} duplicate {}",
            done.duplicate_lists.len(),
            plural(done.duplicate_lists.len(), "list", "lists")
        );
        row("Lists", total, done.duplicate_lists.clone());
    }
    if !done.blocked_lists.is_empty() {
        let total = format!(
            "{} blocked {}",
            done.blocked_lists.len(),
            plural(done.blocked_lists.len(), "collection", "collections")
        );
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
    // Linking some can leave none on the last page.
    let unlinked = done.unlinked.len();
    let from = if links_from < unlinked { links_from } else { 0 };
    for found in done.unlinked.iter().skip(from).take(MAX_SHOWN_LINKS) {
        let gallery = show(&found.path);
        out.push(label_control(
            "Same name",
            &format!(
                "SmugMug already has a gallery {gallery}, which is {}. Nothing is published there unless you link it.\n{}",
                found.privacy, found.url
            ),
        ));
        let id = format!("{LINK}{}", found.collection);
        out.push(button_control(&id, "Link to this gallery", busy));
    }
    if unlinked > MAX_SHOWN_LINKS {
        let last = unlinked.min(from + MAX_SHOWN_LINKS);
        let shown = format!("{}–{last} of {unlinked} galleries to link", from + 1);
        out.push(label_control("Same name", &shown));
        out.push(button_control(CTRL_MORE_LINKS, "Show others", false));
    }
    if done.at > 0 {
        out.push(label_control("Refreshed", &format_time(done.at)));
    }
    out
}

fn named(names: &[String]) -> String {
    let mut text = names[..names.len().min(MAX_NAMES)].join(", ");
    if names.len() > MAX_NAMES {
        text += &format!(" and {} more", names.len() - MAX_NAMES);
    }
    text
}

/// One pending send: what it was, what a look showed, and the decisions.
pub(super) fn send_controls(
    sending: &Sending,
    look: Option<&Look>,
    busy: bool,
    out: &mut Vec<Control>,
) {
    let button = |verb: &str, key: &str, title: &str| {
        button_control(&format!("{verb}{SEND}{}{key}", sending.id), title, busy)
    };
    let kind = match sending.what {
        SendKind::Upload => "Upload",
        SendKind::Replace { .. } => "Replacement",
    };
    let gallery = sending.gallery.as_ref().unwrap_or(&sending.album);
    let time = format_time(sending.started);
    let file = &sending.file_name;
    out.push(label_control(kind, &format!("{gallery} · {file} · {time}")));
    if let Some(link) = &sending.link {
        out.push(label_control("Page", link));
    } else if let SendKind::Replace { image, .. } = &sending.what {
        out.push(label_control("Image", image));
    }
    out.push(button(VERB_LOOK, "", "Look on SmugMug"));
    let Some(look) = look else { return };

    out.push(help_control(&look.says));
    match sending.what {
        SendKind::Upload => {
            for (image, free) in look.images.iter().take(MAX_SHOWN_IMAGES) {
                let page = image.url.as_ref().unwrap_or(&image.uri);
                out.push(label_control("Image", page));
                out.push(if *free {
                    button(VERB_RECORD, &format!("-{}", image_key(image)), "This is it")
                } else {
                    help_control("Already recorded for another photo or gallery.")
                });
            }
            if let Some(more) = look.images.len().checked_sub(MAX_SHOWN_IMAGES + 1) {
                out.push(help_control(&format!("…and {} more", more + 1)));
            }
            out.push(help_control(
                "Open the gallery and check first. If the photo did arrive, sending it again can publish it twice.",
            ));
            out.push(button(
                VERB_ABANDON,
                "",
                "It isn't there, allow sending again",
            ));
        }
        SendKind::Replace { .. } => {
            out.push(help_control(
                "Open the photo's page and check which version it shows first.",
            ));
            out.push(button(VERB_REPLACED, "", "The new version is there"));
            out.push(button(
                VERB_ABANDON,
                "",
                "It wasn't replaced, allow sending again",
            ));
        }
    }
}
