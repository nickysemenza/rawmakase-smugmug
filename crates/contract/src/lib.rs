//! What the plugin's parts agree on: SmugMug as the delivery sees it, and the
//! record of which photo is published where.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// A page's address without its query or fragment, which it doesn't need.
pub fn safe_url(url: &str) -> Option<&str> {
    let page = url.split(['?', '#']).next().unwrap_or_default();
    (!page.is_empty()).then_some(page)
}

/// The remembered state moved since it was read; reread and try again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleRevision;

impl fmt::Display for StaleRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the record changed while reading it; try again")
    }
}
impl std::error::Error for StaleRevision {}

/// The catalog changed between reading it and committing to the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleCatalog;

impl fmt::Display for StaleCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The open catalog isn't the one that was read, or it just changed. Try again.")
    }
}
impl std::error::Error for StaleCatalog {}

/// The catalog was busy while a ledger write checked it; wait outside the
/// transaction and try again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogBusy;

impl fmt::Display for CatalogBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The RAWmakase catalog is busy; try again.")
    }
}
impl std::error::Error for CatalogBusy {}

/// The record belongs to another SmugMug member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrongOwner {
    pub owner: String,
    pub member: String,
}

impl fmt::Display for WrongOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "these galleries belong to {}, but {} is signed in",
            self.owner, self.member
        )
    }
}
impl std::error::Error for WrongOwner {}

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

/// What a folder on the member's site holds. Smart galleries, pages and other
/// kinds are `Other`: they take no photos, but they do take the name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    /// `/api/v2/node/<id>`
    pub node: String,
    pub name: String,
    pub what: ChildKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildKind {
    Folder,
    Gallery { album: Album, privacy: Privacy },
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privacy {
    Public,
    Unlisted,
    Private,
    /// SmugMug didn't say, or said something else.
    Unknown,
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
    /// SmugMug is still processing this image.
    pub processing: bool,
    /// Its file name on SmugMug; empty if it didn't say.
    pub name: String,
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
    /// The request never took effect: offline, DNS, connect failure, 429, or a
    /// 503 to a read. A 503 to a sent file is `Uncertain`.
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
    fn whoami(&self, stop: &AtomicBool) -> Result<String, SmugError>;
    /// Every album, all pages.
    fn albums(&self, stop: &AtomicBool) -> Result<Vec<Album>, SmugError>;
    /// The node of the member's top folder, `/api/v2/node/<id>`.
    fn top_folder(&self, stop: &AtomicBool) -> Result<String, SmugError>;
    /// Everything in the folder `node`, all pages. An error unless the listing
    /// is known to be complete.
    fn children(&self, node: &str, stop: &AtomicBool) -> Result<Vec<Child>, SmugError>;
    /// Creates a gallery in the folder `parent`. `Ok` only once SmugMug has
    /// confirmed it is unlisted. After the request went out, any failure
    /// SmugMug didn't answer as a refusal is `Uncertain`.
    fn create_gallery(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<Album, SmugError>;
    /// Creates an unlisted folder in the folder `parent` and answers its node.
    /// Fails as `create_gallery` does.
    fn create_folder(
        &self,
        parent: &str,
        name: &str,
        stop: &AtomicBool,
    ) -> Result<String, SmugError>;
    /// Adds `file` to an album as a new image. Sent at most once.
    fn upload(&self, album: &str, file: &Path, stop: &AtomicBool)
    -> Result<RemoteImage, SmugError>;
    /// Puts `file` in the place of image `image`, keeping its gallery, caption
    /// and order. Sends no title, caption or keywords. Sent at most once.
    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError>;
    /// Saves the image's current original into `folder`. Fails unless SmugMug
    /// answered for this very image, it is a photo and not a video, SmugMug has
    /// finished processing it, and the whole file matches its size and MD5.
    /// Just after a replacement SmugMug can hand out a shorter file for a while,
    /// so a file that doesn't match is fetched again for about a minute.
    /// The file, its name and the folder's own name are on disk before this
    /// returns, and it never takes the place of another file.
    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<Saved, SmugError>;
    /// What SmugMug holds for this image now. That says nothing about what an
    /// earlier send did: the owner may have changed the image since.
    fn held(&self, image: &str, stop: &AtomicBool) -> Result<Held, SmugError>;
    /// Lists the non-video photos in `album`, with their MD5 and processing
    /// state. An error unless the listing is known to be complete: every page
    /// followed on, the count is what SmugMug said, no image came twice, and
    /// every entry named `album` and its own image key.
    fn album_images(&self, album: &str, stop: &AtomicBool) -> Result<Vec<FoundImage>, SmugError>;
    /// The album's non-video photos whose album-image URI names `album` and
    /// the same image key and whose original has this MD5. A match may be older
    /// than any send, so only a person can say it is the one they sent.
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

/// A send, written down before it goes out. Two things settle it: SmugMug's
/// direct reply to it, or the person's choice in the panel. What SmugMug holds
/// later never does, since that can't tell what this send did. Until then
/// nothing else may be sent for the same photo or to the same image, and the
/// same bytes may not be uploaded to the same album.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sending {
    pub id: i64,
    pub photo_uuid: String,
    /// `/api/v2/album/<key>`, where it goes or where the image already is.
    pub album: String,
    pub what: SendKind,
    /// The sent file's name.
    pub file_name: String,
    /// The sent file's MD5, lowercase hex.
    pub file_md5: String,
    /// The album's name, when the send knew it.
    pub gallery: Option<String>,
    /// The page to check: the album's for an upload, else the image's.
    pub link: Option<String>,
    /// Seconds since 1970.
    pub started: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendKind {
    /// A new image for the album.
    Upload,
    /// A new file for this image.
    Replace {
        image: String,
        /// MD5 of what SmugMug held just before, lowercase hex.
        before: String,
        /// Where that file was saved. Only sends from before version 0.2 did.
        backup: Option<PathBuf>,
    },
}

/// Whether a send may go out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// It is written down and may go out.
    Go(Sending),
    /// An earlier send (for this photo or image, or of these bytes to this
    /// album) has to be settled first.
    Unsettled(Sending),
    /// These bytes went to the album after it was listed, or so lately that the
    /// listing may miss them, as this copy.
    AlreadyThere(PublishedCopy),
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

/// One published gallery, as a RAWmakase catalog sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gallery {
    /// `/api/v2/album/<key>`
    pub album: String,
    /// Its folders and its own name, as Lightroom showed them; only the name
    /// for a gallery this plugin alone published to. `None` if neither is known.
    pub path: Option<Vec<String>>,
    /// The images recorded there, by the catalog's id of their photo.
    pub images: BTreeMap<i64, BTreeSet<String>>,
    /// Those whose photo was edited since what SmugMug has was exported.
    pub edited: BTreeMap<i64, BTreeSet<String>>,
}

/// A catalog file as it was read. Its app hands out ids in order and never
/// again, so counts below an earlier reading's mean it was restored or swapped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogId {
    pub path: PathBuf,
    /// The highest collection id handed out.
    pub collections: i64,
    /// The highest photo id handed out.
    pub photos: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionEntry {
    pub name: String,
    /// The set it is in.
    pub parent: Option<i64>,
    /// `set`, `collection`, `smart` or whatever else the catalog says.
    pub kind: String,
}

/// A collection id that is or was one of the plugin's own lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnList {
    /// The canonical role (`Needs republishing`, `Needs publishing`, `Never published`).
    pub name: String,
    /// The name it had at the last look (or accepted by the person).
    pub seen: String,
    /// Still active as one of the plugin's lists; false once retired.
    pub active: bool,
}

/// The catalog state a sync gate validated, checked again inside a claim's
/// write transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gate {
    pub catalog: CatalogId,
    pub revision: i64,
    pub fingerprint: String,
}

