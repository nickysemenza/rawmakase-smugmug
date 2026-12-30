use rawmakase_smugmug::account::{BrowserSignIn, client};
use std::sync::Arc;

fn main() -> std::io::Result<()> {
    rawmakase_smugmug::extension(
        client,
        |data_dir| {
            Ok(Arc::new(ledger::Store::open(
                data_dir.join("published.sqlite"),
            )?))
        },
        BrowserSignIn,
    )
    .run()
}
