# rawmakase-smugmug

A [RAWmakase](https://github.com/pch/rawmakase) extension that publishes exports to SmugMug and updates photos already published there, including those published from Lightroom Classic.

> **Early version.** It hasn't been used on real galleries yet, and there is no release. If SmugMug doesn't clearly answer a send, nothing more goes out for that photo until you check the gallery and settle it in Preferences > Extensions > SmugMug.

## What it does

- **Add to gallery** uploads an export and records which photo it came from.
- **Update published** replaces the photo in every gallery it's in. The original on SmugMug is downloaded and checked first.
- **Bring in Lightroom galleries** reads a Lightroom Classic catalog's SmugMug galleries and matches them to a RAWmakase catalog imported from it.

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
