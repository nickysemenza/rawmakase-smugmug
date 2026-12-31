# rawmakase-smugmug

A [RAWmakase](https://github.com/pch/rawmakase) extension that publishes exports to SmugMug and updates photos already published there, including those published from Lightroom Classic.

> **Early version.** It has updated only a few real photos so far, and there is no release. If SmugMug doesn't clearly answer a send, nothing more goes out for that photo until you check the gallery and settle it in Preferences > Extensions > SmugMug.

## What it does

- **Sync galleries** publishes from the Library's collections. A photo you put in a gallery's collection is uploaded there, an edited one is replaced, and a new collection in the SmugMug set becomes a new unlisted gallery in the same folders.
- **Update published** replaces a photo in every gallery it's in, and leaves unpublished ones alone.
- **Add to gallery** uploads an export to the gallery you name, or replaces the photo if it's already there. It refuses a file that the gallery already has.
- **Bring in Lightroom galleries** reads a Lightroom Classic catalog's SmugMug galleries and matches them to a RAWmakase catalog imported from it.

RAWmakase always exports to a folder first. Turn on **Delete after upload** to have each exported file deleted once SmugMug has confirmed it everywhere it was going. Files that were skipped, failed, are unconfirmed or changed since the export stay, and so does the folder. Your originals aren't touched.

Replacing a photo doesn't keep a copy of what SmugMug had. Nothing is ever deleted from SmugMug.

## Syncing

**Refresh collections** keeps a SmugMug set in the Library's Collections, with one collection per gallery and three lists:

| List | What it holds |
|---|---|
| Needs publishing | Photos in a gallery's collection that aren't in the gallery yet |
| Needs republishing | Published photos you've edited since. Add one yourself to send it again. |
| Never published | Photos you put there to keep them out of every gallery. Copies already published are still updated. To publish one after all, add it to Needs publishing. |

Photos that a gallery's collection had but its gallery lacked when the plugin first saw them are old gaps: they stay out of that gallery, there is nothing to sort out, and other galleries still get them. To fill one, add the photo to Needs publishing, or take it out of the collection, refresh, and put it back. Updating from a version without old gaps sorts Never published once: photos in it that a gallery lacks become old gaps, and the rest stay in it.

A photo you put in Never published stays out of every gallery synced from collections, including ones it joins later, until you add it to Needs publishing. **Add to gallery** sends it anyway. Taking one out of the list changes nothing, because Undo would look the same. Undo that puts a photo back in a list counts as adding it. You can delete Never published when it's empty; it comes back once a photo has to be in it. One you make again under that name works the same.

Select the photos in the first two lists and export with **Sync galleries**. A refresh runs by itself after each export that sent something.

Extensions can't reach collections yet, so Refresh goes through RAWmakase's external control. Turn on **Allow local scripts and applications** in Preferences > General > Scripting first. RAWmakase refuses changes while Preferences is open, so a refresh you start there goes ahead once you close it. You can also give **Refresh SmugMug Collections** a keyboard shortcut. Preferences > Extensions > SmugMug lists what the last refresh found.

Good to know:

- A renamed gallery collection stays linked if it still has at least half of that gallery's published photos in the catalog; otherwise Refresh leaves it out and asks in Preferences (**Still <gallery>** or **Something else**).
- If one of the three lists is renamed or moved out of the SmugMug set, Refresh and Sync stop until you put it back or choose in Preferences (**It's still the list** or **It's my own collection**).
- Moving or renaming the catalog file keeps its links, lists, and pending decisions as long as at least one list or link matches by name and the catalog's counts haven't gone back; otherwise it starts over as another catalog while keeping holds and marks.
- Restoring an older catalog keeps its links and checks each list and collection the same way, while treating every photo the galleries lack as an old gap and keeping everything in Never published.
- If SmugMug already has a gallery with a collection's name, nothing is sent until you choose **Link to this gallery** in Preferences. That includes a collection you deleted and made again. Only the first refresh links by name: always after updating from a build that already kept these collections, otherwise only if the collection has a photo from the gallery.
- An edited photo is replaced only in galleries whose collection it's in.
- Sync reads the collections again right before each photo goes out. A photo you took out or set aside after starting the export stays out.
- If the gallery already has a photo that the extension doesn't know with the same file name, whatever its extension or capitals, Sync doesn't upload yours. **Add to gallery** still does, unless it's the very same file.
- Taking a photo out of a collection doesn't remove it from SmugMug, and the next refresh puts it back.
- Refresh doesn't notice an edit you reset to the original or replaced with **Read Metadata from Files**, or a changed title or caption. It can list a photo that is up to date, for example one you edited just before exporting it. If you leave Develop right after an edit, give RAWmakase a second to save it first.

The record of what is published is copied once a day to `record-copies` in the extension's data folder, and the last 14 copies are kept. Updating from an older build upgrades the record and leaves the old one beside it, named `published-v3.sqlite`, `published-v4.sqlite` or `published-v5.sqlite`, whichever the old one was (or `-2` and so on if an update was interrupted). The highest number is the latest. Going back to an older build with it is only safe if nothing was sent since.

You sign in through the browser, with your own SmugMug API key.

## Layout

| Crate | What it holds |
|---|---|
| `crates/contract` | The rules and traits the others share. Start here. |
| `crates/ledger` | The SQLite record of published photos, and the Lightroom import |
| `crates/smugmug` | The SmugMug client, on a [fork](https://github.com/nickysemenza/smugmug_rs) of the `smugmug` crate |
| `crates/extension` | The export destination and the Preferences panel |

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The tests use fake servers and never contact SmugMug.
