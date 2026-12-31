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

/// A photo listed in an album, with its MD5 and processing state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundImage {
    pub image: RemoteImage,
    /// Lowercase hex MD5 when known; empty while SmugMug is still processing.
    pub md5: String,
    /// SmugMug is still processing this image; a processing match proves nothing.
    pub processing: bool,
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
    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError>;
    /// Creates an album at the top of the member's site. `Ok` only once SmugMug
    /// has confirmed it is unlisted. After the request went out, any failure
    /// SmugMug didn't answer as a refusal is `Uncertain`.
    fn create_album(&self, name: &str, stop: &AtomicBool) -> Result<Album, SmugError>;
    /// Adds `file` to an album as a new image. Sent at most once.
    fn upload(&self, album: &str, file: &Path, stop: &AtomicBool)
    -> Result<RemoteImage, SmugError>;
    /// Puts `file` in the place of image `image`, keeping its gallery, caption
    /// and order. Sends no title, caption or keywords. Sent again only if the
    /// request never took effect, never after `Uncertain`.
    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError>;
    /// Saves the image's current original into `folder`. Fails unless SmugMug
    /// answered for this very image, it is a photo and not a video, SmugMug has
    /// finished processing it, and the whole file matches its size and MD5.
    /// The file and its name are on disk before this returns, and it never
    /// takes the place of another file.
    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError>;
    /// What SmugMug holds for this image now.
    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError>;
    /// Lists the non-video photos in `album` whose album-image URI names
    /// `album` and the same image key, with their MD5 and processing state.
    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError>;
    /// The album's non-video photos whose album-image URI names `album` and
    /// the same image key and whose original has this MD5, with processing
    /// state exposed so recovery only trusts finished, unowned matches.
    fn find(&self, album: &str, md5: &str, stop: &AtomicBool)
    -> Result<Vec<FoundImage>, SmugError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub path: PathBuf,
    /// Lowercase hex.
    pub md5: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// The original's MD5, lowercase hex.
    pub md5: String,
    /// SmugMug is still working on a new file, so `md5` may be the old one's.
    pub processing: bool,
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

/// A send, written down before it goes out. Until it is settled by positive
/// evidence or the person's explicit choice, nothing else may be sent to the
/// same image, for the same photo to the same album, or for an upload with the
/// same gallery and file MD5.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sending {
    pub id: i64,
    pub photo_uuid: String,
    pub what: SendKind,
    /// The sent file's MD5, lowercase hex.
    pub file_md5: String,
    /// Seconds since 1970.
    pub started: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendKind {
    /// A new image for this album.
    Upload { album: String },
    /// A new file for this image, whose original was saved first.
    Replace { image: String, backup: Saved },
}

/// Whether a send may go out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// It is written down and may go out.
    Go(Sending),
    /// An earlier send (for this image, photo+album, or gallery+file MD5)
    /// has to be settled first.
    Unsettled(Sending),
    /// The record changed since it was read: the image is another photo's now,
    /// or the photo is already in the album.
    Changed,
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
    /// Recorded photos this RAWmakase catalog doesn't have, whose copies
    /// "Update published" can't find.
    pub missing: usize,
    /// Why copies weren't matched, one line each.
    pub problems: Vec<String>,
    /// Digest of the exact inserts and per-image remaps that apply will run.
    pub plan: String,
}

pub type LedgerError = Box<dyn std::error::Error + Send + Sync>;

/// The plugin's own record, which RAWmakase doesn't keep.
pub trait Ledger: Send + Sync {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError>;
    /// The recorded copy for canonical image URI `image`, if any.
    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError>;
    /// How many photos have at least one published copy.
    fn published_photos(&self) -> Result<usize, LedgerError>;
    /// Claims a new image for the photo in this album, in one transaction.
    /// Returns `Claim::Unsettled` if an unsettled upload already exists for
    /// this photo+album OR for the same album+file MD5 under another photo.
    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &str,
        file_md5: &str,
    ) -> Result<Claim, LedgerError>;
    /// Claims the replacement of an image that must still be this photo's.
    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        backup: &Saved,
        file_md5: &str,
    ) -> Result<Claim, LedgerError>;
    /// SmugMug took the upload: settles it and records the copy together. An
    /// image already recorded for another photo or album is an error.
    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError>;
    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError>;
    /// Abandons an unsettled send when it is proven not to have taken effect
    /// (pre-send refusal, untouched backup after 30 minutes, or the person's
    /// explicit confirmation). Never called automatically for uploads.
    fn abandon(&self, id: i64) -> Result<(), LedgerError>;
    /// Oldest first.
    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError>;
    /// Matches a Lightroom catalog's SmugMug copies to a RAWmakase catalog's
    /// photos. Writes to neither. Records nothing unless `approved` is the
    /// `plan` of an earlier report, still the same, and no send is unsettled.
    /// UUID remapping applies per image from the approved plan; any conflict
    /// on an old UUID prevents moving any of its copies.
    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError>;
}