/// Galleries by photo, that the photo doesn't go to although it is in their
/// collections.
pub type Gaps = BTreeMap<i64, BTreeSet<String>>;

/// What the record remembers about one catalog's collections. All of it is by
/// the catalog's ids, and empty for another catalog, except `held`, `gaps` and
/// `marked` (keyed by photo UUID).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remembered {
    /// A refresh has finished at least once. Until then `seed` starts over.
    pub known: bool,
    /// The last refresh finished, so a sync may send.
    pub ready: bool,
    /// Counts went back or the file is another one at the same path, so refresh must hold unpublished
    /// photos and reset counts before sync may send.
    pub restored: bool,
    /// The catalog file moved and matched by name; next observe updates its path.
    pub moved: bool,
    /// The record was version 4 when it was opened (kept Needs republishing
    /// without remembering which collection it is), and no refresh has finished
    /// since.
    pub legacy: bool,
    /// Monotonic revision bumped by every change to remembered state.
    pub revision: i64,
    /// Every collection id that ever was one of the plugin's lists in this
    /// catalog, with its role, last-seen name, and whether it is still active.
    pub lists: BTreeMap<i64, OwnList>,
    /// The gallery each collection stands for. One to one.
    pub links: BTreeMap<i64, String>,
    /// The name each linked collection had at the last look.
    pub link_names: BTreeMap<i64, String>,
    /// The gallery and last-seen name of linked collections that went away. Undo
    /// can bring one back, and it is no new gallery then.
    pub former: BTreeMap<i64, (String, String)>,
    /// Photos the person set aside: held back from new Sync uploads everywhere.
    pub held: BTreeSet<i64>,
    /// Albums that lacked a photo of their collection when the plugin first saw
    /// it. Only those are left without it; others still get it.
    pub gaps: Gaps,
    /// `held` is from version 5, which set photos aside by itself too, and
    /// isn't sorted yet.
    pub old_holds: bool,
    /// What the plugin knows to be in each of its own lists (`photo -> confirmed`),
    /// where `confirmed` is set once the app confirmed the addition or a look saw
    /// it there. News ignores unconfirmed entries; "taken out" counts confirmed only.
    pub list_known: BTreeMap<i64, BTreeMap<i64, bool>>,
    /// Photos the person wants published again, edited or not.
    pub marked: BTreeSet<i64>,
}

