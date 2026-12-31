use rawmakase_smugmug::account::{BrowserSignIn, client};
use std::sync::Arc;

/// How many days' copies of the record are kept.
const DAILY_COPIES: usize = 14;

fn main() -> std::io::Result<()> {
    rawmakase_smugmug::extension(
        client,
        |data_dir| {
            let store = ledger::Store::open(data_dir.join("published.sqlite"))?;
            // A copy that can't be made is no reason not to publish.
            if let Err(e) = store.copy_daily(&data_dir.join("record-copies"), DAILY_COPIES) {
                eprintln!("couldn't copy the record: {e}");
            }
            Ok(Arc::new(store))
        },
        BrowserSignIn,
    )
    .run()
}
