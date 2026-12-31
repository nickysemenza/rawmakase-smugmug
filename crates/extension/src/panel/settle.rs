use super::controls::plural;
use super::state::{Choice, Look, Record};
use super::{Inner, SEND, VERB_ABANDON, VERB_LOOK, VERB_RECORD, VERB_REPLACED};
use crate::delivery::not_theirs;
use crate::read_api_key;
use contract::{ApiKey, Ledger, RemoteImage, SendKind, Sending};
use rawmakase_extension::{Context, RemoteError};
use std::path::Path;
use std::sync::Arc;

impl Inner {
    /// Reads a click on a pending send's button. `None` if the button isn't
    /// shown, such as a decision without a look before it.
    pub(super) fn choice(&self, control: &str) -> Option<(i64, Choice)> {
        let (verb, rest) = control.split_once(SEND)?;
        let (id, key) = rest.split_once('-').unwrap_or((rest, ""));
        let id = id.parse().ok()?;
        if verb == VERB_LOOK {
            return Some((id, Choice::Look));
        }
        let state = self.lock();
        let look = state.looks.get(&id)?;
        let choice = match verb {
            VERB_RECORD => {
                let mut free = look.images.iter().filter(|(_, free)| *free);
                Choice::Record(free.find(|(i, _)| image_key(i) == key)?.0.clone())
            }
            VERB_REPLACED => Choice::Replaced,
            VERB_ABANDON => Choice::SendAgain,
            _ => return None,
        };
        Some((id, choice))
    }

