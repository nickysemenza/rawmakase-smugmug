use super::Inner;
use crate::{CompletedSignIn, read_api_key};
use contract::SmugError;
use rawmakase_extension::Context;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

impl Inner {
    pub(crate) fn stop_sign_in(&self) {
        if let Some(stop) = &self.lock().sign_in_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn start_sign_in(self: &Arc<Self>, cx: &Context) {
        let mut state = self.lock();
        if state.signing_in() {
            return;
        }
        let api_key = match read_api_key(cx.settings()) {
            Ok(key) => key,
            Err(err) => {
                state.account_error = Some(err.message);
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        state.sign_in_gen += 1;
        state.sign_in_stop = Some(stop.clone());
        state.account_error = None;
        let my_gen = state.sign_in_gen;
        drop(state);

        let data_dir = cx.data_dir().to_path_buf();
        let (dir, settings) = (data_dir.clone(), cx.settings().clone());
        let work = move |inner: &Self| {
            let signed_in = || -> Result<CompletedSignIn, SmugError> {
                let pending = inner.sign_in.start(&data_dir, &api_key)?;
                (inner.opener)(&pending.authorize_url).map_err(SmugError::Refused)?;
                pending.wait(&stop)
            };
            Ok(signed_in())
        };
        // The generation check and `keep()` run under the same lock as
        // cancel_sign_in, sign_out and newer start_sign_in calls.
        let started = self.spawn(
            cx.host(),
            "smugmug-sign-in",
            work,
            move |inner, state, outcome| {
                if state.sign_in_gen != my_gen {
                    return false;
                }
                state.sign_in_stop = None;
                let kept = outcome.map(|signed_in| {
                    signed_in.and_then(|completed| {
                        let name = completed.name.clone();
                        completed.keep().map(|()| name)
                    })
                });
                inner.redactor.learn(&dir, &settings);
                match kept {
                    Ok(Ok(name)) => state.signed_in_name = Some(name),
                    Ok(Err(SmugError::Cancelled)) => {}
                    Ok(Err(e)) => state.account_error = Some(e.to_string()),
                    Err(why) => state.account_error = Some(why),
                }
                true
            },
        );
        if let Err(why) = started {
            let mut state = self.lock();
            if state.sign_in_gen == my_gen {
                state.sign_in_stop = None;
                state.account_error = Some(why);
            }
        }
    }

    pub(super) fn cancel_sign_in(&self) {
        self.lock().cancel_sign_in();
    }

    pub(super) fn sign_out(&self, data_dir: &Path) {
        let mut state = self.lock();
        state.cancel_sign_in();
        match self.sign_in.sign_out(data_dir) {
            Ok(()) => {
                state.signed_in_name = None;
                state.account_error = None;
            }
            Err(e) => state.account_error = Some(e.to_string()),
        }
    }
}
