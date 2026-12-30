//! What the plugin's parts agree on: SmugMug as the delivery sees it, and the
//! record of which photo is published where.
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// The API key and secret SmugMug issued for this plugin.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub key: String,
    pub secret: String,
}

/// A signed-in member's OAuth 1.0a access token.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    pub token: String,
    pub secret: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Album {
    /// `/api/v2/album/<key>`
    pub uri: String,
    pub name: String,
    /// Its page on the member's site.
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteImage {
    /// `/api/v2/image/<key>`, without the `-<serial>` SmugMug may append.
    pub uri: String,
    pub url: Option<String>,
}

/// An error says whether trying again is safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmugError {
    /// Signed out, or the key or token was refused.
    Auth(String),
    /// The album or image is gone.
    NotFound(String),
    /// SmugMug answered and declined. Nothing changed.
    Refused(String),
    /// The request never took effect: offline, DNS, connect failure, 429, 503.
    Unreachable(String),
    /// Sent, but no usable answer came: it may have taken effect. Never retry
    /// an upload after this, as it could publish the photo twice.
    Uncertain(String),
    Cancelled,
}

impl std::fmt::Display for SmugError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(why) => write!(f, "SmugMug sign-in: {why}"),
            Self::NotFound(why) => write!(f, "not on SmugMug any more: {why}"),
            Self::Refused(why) => write!(f, "SmugMug refused it: {why}"),
            Self::Unreachable(why) => write!(f, "SmugMug can't be reached: {why}"),
            Self::Uncertain(why) => {
                write!(f, "SmugMug didn't confirm it, check the gallery: {why}")
            }
            Self::Cancelled => f.write_str("stopped"),
        }
    }
}
impl std::error::Error for SmugError {}

/// The member's SmugMug account.
pub trait SmugMug: Send + Sync {
    /// The signed-in member's nickname.
    fn whoami(&self) -> Result<String, SmugError>;
    /// Every album, all pages.
    fn albums(&self) -> Result<Vec<Album>, SmugError>;
    /// Creates an unlisted album at the top of the member's site.
    fn create_album(&self, name: &str) -> Result<Album, SmugError>;
    /// Adds `file` to an album as a new image.
    fn upload(&self, album: &str, file: &Path, stop: &AtomicBool)
    -> Result<RemoteImage, SmugError>;
    /// Puts `file` in the place of image `image`, keeping its gallery, caption
    /// and order. Sends no title, caption or keywords.
    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError>;
    /// Saves the image's current original into `folder` and returns its path.
    /// Fails unless the whole original was written and matches SmugMug's MD5.
    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<PathBuf, SmugError>;
}

/// One published copy of a photo: a photo in two galleries has two.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedCopy {
    /// RAWmakase's id for the photo, or the virtual copy.
    pub photo_uuid: String,
    /// `/api/v2/album/<key>`
    pub album: String,
    /// `/api/v2/image/<key>`; unique.
    pub image: String,
    pub url: Option<String>,
}

/// What is about to replace a published image, written before it is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replacement {
    pub id: i64,
    pub image: String,
    /// The saved original, to put back.
    pub backup: PathBuf,
    /// `None` until SmugMug confirmed it.
    pub finished: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatchReport {
    /// Published SmugMug copies in the Lightroom catalog.
    pub published: usize,
    pub matched: usize,
    pub photos: usize,
    pub galleries: usize,
    /// Published elsewhere, such as Flickr.
    pub other_services: usize,
    /// Copies already recorded, which an import leaves alone.
    pub already_known: usize,
    /// Why copies weren't matched, one line each.
    pub problems: Vec<String>,
}

pub type LedgerError = Box<dyn std::error::Error + Send + Sync>;

/// The plugin's own record, which RAWmakase doesn't keep.
pub trait Ledger: Send + Sync {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError>;
    /// How many photos have at least one published copy.
    fn published_photos(&self) -> Result<usize, LedgerError>;
    /// Records a new copy. The same image again updates its url only.
    fn record(&self, copy: &PublishedCopy) -> Result<(), LedgerError>;
    /// Notes a replacement before it is sent.
    fn begin_replacement(&self, image: &str, backup: &Path) -> Result<Replacement, LedgerError>;
    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError>;
    /// Newest first.
    fn replacements(&self) -> Result<Vec<Replacement>, LedgerError>;
    /// Matches a Lightroom catalog's SmugMug copies to a RAWmakase catalog's
    /// photos. Writes to neither. Records nothing unless `apply`.
    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        apply: bool,
    ) -> Result<MatchReport, LedgerError>;
}