    pub(super) fn start_choice(self: &Arc<Self>, cx: &Context, id: i64, choice: Choice) {
        let mut state = self.lock();
        if state.deciding {
            return;
        }
        state.deciding = true;
        state.send_status = None;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings());
        let work = move |inner: &Self| inner.choose(&data_dir, api_key, id, choice);
        let started = self.spawn(cx.host(), "smugmug-send", work, move |_, state, outcome| {
            state.deciding = false;
            match outcome {
                Ok((look, record)) => {
                    state.looks.remove(&id);
                    state.looks.extend(look.map(|look| (id, look)));
                    state.record = record;
                    state.import_error = None;
                }
                Err(why) => state.send_status = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    /// Looks at a pending send or settles it as the person chose. A send holds
    /// both locks until its reply is in, so a look always comes after that, and
    /// so does the choice that follows the look.
    fn choose(
        &self,
        data_dir: &Path,
        api_key: Result<ApiKey, RemoteError>,
        id: i64,
        choice: Choice,
    ) -> Result<(Option<Look>, Record), String> {
        let _process = self.process_lock.acquire(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        self.no_other_account(data_dir, &api_key, &*ledger)?;
        let pending = || match ledger.unsettled() {
            Ok(list) => Ok(list.into_iter().find(|s| s.id == id)),
            Err(e) => Err(format!("Couldn't read unconfirmed sends: {e}")),
        };
        let mut look = None;
        if let Some(sending) = pending()? {
            let _photo = self
                .photo_locks
                .acquire(&sending.photo_uuid, &self.quitting)
                .ok_or("Stopped.")?;
            // Its reply, or another click, may have settled it by now.
            if let Some(sending) = pending()? {
                let settled = match choice {
                    Choice::Look => {
                        look = Some(self.look(data_dir, api_key, &*ledger, &sending));
                        Ok(())
                    }
                    Choice::Record(image) => ledger.finish_upload(id, &image).inspect(|()| {
                        self.orders.finish_upload(id, &image.uri);
                    }),
                    Choice::Replaced => ledger.finish_replacement(id),
                    Choice::SendAgain => ledger.abandon(id).inspect(|()| {
                        self.orders.forget_upload(id);
                    }),
                };
                settled.map_err(|e| format!("Couldn't write that down: {e}"))?;
            }
        }
        Ok((look, Record::read(&*ledger)))
    }

    /// Fails if somebody else than the record's owner is signed in, or if
    /// someone is signed in and the account check fails (even when the record
    /// has no known owner yet). Explicitly signed out: the person's word is
    /// enough.
    fn no_other_account(
        &self,
        data_dir: &Path,
        api_key: &Result<ApiKey, RemoteError>,
        ledger: &dyn Ledger,
    ) -> Result<(), String> {
        let owner = ledger
            .owner()
            .map_err(|e| format!("Couldn't read the record: {e}"))?;
        let signed_in = self.sign_in.signed_in(data_dir).map_err(|e| {
            format!("Couldn't check which SmugMug account is signed in ({e}). Try again.")
        })?;
        if signed_in.is_none() {
            return Ok(());
        }
        let api_key = api_key.as_ref().map_err(|e| {
            format!(
                "Couldn't check which SmugMug account is signed in ({}). Try again.",
                e.message
            )
        })?;
        let member = (self.smugmug)(data_dir, api_key)
            .and_then(|c| c.whoami(&self.quitting))
            .map_err(|e| {
                format!("Couldn't check which SmugMug account is signed in ({e}). Try again.")
            })?;
        if let Some(owner) = owner
            && member != owner
        {
            return Err(not_theirs(&owner, &member).message);
        }
        Ok(())
    }

    fn look(
        &self,
        data_dir: &Path,
        api_key: Result<ApiKey, RemoteError>,
        ledger: &dyn Ledger,
        sending: &Sending,
    ) -> Look {
        let look = || -> Result<Look, String> {
            let api_key = api_key.map_err(|e| e.message)?;
            let client = (self.smugmug)(data_dir, &api_key).map_err(|e| e.to_string())?;
            match &sending.what {
                SendKind::Upload => {
                    let found = client
                        .find(&sending.album, &sending.file_md5, &self.quitting)
                        .map_err(|e| e.to_string())?;
                    let mut images: Vec<(RemoteImage, bool)> = Vec::new();
                    for found in found {
                        // Paging can list an image twice; its button may not.
                        if images.iter().any(|(i, _)| i.uri == found.image.uri) {
                            continue;
                        }
                        let owner = ledger
                            .copy_of_image(&found.image.uri)
                            .map_err(|e| e.to_string())?;
                        let free = owner.is_none_or(|copy| {
                            copy.photo_uuid == sending.photo_uuid && copy.album == sending.album
                        });
                        images.push((found.image, free));
                    }
                    let says = match images.len() {
                        0 => "SmugMug lists no image with exactly this file in the gallery. A new one can take a while to be listed, so check the page too.".into(),
                        n => format!(
                            "SmugMug lists {n} {} with exactly this file in the gallery. It may be older than this send, so check the page.",
                            plural(n, "image", "images")
                        ),
                    };
                    Ok(Look { says, images })
                }
                SendKind::Replace { image, before, .. } => {
                    let held = client
                        .held(image, &self.quitting)
                        .map_err(|e| e.to_string())?;
                    let says = if held.processing {
                        "SmugMug is still processing this photo. Look again later.".into()
                    } else if held.md5.eq_ignore_ascii_case(&sending.file_md5) {
                        "SmugMug now holds the new file.".into()
                    } else if held.md5.eq_ignore_ascii_case(before) {
                        "SmugMug still holds the file from before.".into()
                    } else {
                        "SmugMug now holds something else: not the new file, and not the one from before.".into()
                    };
                    let images = Vec::new();
                    Ok(Look { says, images })
                }
            }
        };
        look().unwrap_or_else(|why| Look {
            says: format!("Couldn't look ({why}). Check the page yourself."),
            images: Vec::new(),
        })
    }

    /// Settles a creation as the person said.
    pub(super) fn start_settle(self: &Arc<Self>, cx: &Context, id: i64, created: bool) {
        let mut state = self.lock();
        if state.deciding {
            return;
        }
        state.deciding = true;
        state.send_status = None;
        drop(state);
        let data_dir = cx.data_dir().to_path_buf();
        let api_key = read_api_key(cx.settings());
        let work = move |inner: &Self| inner.settle_creation(&data_dir, &api_key, id, created);
        let started = self.spawn(cx.host(), "smugmug-creation", work, |_, state, outcome| {
            state.deciding = false;
            match outcome {
                Ok(record) => state.record = record,
                Err(why) => state.send_status = Some(why),
            }
            true
        });
        if let Err(why) = started {
            let mut state = self.lock();
            state.deciding = false;
            state.send_status = Some(why);
        }
    }

    fn settle_creation(
        &self,
        data_dir: &Path,
        api_key: &Result<ApiKey, RemoteError>,
        id: i64,
        created: bool,
    ) -> Result<Record, String> {
        // A creation holds this lock until its reply is in.
        let _process = self.process_lock.acquire_alone(data_dir)?;
        let ledger =
            (self.ledger)(data_dir).map_err(|e| format!("Couldn't open the record: {e}"))?;
        self.no_other_account(data_dir, api_key, &*ledger)?;
        ledger
            .settle_creation(id, created)
            .map_err(|e| e.to_string())?;
        Ok(Record::read(&*ledger))
    }
}

pub(super) fn image_key(image: &RemoteImage) -> &str {
    image.uri.rsplit('/').next().unwrap_or_default()
}