/// What a refresh or sync found when it began, recorded together. Photos and
/// collections are the catalog's ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// Linked collections that are gone. Their links become former ones.
    pub gone: BTreeSet<i64>,
    /// New links. Either side already linked otherwise is an error.
    pub links: BTreeMap<i64, String>,
    /// Updated last-seen names for existing or new links.
    pub link_names: BTreeMap<i64, String>,
    /// Photos newly held back from new Sync uploads.
    pub hold: BTreeSet<i64>,
    /// Photos released from a hold.
    pub release: BTreeSet<i64>,
    /// New gaps.
    pub ignore: Gaps,
    /// Gaps that are over.
    pub unignore: Gaps,
    /// The holds of version 5 are sorted, for good.
    pub sorted: bool,
    /// Photos newly marked for republishing.
    pub marked: BTreeSet<i64>,
    /// Photos whose manual mark was taken back.
    pub unmarked: BTreeSet<i64>,
    /// Takes the place of what was known to be in the plugin's own lists.
    pub list_known: BTreeMap<i64, BTreeMap<i64, bool>>,
    /// Absent own lists to retire without forgetting their ids.
    pub retire_lists: BTreeSet<i64>,
    /// Resets remembered counts to the restored catalog's counts and clears `ready`.
    pub restored: bool,
}

/// What a finished refresh left in the plugin's own lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    /// By the list's collection. Takes the place of what was known there.
    pub lists: BTreeMap<i64, BTreeSet<i64>>,
}

/// A folder or gallery to create, written down before the request goes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Creation {
    pub id: i64,
    /// The node of the folder it goes in.
    pub parent: String,
    pub name: String,
    pub folder: bool,
    /// Its folders and name, for the person to recognize it by.
    pub shown: String,
    /// Seconds since 1970.
    pub started: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreationClaim {
    Go(Creation),
    /// The same one went out before and its outcome isn't known.
    Unsettled(Creation),
    /// The same one was created within the last hour. If SmugMug doesn't list
    /// it, its listing is behind.
    Recent,
}

/// What a RAWmakase catalog file says about the published photos.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogView {
    /// How many photos the catalog has, published or not.
    pub photos: usize,
    /// File names of the photos in `uuids`, by id. A virtual copy's ends with
    /// its copy name in brackets.
    pub names: BTreeMap<i64, String>,
    /// Every gallery with a recorded copy or path, so some have no photos.
    pub galleries: Vec<Gallery>,
    /// Every collection, by id.
    pub collections: BTreeMap<i64, CollectionEntry>,
    /// The photos in each collection that has any.
    pub members: BTreeMap<i64, BTreeSet<i64>>,
    /// The UUID of each photo that is in a collection, published, held, a gap, or marked.
    pub uuids: BTreeMap<i64, String>,
    /// One original photo's id and real file name, to check that the running
    /// app has this catalog open.
    pub sample: Option<(i64, String)>,
    pub id: CatalogId,
    /// Digest of `id`, `collections`, and `members`, checked before committing
    /// a seed or observation.
    pub fingerprint: String,
    pub remembered: Remembered,
}

pub type LedgerError = Box<dyn std::error::Error + Send + Sync>;

