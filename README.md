# rawmakase-smugmug

A [RAWmakase](https://github.com/pch/rawmakase) extension that publishes exports to SmugMug and updates photos already published there, including those published from Lightroom Classic.

> **Early version.** It has updated only a few real photos so far, and there is no release. If SmugMug doesn't clearly answer a send, nothing more goes out for that photo until you check the gallery and settle it in Preferences > Extensions > SmugMug.

## What it does

- **Add to gallery** uploads an export and records which photo it came from.
- **Update published** replaces the photo in every gallery it's in. The original on SmugMug is downloaded and checked first.
- **Bring in Lightroom galleries** reads a Lightroom Classic catalog's SmugMug galleries and matches them to a RAWmakase catalog imported from it.
- **Refresh collections** keeps a SmugMug set in the Library's Collections: one collection per gallery, and **Needs republishing** with the published photos you've edited since. Select everything in there and export with **Update published**. It also runs by itself after each export that sent something.

Extensions can't reach collections yet, so Refresh goes through RAWmakase's external control. Turn on **Allow local scripts and applications** in Preferences > General > Scripting first. RAWmakase refuses changes while Preferences is open, so a refresh you start there goes ahead once you close it. You can also give **Refresh SmugMug Collections** a keyboard shortcut. Preferences > Extensions > SmugMug lists the photos and galleries behind the last refresh.

Refresh doesn't notice an edit you reset to the original or replaced with **Read Metadata from Files**, or a changed title or caption. It can list a photo that is up to date, for example one you edited just before exporting it. If you leave Develop right after an edit, give RAWmakase a second to save it before you refresh. It never takes a photo out of a gallery's collection.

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
