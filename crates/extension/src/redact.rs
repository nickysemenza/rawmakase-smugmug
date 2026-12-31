//! The one way out for text: every string the panel or an export result shows
//! passes through here, so no secret leaves in a gallery name, a file name, a
//! URL or an error.
use crate::{SETTING_API_KEY, SETTING_API_SECRET, account, setting};
use contract::{ApiKey, SmugError};
use rawmakase_extension::RemoteError;
use rawmakase_extension::protocol::controls::{Control, ControlKind};
use serde_json::{Map, Value};
use std::cmp::Reverse;
use std::path::Path;
use std::sync::Mutex;

const MARK: &str = "[redacted]";

/// The secrets to keep out. It only ever learns more, so a message kept from
/// before a sign-out or a changed setting stays clean.
#[derive(Default)]
pub(crate) struct Redactor(Mutex<Vec<String>>);

impl Redactor {
    /// Learns the API key and its secret, and the saved access token and its
    /// secret.
    pub(crate) fn learn(&self, data_dir: &Path, settings: &Map<String, Value>) {
        let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for secret in account::secrets_in(data_dir)
            .into_iter()
            .chain([SETTING_API_KEY, SETTING_API_SECRET].map(|id| setting(settings, id)))
        {
            if !known.contains(&secret) {
                known.push(secret);
            }
        }
    }

    /// As `learn`, for the key a client is made with.
    pub(crate) fn learn_key(&self, data_dir: &Path, api_key: &ApiKey) {
        let mut settings = Map::new();
        settings.insert(SETTING_API_KEY.into(), api_key.key.clone().into());
        settings.insert(SETTING_API_SECRET.into(), api_key.secret.clone().into());
        self.learn(data_dir, &settings);
    }

    pub(crate) fn smug_error(&self, err: SmugError) -> SmugError {
        let known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        account::redact_smug_error(err, &known)
    }

    /// A page's address without its query, which it doesn't need. `None` if
    /// there is a secret in the rest.
    pub(crate) fn url(&self, url: &str) -> Option<String> {
        let page = url.split(['?', '#']).next().unwrap_or_default();
        (!page.is_empty() && self.text(page) == page).then(|| page.to_string())
    }

    pub(crate) fn text(&self, text: &str) -> String {
        redact(text, &self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// `text` as one control-free line of at most `max` bytes. It is cut last,
    /// so half a secret can't be left at the end.
    pub(crate) fn line(&self, text: &str, max: usize) -> String {
        let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        line.retain(|c| !c.is_control());
        let mut line = self.text(&line);
        if line.len() > max {
            line.truncate(line.floor_char_boundary(max.saturating_sub('…'.len_utf8())));
            line.push('…');
        }
        line
    }

    pub(crate) fn error(&self, err: RemoteError) -> RemoteError {
        RemoteError::new(err.code, self.text(&err.message))
    }

    pub(crate) fn controls(&self, mut controls: Vec<Control>) -> Vec<Control> {
        for control in &mut controls {
            for shown in [&mut control.label, &mut control.help]
                .into_iter()
                .flatten()
            {
                *shown = self.text(shown);
            }
            match &mut control.kind {
                ControlKind::Section {
                    title, controls, ..
                } => {
                    *title = self.text(title);
                    *controls = self.controls(std::mem::take(controls));
                }
                ControlKind::Label { text }
                | ControlKind::Help { text }
                | ControlKind::Button { title: text }
                | ControlKind::File {
                    value: Some(text), ..
                } => *text = self.text(text),
                _ => {}
            }
        }
        controls
    }
}

/// Takes `secrets` out of `text`, in any case: SmugMug capitalizes the names it
/// puts in URLs. The longest goes first, so one inside another leaves no rest.
pub(crate) fn redact(text: &str, secrets: &[String]) -> String {
    let mut secrets: Vec<_> = secrets.iter().filter(|s| !s.is_empty()).collect();
    secrets.sort_by_key(|s| Reverse(s.len()));
    let mut out = text.to_string();
    for secret in secrets {
        let secret = secret.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = out[from..].to_ascii_lowercase().find(&secret) {
            out.replace_range(from + at..from + at + secret.len(), MARK);
            from += at + MARK.len();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_secret_survives_case_overlap_line_breaks_or_a_cut() {
        let redactor = Redactor(Mutex::new(vec!["abc".into(), "abcdef".into(), "".into()]));
        assert_eq!(redactor.text("x ABCdef abc é"), "x [redacted] [redacted] é");
        assert_eq!(redactor.line("x ab\u{0}cd\u{7}ef\ny", 99), "x [redacted] y");
        let cut = redactor.line("12345 abcdef", 10);
        assert_eq!(cut, "12345 […");
    }
}
