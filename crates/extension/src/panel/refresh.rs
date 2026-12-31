use super::controls::plural;
use super::state::Record;
use super::{Inner, MAX_TOLD};
use crate::collections::{self, Refreshed};
use crate::delivery::same_account;
use crate::read_api_key;
use contract::ApiKey;
use rawmakase_extension::protocol::method::Level;
use rawmakase_extension::{Context, Host};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl Inner {
    /// Brings the open catalog's SmugMug collections up to date, once
    /// Preferences is closed. With `tell`, the app then says how it went; after
    /// an export that would hide what the app says of the export.
    pub(crate) fn start_refresh(self: &Arc<Self>, cx: &Context, tell: bool) {
        self.redactor.learn(cx.data_dir(), cx.settings());
        let mut state = self.lock();
        if state.refreshing {
            // One the person asks for tells what it finds when it is done.
            state.refresh_again |= !tell;
            return;
        }
        state.refreshing = true;
        state.refreshed = None;
        drop(state);
        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings()).ok();
        self.run_refresh(cx.host(), data_dir, api_key, tell);
    }

    fn run_refresh(
        self: &Arc<Self>,
        host: &Host,
        data_dir: PathBuf,
        api_key: Option<ApiKey>,
        tell: bool,
    ) {
        self.lock().refresh_again = false;
        let (me, next) = (self.clone(), (data_dir.clone(), api_key.clone()));
        let dir = data_dir.clone();
        let (after, host) = (host.clone(), host);
        let work = move |inner: &Self| {
            let app = (inner.app)(&data_dir);
            collections::wait_until_ready(&*app, &inner.quitting)?;
            let _process = inner.process_lock.acquire(&data_dir)?;
            let ledger =
                (inner.ledger)(&data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
            let mut done = collections::refresh(&*app, &*ledger)?;
            let client = api_key.and_then(|key| (inner.smugmug)(&data_dir, &key).ok());
            if let Some(client) = client.filter(|_| !done.unknown.is_empty())
                && same_account(&*client, &*ledger, &inner.quitting).is_ok()
            {
                collections::find_unlinked(&*client, &*ledger, &mut done, &inner.quitting);
            }
            done.save(&data_dir, &inner.redactor);
            Ok(done)
        };
        let started = self.spawn(
            host,
            "smugmug-refresh",
            work,
            move |inner, state, outcome| {
                let quitting = inner.quitting.load(Ordering::Relaxed);
                state.refreshing = state.refresh_again && !quitting;
                state.links_from = 0;
                // The export before this may have settled what the panel shows.
                if let Ok(ledger) = (inner.ledger)(&dir) {
                    state.record = Record::read(&*ledger);
                }
                state.doubts = inner.read_doubts(&dir);
                let (level, text) = match &outcome {
                    Ok(done) => (Level::Info, format_refreshed(done)),
                    Err(why) => (Level::Error, why.clone()),
                };
                let text = inner.redactor.line(&text, MAX_TOLD);
                // Sent apart: the app may answer only once the state is free.
                let again = state.refreshing;
                std::thread::spawn(move || {
                    if tell && !quitting {
                        let _ = after.notify(level, &text);
                    }
                    if again {
                        let (data_dir, api_key) = next;
                        me.run_refresh(&after, data_dir, api_key, false);
                    }
                });
                state.refreshed = Some(outcome);
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            state.refreshing = false;
            state.refreshed = Some(Err(why));
        }
    }
}

/// Which galleries got no collection, and why.
pub(super) fn skipped(done: &Refreshed) -> Vec<String> {
    let mut says = Vec::new();
    let galleries = |n: usize| format!("{n} {}", plural(n, "gallery", "galleries"));
    if done.unplaced > 0 {
        says.push(format!(
            "{} skipped: run Check and Import once more to learn their folders",
            galleries(done.unplaced)
        ));
    }
    if !done.blocked.is_empty() {
        says.push(format!(
            "{} skipped: something else has the name",
            galleries(done.blocked.len())
        ));
    }
    says
}

fn format_refreshed(done: &Refreshed) -> String {
    let count = |n: usize, one: &str, many: &str| format!("{n} {}", plural(n, one, many));
    let mut says = Vec::new();
    let new: usize = done.publish.values().map(Vec::len).sum();
    if new > 0 {
        says.push(count(new, "photo to publish", "photos to publish"));
    }
    match done.edited.len() {
        0 if new > 0 => {}
        0 => says.push("Nothing needs publishing".into()),
        n => says.push(count(n, "photo to republish", "photos to republish")),
    }
    let added: usize = done.added.values().map(Vec::len).sum();
    if added > 0 {
        let added = count(added, "photo", "photos");
        says.push(format!("{added} added to collections"));
    }
    says.extend(skipped(done));
    says.extend(done.duplicate_lists.iter().cloned());
    says.extend(done.blocked_lists.iter().cloned());
    says.extend(done.link_doubts.iter().cloned());
    says.join(" · ")
}
