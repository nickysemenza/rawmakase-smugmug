//! The signed-in SmugMug account, kept in one private file in the plugin's
//! data folder.
use crate::redact::redact;
use crate::{CompletedSignIn, PendingSignIn, SignIn};
use contract::{
    AccessToken, Album, ApiKey, Child, FoundImage, Held, RemoteImage, Saved, SmugError, SmugMug,
};
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const FILE: &str = "account.json";
/// How long the browser page may stay open.
const PATIENCE: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize)]
struct Account {
    name: String,
    token: String,
    secret: String,
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

fn load(data_dir: &Path) -> Result<Option<Account>, SmugError> {
    let bytes = match std::fs::read(path(data_dir)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(SmugError::Auth(format!(
                "can't read the saved sign-in: {e}"
            )));
        }
    };
    // The parser's message could quote the token.
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| SmugError::Auth("the saved sign-in is damaged, sign in again".into()))
}

/// Returns the saved access token and token secret (if any) for redaction only.
pub(crate) fn secrets_in(data_dir: &Path) -> Vec<String> {
    let Ok(Some(account)) = load(data_dir) else {
        return Vec::new();
    };
    [account.token, account.secret]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect()
}

/// Replaces the file whole. A temporary file is only readable by its owner.
fn save(data_dir: &Path, account: &Account) -> Result<(), SmugError> {
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let mut file = tempfile::NamedTempFile::new_in(data_dir)?;
        file.write_all(&serde_json::to_vec(account)?)?;
        file.as_file().sync_all()?;
        file.persist(path(data_dir))?;
        Ok(())
    };
    write().map_err(|e| {
        let msg = redact(
            &format!("can't save the sign-in: {e}"),
            &[account.token.clone(), account.secret.clone()],
        );
        SmugError::Auth(msg)
    })
}

fn redact_smug_error(err: SmugError, secrets: &[String]) -> SmugError {
    match err {
        SmugError::Auth(s) => SmugError::Auth(redact(&s, secrets)),
        SmugError::NotFound(s) => SmugError::NotFound(redact(&s, secrets)),
        SmugError::Refused(s) => SmugError::Refused(redact(&s, secrets)),
        SmugError::Unreachable(s) => SmugError::Unreachable(redact(&s, secrets)),
        SmugError::Uncertain(s) => SmugError::Uncertain(redact(&s, secrets)),
        SmugError::Cancelled => SmugError::Cancelled,
    }
}

/// Wraps a `SmugMug` client so API secret, access token, and token secret can
/// never escape through any returned `SmugError`.
struct RedactingClient {
    inner: smugmug_client::Client,
    secrets: Vec<String>,
}

impl RedactingClient {
    fn map<T>(&self, result: Result<T, SmugError>) -> Result<T, SmugError> {
        result.map_err(|e| redact_smug_error(e, &self.secrets))
    }
}

impl SmugMug for RedactingClient {
    fn whoami(&self) -> Result<String, SmugError> {
        self.map(self.inner.whoami())
    }

    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError> {
        self.map(self.inner.albums(stop))
    }

    fn top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError> {
        self.map(self.inner.top_folder(stop))
    }

    fn children(&self, node: &str, stop: &AtomicBool) -> Result<Vec<Child>, SmugError> {
        self.map(self.inner.children(node, stop))
    }