/// The plugin's own record, which RAWmakase doesn't keep.
pub trait Ledger: Send + Sync {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError>;
    /// The recorded copy for canonical image URI `image`, if any.
    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError>;
    /// How many photos have at least one published copy.
    fn published_photos(&self) -> Result<usize, LedgerError>;
    /// How far the record is. Read it before listing an album, and hand it to
    /// `begin_upload` with what the listing showed.
    fn mark(&self) -> Result<i64, LedgerError>;
    /// Claims a new image for the photo in this album, in one transaction, and
    /// claims the record for `owner` if it has none. Fails with `WrongOwner` if
    /// another member owns it; `StaleRevision`/`StaleCatalog` if `gate` moved
    /// before the write lock was acquired; `Unsettled` if any send for the
    /// photo, or of these bytes to this album, is unsettled; `AlreadyThere` if
    /// these bytes were sent there since `listed` or within the last hour, as
    /// SmugMug's listing can be behind.
    #[allow(clippy::too_many_arguments)]
    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_name: &str,
        file_md5: &str,
        listed: i64,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError>;
    /// Claims the replacement of an image that must still be this photo's, and
    /// claims the record for `owner` if it has none. Fails with `WrongOwner` if
    /// another member owns it; `StaleRevision`/`StaleCatalog` if `gate` moved;
    /// `Unsettled` if any send for the photo or the image, or of these bytes to
    /// the image's album, is unsettled; `AlreadyThere` if they went there for
    /// another photo within the last hour.
    #[allow(clippy::too_many_arguments)]
    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        gallery: Option<&str>,
        before: &str,
        file_name: &str,
        file_md5: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError>;
    /// SmugMug took the upload, by its reply or by the person's word: settles
    /// it and records the copy together. An image already recorded for another
    /// photo or album is an error, and leaves the send unsettled.
    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError>;
    /// SmugMug took the replacement, by its reply or by the person's word.
    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError>;
    /// The send had no effect: it never went out, SmugMug's direct reply
    /// declined it, or the person checked and said so.
    fn abandon(&self, id: i64) -> Result<(), LedgerError>;
    /// Oldest first.
    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError>;
    /// SmugMug holds the photo as it was at `at` (seconds since 1970) in
    /// `image`. An edit saved after that isn't published yet.
    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError>;
    /// Reads a RAWmakase catalog file, which may be open in the app. What was
    /// remembered is left out if the file is another one or its counts went
    /// back, except its `revision` and `legacy`.
    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError>;
    /// Starts remembering a catalog, in place of whatever was remembered.
    /// Another catalog drops every remembered id; the same catalog keeps
    /// `lists` (retiring any others). Holds, gaps and marks always survive.
    #[allow(clippy::too_many_arguments)]
    fn seed(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        links: &BTreeMap<i64, String>,
        link_names: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        gaps: &Gaps,
        lists: &BTreeMap<i64, OwnList>,
        list_known: &BTreeMap<i64, BTreeMap<i64, bool>>,
    ) -> Result<i64, LedgerError>;
    /// Records what was observed. Accepts a moved catalog if it matches by name
    /// and counts didn't go back, or a restored catalog when `observed.restored`
    /// is set. Returns the new revision.
    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError>;
    /// `None` before a refresh of `catalog` changes any collection, and what it
    /// left in the plugin's lists once all are changed. Returns the new
    /// revision.
    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError>;
    /// Replaces what is known to be in the plugin's own list `list` with
    /// `photos` (`photo -> confirmed`). Returns the new revision.
    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError>;
    /// Remembers the plugin's own list `name` at `collection`, keeping any
    /// earlier collection ids that ever were lists. Returns the new revision.
    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError>;
    /// Links a collection to a gallery and records the gallery's path. With
    /// `creation`, that is settled together with it. With `owner`, checks and
    /// claims the record for that member in the same transaction. With
    /// `fingerprint`, checks the catalog hasn't changed before commit; without
    /// it, the collection was made just now and is empty, so the gallery's old
    /// gaps are over. Returns the new revision.
    #[allow(clippy::too_many_arguments)]
    fn link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
        owner: Option<&str>,
    ) -> Result<i64, LedgerError>;
    /// Answers a list-in-doubt question: `Some(name)` keeps it active under its
    /// new remembered name; `None` retires its id so nothing is ever published
    /// from it. Returns the new revision.
    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError>;
    /// Answers a link-in-doubt question: `Some(name)` keeps the link under its
    /// new remembered name; `None` drops the link and holds `hold`. Returns the
    /// new revision.
    fn resolve_link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
        hold: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError>;
    /// The photo went out again to all its galleries.
    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError>;
    /// The SmugMug member whose galleries these are, once anything was sent,
    /// created or linked.
    fn owner(&self) -> Result<Option<String>, LedgerError>;
    /// Makes `member` the owner if there is none, and answers who is.
    fn claim_owner(&self, member: &str) -> Result<String, LedgerError>;
    /// Claims a creation and claims the record for `owner` if it has none.
    /// Fails with `WrongOwner` if another member owns it; `StaleRevision` or
    /// `StaleCatalog` if `gate` moved; `Unsettled` if one of the same kind,
    /// name and parent is, whichever export or run it came from.
    fn begin_creation(
        &self,
        parent: &str,
        name: &str,
        folder: bool,
        shown: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<CreationClaim, LedgerError>;
    /// It was created, or never was and may be tried again. By SmugMug's direct
    /// reply or the person's word.
    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError>;
    /// Oldest first.
    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError>;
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