    fn create_gallery(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError> {
        self.map(self.inner.create_gallery(parent, name, stop))
    }

    fn create_folder(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError> {
        self.map(self.inner.create_folder(parent, name, stop))
    }

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.map(self.inner.upload(album, file, stop))
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.map(self.inner.replace(image, file, stop))
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError> {
        self.map(self.inner.save_original(image, folder, stop))
    }

    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError> {
        self.map(self.inner.held(image, stop))
    }

    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError> {
        self.map(self.inner.album_images(album, stop))
    }

    fn find(
        &self,
        album: &str,
        md5: &str,
        stop: &AtomicBool,
    ) -> Result<Vec<FoundImage>, SmugError> {
        self.map(self.inner.find(album, md5, stop))
    }
}

/// A client for the signed-in member.
pub fn client(data_dir: &Path, api_key: &ApiKey) -> Result<Arc<dyn SmugMug>, SmugError> {
    let Some(account) = load(data_dir)? else {
        return Err(SmugError::Auth(String::new()));
    };
    let secrets = vec![
        api_key.key.clone(),
        api_key.secret.clone(),
        account.token.clone(),
        account.secret.clone(),
    ];
    let token = AccessToken {
        token: account.token,
        secret: account.secret,
    };
    let inner = smugmug_client::Client::new(api_key.clone(), token)
        .map_err(|e| redact_smug_error(e, &secrets))?;
    Ok(Arc::new(RedactingClient { inner, secrets }))
}

/// Signs in through the browser and keeps the token.
pub struct BrowserSignIn;

impl SignIn for BrowserSignIn {
    fn signed_in(&self, data_dir: &Path) -> Result<Option<String>, SmugError> {
        Ok(load(data_dir)?.map(|account| account.name))
    }

    fn start(&self, data_dir: &Path, api_key: &ApiKey) -> Result<PendingSignIn, SmugError> {
        let base_secrets = vec![api_key.key.clone(), api_key.secret.clone()];
        let session = smugmug_client::SignIn::start(api_key.clone())
            .map_err(|e| redact_smug_error(e, &base_secrets))?;
        if session.is_oob() {
            return Err(SmugError::Auth(
                "SmugMug didn't accept a sign-in that returns to this Mac".into(),
            ));
        }
        let url = session.authorize_url().to_string();
        let (data_dir, api_key) = (data_dir.to_path_buf(), api_key.clone());
        Ok(PendingSignIn::new(url, move |stop| {
            let token = session
                .wait(stop, PATIENCE)
                .map_err(|e| redact_smug_error(e, &base_secrets))?;
            let all_secrets = vec![
                api_key.key.clone(),
                api_key.secret.clone(),
                token.token.clone(),
                token.secret.clone(),
            ];
            let name = smugmug_client::Client::new(api_key, token.clone())
                .and_then(|c| c.whoami())
                .map_err(|e| redact_smug_error(e, &all_secrets))?;
            if stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled);
            }
            let account = Account {
                name: name.clone(),
                token: token.token,
                secret: token.secret,
            };
            Ok(CompletedSignIn::new(name, move || {
                save(&data_dir, &account)
            }))
        }))
    }

    fn sign_out(&self, data_dir: &Path) -> Result<(), SmugError> {
        match std::fs::remove_file(path(data_dir)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(SmugError::Auth(format!(
                "can't remove the saved sign-in: {e}"
            ))),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn keeps_the_sign_in_private_and_forgets_it() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        assert_eq!(BrowserSignIn.signed_in(&data).unwrap(), None);
        let account = Account {
            name: "nick".into(),
            token: "tok".into(),
            secret: "sec".into(),
        };
        save(&data, &account).unwrap();
        save(&data, &account).unwrap();
        assert_eq!(BrowserSignIn.signed_in(&data).unwrap(), Some("nick".into()));
        let mode = std::fs::metadata(path(&data)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&data).unwrap().count(), 1);

        BrowserSignIn.sign_out(&data).unwrap();
        BrowserSignIn.sign_out(&data).unwrap();
        assert_eq!(BrowserSignIn.signed_in(&data).unwrap(), None);
        let key = ApiKey {
            key: "k".into(),
            secret: "s".into(),
        };
        assert!(matches!(client(&data, &key), Err(SmugError::Auth(_))));

        std::fs::write(path(&data), r#"{"token":"tok""#).unwrap();
        let err = BrowserSignIn.signed_in(&data).unwrap_err().to_string();
        assert!(!err.contains("tok\""), "{err}");
    }
}
