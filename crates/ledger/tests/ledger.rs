use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use contract::{
    Album, CatalogId, Claim, CollectionEntry, CreationClaim, Gate, Ledger, LedgerError, Observed,
    OwnList, Placed, PublishedCopy, Remembered, RemoteImage, SendKind,
};
use ledger::Store;
use rusqlite::{Connection, OpenFlags, params};
use tempfile::TempDir;

/// Claims right after the album was listed.
trait ClaimNow {
    fn claim_upload(&self, uuid: &str, album: &str, md5: &str) -> Result<Claim, LedgerError>;
    fn claim_replacement(
        &self,
        uuid: &str,
        image: &str,
        before: &str,
        md5: &str,
    ) -> Result<Claim, LedgerError>;
}

impl ClaimNow for Store {
    fn claim_upload(&self, uuid: &str, album: &str, md5: &str) -> Result<Claim, LedgerError> {
        self.begin_upload(
            uuid,
            &album_at(album),
            "a.jpg",
            md5,
            self.mark()?,
            "nicky",
            None,
        )
    }

    fn claim_replacement(
        &self,
        uuid: &str,
        image: &str,
        before: &str,
        md5: &str,
    ) -> Result<Claim, LedgerError> {
        self.begin_replacement(uuid, image, None, before, "a.jpg", md5, "nicky", None)
    }
}

fn album_at(uri: &str) -> Album {
    Album {
        uri: uri.into(),
        name: "Trip".into(),
        url: "https://example.com/Trip".into(),
    }
}

struct LrPhoto {
    id: i64,
    file_id: i64,
    root_path: String,
    path_from_root: String,
    idx_filename: String,
    base_name: String,
    extension: String,
    master_image: Option<i64>,
}

impl LrPhoto {
    fn simple(id: i64, root: &str, rel: &str, filename: &str) -> Self {
        let (base, ext) = filename.rsplit_once('.').unwrap_or((filename, ""));
        Self {
            id,
            file_id: id,
            root_path: root.into(),
            path_from_root: rel.into(),
            idx_filename: filename.into(),
            base_name: base.into(),
            extension: ext.into(),
            master_image: None,
        }
    }
}

struct LrCollection {
    id: i64,
    remote_id: Option<String>,
}

struct LrRemote {
    id: i64,
    photo_id: i64,
    collection_id: i64,
    remote_id: Option<String>,
    url: Option<String>,
}

struct RmkPhoto {
    id: i64,
    filename: String,
    original_path: String,
    master_id: Option<i64>,
    uuid: Option<String>,
}

impl RmkPhoto {
    fn simple(id: i64, root: &str, rel: &str, filename: &str, uuid: &str) -> Self {
        Self {
            id,
            filename: filename.into(),
            original_path: format!("{root}{rel}{filename}"),
            master_id: None,
            uuid: Some(uuid.into()),
        }
    }
}

fn create_lightroom_catalog(
    path: &Path,
    wal_mode: bool,
    photos: &[LrPhoto],
    collections: &[LrCollection],
    remotes: &[LrRemote],
) {
    let conn = Connection::open(path).unwrap();
    if wal_mode {
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    }
    conn.execute_batch(
        "CREATE TABLE AgLibraryRootFolder (
            id_local INTEGER PRIMARY KEY,
            absolutePath NOT NULL DEFAULT ''
        );
        CREATE TABLE AgLibraryFolder (
            id_local INTEGER PRIMARY KEY,
            rootFolder INTEGER NOT NULL DEFAULT 0,
            pathFromRoot NOT NULL DEFAULT ''
        );
        CREATE TABLE AgLibraryFile (
            id_local INTEGER PRIMARY KEY,
            folder INTEGER NOT NULL DEFAULT 0,
            baseName NOT NULL DEFAULT '',
            extension NOT NULL DEFAULT '',
            idx_filename NOT NULL DEFAULT ''
        );
        CREATE TABLE Adobe_images (
            id_local INTEGER PRIMARY KEY,
            masterImage INTEGER,
            rootFile INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE AgLibraryPublishedCollection (
            id_local INTEGER PRIMARY KEY,
            name NOT NULL DEFAULT '',
            parent INTEGER,
            remoteCollectionId
        );
        CREATE TABLE AgRemotePhoto (
            id_local INTEGER PRIMARY KEY,
            collection INTEGER NOT NULL DEFAULT 0,
            photo INTEGER NOT NULL DEFAULT 0,
            remoteId,
            url
        );",
    )
    .unwrap();

    let mut roots: BTreeMap<String, i64> = BTreeMap::new();
    let mut folders: BTreeMap<(i64, String), i64> = BTreeMap::new();

    for p in photos {
        let next_root_id = (roots.len() + 1) as i64;
        let root_id = *roots.entry(p.root_path.clone()).or_insert_with(|| {
            conn.execute(
                "INSERT INTO AgLibraryRootFolder (id_local, absolutePath) VALUES (?1, ?2)",
                params![next_root_id, p.root_path],
            )
            .unwrap();
            next_root_id
        });
        let next_folder_id = (folders.len() + 1) as i64;
        let folder_id = *folders
            .entry((root_id, p.path_from_root.clone()))
            .or_insert_with(|| {
                conn.execute(
                    "INSERT INTO AgLibraryFolder (id_local, rootFolder, pathFromRoot)
                     VALUES (?1, ?2, ?3)",
                    params![next_folder_id, root_id, p.path_from_root],
                )
                .unwrap();
                next_folder_id
            });
        conn.execute(
            "INSERT OR IGNORE INTO AgLibraryFile (id_local, folder, baseName, extension, idx_filename)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![p.file_id, folder_id, p.base_name, p.extension, p.idx_filename],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO Adobe_images (id_local, masterImage, rootFile)
             VALUES (?1, ?2, ?3)",
            params![p.id, p.master_image, p.file_id],
        )
        .unwrap();
    }
    for c in collections {
        conn.execute(
            "INSERT INTO AgLibraryPublishedCollection (id_local, remoteCollectionId)
             VALUES (?1, ?2)",
            params![c.id, c.remote_id],
        )
        .unwrap();
    }
    for r in remotes {
        conn.execute(
            "INSERT INTO AgRemotePhoto (id_local, collection, photo, remoteId, url)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![r.id, r.collection_id, r.photo_id, r.remote_id, r.url],
        )
        .unwrap();
    }
}

fn create_rawmakase_catalog(path: &Path, include_photo_uuids: bool, photos: &[RmkPhoto]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE photos (
            id INTEGER PRIMARY KEY,
            filename TEXT NOT NULL,
            original_path TEXT NOT NULL,
            master_id INTEGER
        );",
    )
    .unwrap();
    if include_photo_uuids {
        conn.execute_batch(
            "CREATE TABLE photo_uuids (
                photo INTEGER PRIMARY KEY REFERENCES photos(id) ON DELETE CASCADE,
                uuid TEXT NOT NULL UNIQUE
            );",
        )
        .unwrap();
    }
    for p in photos {
        conn.execute(
            "INSERT INTO photos (id, filename, original_path, master_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![p.id, p.filename, p.original_path, p.master_id],
        )
        .unwrap();
        if include_photo_uuids && let Some(uuid) = &p.uuid {
            conn.execute(
                "INSERT INTO photo_uuids (photo, uuid) VALUES (?1, ?2)",
                params![p.id, uuid],
            )
            .unwrap();
        }
    }
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = fs::read(entry.path()).unwrap();
        map.insert(name, bytes);
    }
    map
}

fn record_via_upload(store: &Store, photo_uuid: &str, album: &str, image: &str, url: Option<&str>) {
    // Each photo is a file of its own.
    let Claim::Go(sending) = store
        .claim_upload(photo_uuid, album, &format!("md5 of {image}"))
        .unwrap()
    else {
        panic!("expected Claim::Go for {photo_uuid} in {album}");
    };
    store
        .finish_upload(
            sending.id,
            &RemoteImage {
                uri: image.into(),
                url: url.map(str::to_owned),
            },
        )
        .unwrap();
}

fn sample_pair(dir: &Path, wal_lr: bool) -> (PathBuf, PathBuf) {
    let lr_path = dir.join("sample.lrcat");
    let rmk_path = dir.join("sample.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        wal_lr,
        &[
            LrPhoto {
                id: 10,
                file_id: 100,
                root_path: "/photos/".into(),
                path_from_root: "2024/01/".into(),
                idx_filename: "IMG_0001.CR3".into(),
                base_name: "IMG_0001".into(),
                extension: "CR3".into(),
                master_image: None,
            },
            // Virtual copy sharing rootFile=100, with its own Adobe_images.id_local
            LrPhoto {
                id: 11,
                file_id: 100,
                root_path: "/photos/".into(),
                path_from_root: "2024/01/".into(),
                idx_filename: "IMG_0001.CR3".into(),
                base_name: "IMG_0001".into(),
                extension: "CR3".into(),
                master_image: Some(10),
            },
            // Photo with empty idx_filename, falling back to baseName.extension
            LrPhoto {
                id: 20,
                file_id: 200,
                root_path: "/photos/".into(),
                path_from_root: String::new(),
                idx_filename: String::new(),
                base_name: "DSC_0020".into(),
                extension: "NEF".into(),
                master_image: None,
            },
        ],
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB001".into()),
            },
            LrCollection {
                id: 2,
                remote_id: Some("/album/ALB002".into()),
            },
            LrCollection {
                id: 3,
                remote_id: Some("flickr-set-99".into()),
            },
        ],
        &[
            // Photo 10 published in two galleries
            LrRemote {
                id: 1,
                photo_id: 10,
                collection_id: 1,
                remote_id: Some("/image/IMG0001".into()),
                url: Some("https://example.smugmug.com/g1/i-IMG0001".into()),
            },
            LrRemote {
                id: 2,
                photo_id: 10,
                collection_id: 2,
                remote_id: Some("/image/IMG0002-0".into()),
                url: Some("https://example.smugmug.com/g2/i-IMG0002".into()),
            },
            // Virtual copy published separately
            LrRemote {
                id: 3,
                photo_id: 11,
                collection_id: 1,
                remote_id: Some("/image/IMG0003".into()),
                url: Some("https://example.smugmug.com/g1/i-IMG0003".into()),
            },
            // Photo 20 using baseName.extension fallback
            LrRemote {
                id: 4,
                photo_id: 20,
                collection_id: 2,
                remote_id: Some("/image/IMG0004".into()),
                url: None,
            },
            // Flickr row (plain numeric remoteId)
            LrRemote {
                id: 5,
                photo_id: 10,
                collection_id: 3,
                remote_id: Some("9876543210".into()),
                url: Some("https://flickr.com/photos/user/9876543210".into()),
            },
        ],
    );

    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto {
                id: 10,
                filename: "IMG_0001.CR3".into(),
                original_path: "/photos/2024/01/IMG_0001.CR3".into(),
                master_id: None,
                uuid: Some("uuid-master-10".into()),
            },
            RmkPhoto {
                id: 11,
                filename: "IMG_0001.CR3".into(),
                original_path: "/photos/2024/01/IMG_0001.CR3".into(),
                master_id: Some(10),
                uuid: Some("uuid-vcopy-11".into()),
            },
            RmkPhoto {
                id: 20,
                filename: "DSC_0020.NEF".into(),
                original_path: "/photos/DSC_0020.NEF".into(),
                master_id: None,
                uuid: Some("uuid-photo-20".into()),
            },
        ],
    );

    (lr_path, rmk_path)
}

// ---- Point 1: Sends lifecycle, concurrency, partial unique indexes, history ----

#[test]
fn sends_upload_replacement_claims_finish_abandon_and_history() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("ledger.sqlite");
    let store = Store::open(&db_path).unwrap();

    assert_eq!(store.published_photos().unwrap(), 0);
    assert!(store.unsettled().unwrap().is_empty());

    // Begin upload -> Go; second upload for same photo+album -> Unsettled(first).
    let first = match store
        .claim_upload(
            "u1",
            "/api/v2/album/ALB1",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    assert_eq!(first.what, SendKind::Upload);
    assert_eq!(first.album, "/api/v2/album/ALB1");
    assert_eq!(first.gallery.as_deref(), Some("Trip"));
    assert_eq!(first.link.as_deref(), Some("https://example.com/Trip"));
    assert_eq!(first.file_name, "a.jpg");
    assert!(first.started > 0);
    assert_eq!(
        store
            .claim_upload(
                "u1",
                "/api/v2/album/ALB1",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            )
            .unwrap(),
        Claim::Unsettled(first.clone())
    );
    assert_eq!(store.unsettled().unwrap(), vec![first.clone()]);

    // One pending send per photo, whatever the album.
    let elsewhere = store
        .claim_upload("u1", "/api/v2/album/ALB2", "cccc")
        .unwrap();
    assert_eq!(elsewhere, Claim::Unsettled(first.clone()));

    // Finish first upload with serial suffix -> canonicalized, settled, copy recorded.
    store
        .finish_upload(
            first.id,
            &RemoteImage {
                uri: "/api/v2/image/IMG1-0".into(),
                url: Some("https://example.com/img1".into()),
            },
        )
        .unwrap();
    assert_eq!(store.published_photos().unwrap(), 1);
    assert_eq!(
        store.copies_of("u1").unwrap(),
        vec![PublishedCopy {
            photo_uuid: "u1".into(),
            album: "/api/v2/album/ALB1".into(),
            image: "/api/v2/image/IMG1".into(),
            url: Some("https://example.com/img1".into()),
        }]
    );

    // Repeating finish_upload for the same settled send and image (even with serial) is harmless.
    store
        .finish_upload(
            first.id,
            &RemoteImage {
                uri: "/api/v2/image/IMG1-2".into(),
                url: Some("https://example.com/img1".into()),
            },
        )
        .unwrap();

    // abandon never undoes a finished send.
    assert!(store.abandon(first.id).is_err());
    assert_eq!(store.copies_of("u1").unwrap().len(), 1);

    // Uploading again to the same photo+album now returns Changed.
    assert_eq!(
        store
            .claim_upload(
                "u1",
                "/api/v2/album/ALB1",
                "dddddddddddddddddddddddddddddddd"
            )
            .unwrap(),
        Claim::Changed
    );

    // Once it is settled, the photo may go to another album.
    let second = match store
        .claim_upload(
            "u1",
            "/api/v2/album/ALB2",
            "cccccccccccccccccccccccccccccccc",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    assert_eq!(store.unsettled().unwrap(), vec![second.clone()]);

    // finish_upload with an image already recorded for a different album fails and leaves send unsettled.
    assert!(
        store
            .finish_upload(
                second.id,
                &RemoteImage {
                    uri: "/api/v2/image/IMG1".into(),
                    url: None,
                },
            )
            .is_err()
    );
    assert_eq!(store.unsettled().unwrap(), vec![second.clone()]);

    // Abandoning second send settles it and allows a fresh upload to ALB2.
    store.abandon(second.id).unwrap();
    assert!(store.unsettled().unwrap().is_empty());
    let retry = match store
        .claim_upload(
            "u1",
            "/api/v2/album/ALB2",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go after abandon, got {other:?}"),
    };
    store.abandon(retry.id).unwrap();

    // Replacement on wrong photo_uuid or unrecorded image -> Changed.
    let before = "11111111111111111111111111111111";
    assert_eq!(
        store
            .claim_replacement(
                "u-wrong",
                "/api/v2/image/IMG1",
                before,
                "22222222222222222222222222222222"
            )
            .unwrap(),
        Claim::Changed
    );
    assert_eq!(
        store
            .claim_replacement(
                "u1",
                "/api/v2/image/MISSING",
                before,
                "22222222222222222222222222222222"
            )
            .unwrap(),
        Claim::Changed
    );

    // Valid replacement (with serial suffix) -> Go; overlapping replace or upload -> Unsettled.
    let rep = match store
        .claim_replacement(
            "u1",
            "/api/v2/image/IMG1-3",
            "11111111111111111111111111111111",
            "22222222222222222222222222222222",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    assert_eq!(
        rep.what,
        SendKind::Replace {
            image: "/api/v2/image/IMG1".into(),
            before: before.into(),
            backup: None,
        }
    );
    // Same image (even for another photo) -> Unsettled.
    assert_eq!(
        store
            .claim_replacement(
                "u-other",
                "/api/v2/image/IMG1",
                before,
                "33333333333333333333333333333333"
            )
            .unwrap(),
        Claim::Unsettled(rep.clone())
    );
    // Same photo+album upload while replacement is unsettled -> Unsettled.
    assert_eq!(
        store
            .claim_upload(
                "u1",
                "/api/v2/album/ALB1",
                "44444444444444444444444444444444"
            )
            .unwrap(),
        Claim::Unsettled(rep.clone())
    );

    store.finish_replacement(rep.id).unwrap();
    assert!(store.unsettled().unwrap().is_empty());
    // abandon never undoes a finished replacement.
    assert!(store.abandon(rep.id).is_err());

    // Settled rows remain as history, storing `before` in `backup_md5` and NULL in `backup_path`,
    // and partial unique indexes enforce unsettled uniqueness directly in SQLite.
    let raw = Connection::open(&db_path).unwrap();
    let (bp, bm, state): (Option<String>, String, String) = raw
        .query_row(
            "SELECT backup_path, backup_md5, state FROM sends WHERE id = ?1",
            [rep.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(bp, None);
    assert_eq!(bm, "11111111111111111111111111111111");
    assert_eq!(state, "finished");

    // Verify partial unique indexes reject duplicate unsettled rows at SQL level.
    let u_send = match store
        .claim_upload(
            "u2",
            "/api/v2/album/ALB9",
            "55555555555555555555555555555555",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    let dup_photo = raw.execute(
        "INSERT INTO sends (photo_uuid, kind, album, file_name, file_md5, started)
         VALUES ('u2', 'upload', '/api/v2/album/ALB8', 'a.jpg', 'abc', 1)",
        [],
    );
    assert!(
        dup_photo
            .unwrap_err()
            .to_string()
            .contains("UNIQUE constraint"),
        "partial unique index must reject a photo's second unsettled send"
    );
    store.abandon(u_send.id).unwrap();

    let r_send = match store
        .claim_replacement(
            "u1",
            "/api/v2/image/IMG1",
            before,
            "66666666666666666666666666666666",
        )
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    let dup_image = raw.execute(
        "INSERT INTO sends (photo_uuid, kind, album, image, file_name, file_md5, started)
         VALUES ('u99', 'replace', '/api/v2/album/OTHER', '/api/v2/image/IMG1', 'a.jpg', 'abc', 1)",
        [],
    );
    assert!(
        dup_image
            .unwrap_err()
            .to_string()
            .contains("UNIQUE constraint"),
        "partial unique index must reject duplicate unsettled image"
    );
    store.finish_replacement(r_send.id).unwrap();
}

#[test]
fn sends_are_atomic_across_concurrent_handles() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("concurrent.sqlite");
    let store_a = Arc::new(Store::open(&db_path).unwrap());
    let store_b = Arc::new(Store::open(&db_path).unwrap());

    let mut handles = Vec::new();
    for i in 0..8 {
        let store = if i % 2 == 0 {
            Arc::clone(&store_a)
        } else {
            Arc::clone(&store_b)
        };
        handles.push(thread::spawn(move || {
            store
                .claim_upload("shared-photo", "/api/v2/album/ALB1", &format!("{i:032x}"))
                .unwrap()
        }));
    }

    let claims: Vec<Claim> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let go_count = claims.iter().filter(|c| matches!(c, Claim::Go(_))).count();
    let unsettled_count = claims
        .iter()
        .filter(|c| matches!(c, Claim::Unsettled(_)))
        .count();
    assert_eq!(go_count, 1, "exactly one caller must win Claim::Go");
    assert_eq!(unsettled_count, 7);
}

// ---- Point 2: Canonical URIs at every way in, refuse malformed ----

#[test]
fn malformed_image_and_album_uris_are_refused() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    for bad_album in [
        "",
        "/album/ALB1",
        "/api/v2/album/",
        "/api/v2/album/ALB-0",
        "/api/v2/album/ALB_1",
        "/api/v2/album/ALB1/extra",
        "/api/v2/image/ALB1",
    ] {
        assert!(
            store.claim_upload("u1", bad_album, "abcd").is_err(),
            "expected malformed album {bad_album:?} to be refused"
        );
    }

    let send = match store
        .claim_upload("u1", "/api/v2/album/ALB1", "abcd")
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    for bad_image in [
        "",
        "/image/IMG1",
        "/api/v2/image/",
        "/api/v2/image/IMG1-",
        "/api/v2/image/IMG1-abc",
        "/api/v2/image/IMG1-0-1",
        "/api/v2/image/-0",
        "/api/v2/image/IMG_1",
        "/api/v2/image/IMG1/extra",
        "/api/v2/album/IMG1",
    ] {
        assert!(
            store
                .finish_upload(
                    send.id,
                    &RemoteImage {
                        uri: bad_image.into(),
                        url: None,
                    },
                )
                .is_err(),
            "expected malformed image {bad_image:?} to be refused in finish_upload"
        );
        assert!(
            store
                .claim_replacement("u1", bad_image, "00", "abcd")
                .is_err(),
            "expected malformed image {bad_image:?} to be refused in begin_replacement"
        );
    }
    // Send remained unsettled after rejected finish_upload calls.
    assert_eq!(store.unsettled().unwrap().len(), 1);
}

// ---- Point 3: Import conflicts grouped by canonical image ----

#[test]
fn import_groups_lightroom_conflicts_by_canonical_image_and_records_none() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("conflict.lrcat");
    let rmk_path = dir.path().join("conflict.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto::simple(1, "/p/", "", "A.DNG"),
            LrPhoto::simple(2, "/p/", "", "B.DNG"),
            LrPhoto::simple(3, "/p/", "", "C.DNG"),
        ],
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB1".into()),
            },
            LrCollection {
                id: 2,
                remote_id: Some("/album/ALB2".into()),
            },
        ],
        &[
            // Clean photo
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/CLEAN1".into()),
                url: None,
            },
            // Conflict 1: same canonical image (with/without serial) claimed by different photos
            LrRemote {
                id: 2,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/DUPPHOTO".into()),
                url: None,
            },
            LrRemote {
                id: 3,
                photo_id: 2,
                collection_id: 1,
                remote_id: Some("/image/DUPPHOTO-0".into()),
                url: None,
            },
            // Conflict 2: same canonical image claimed by same photo in different albums
            LrRemote {
                id: 4,
                photo_id: 3,
                collection_id: 1,
                remote_id: Some("/image/DUPALB".into()),
                url: None,
            },
            LrRemote {
                id: 5,
                photo_id: 3,
                collection_id: 2,
                remote_id: Some("/image/DUPALB-2".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "A.DNG", "u1"),
            RmkPhoto::simple(2, "/p/", "", "B.DNG", "u2"),
            RmkPhoto::simple(3, "/p/", "", "C.DNG", "u3"),
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let preview = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(preview.matched, 1);
    assert_eq!(preview.problems.len(), 2);

    let applied = store
        .import(&lr_path, &rmk_path, Some(&preview.plan))
        .unwrap();
    assert_eq!(applied, preview);

    // Only CLEAN1 recorded; neither conflicting image recorded for any photo.
    assert_eq!(store.copies_of("u1").unwrap().len(), 1);
    assert_eq!(
        store.copies_of("u1").unwrap()[0].image,
        "/api/v2/image/CLEAN1"
    );
    assert!(store.copies_of("u2").unwrap().is_empty());
    assert!(store.copies_of("u3").unwrap().is_empty());
}

// ---- Point 4 & 5: Re-import UUID remapping (moves plugin copies too), ambiguity, master/VC, missing ----

#[test]
fn reimport_remaps_unambiguous_uuids_including_plugin_copies_and_rejects_ambiguous() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_v1 = dir.path().join("v1.rawmakase");
    let rmk_v2 = dir.path().join("v2.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            // Photo 1: clean re-import
            LrPhoto::simple(1, "/p/", "", "ONE.CR3"),
            // Photos 2 & 3: will be ambiguous (both old_2 and old_3 claim new_2? Or old_2 split across 2 & 3)
            LrPhoto::simple(2, "/p/", "", "TWO.CR3"),
            LrPhoto::simple(3, "/p/", "", "THREE.CR3"),
        ],
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB1".into()),
            },
            LrCollection {
                id: 2,
                remote_id: Some("/album/ALB2".into()),
            },
        ],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG1".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 2,
                collection_id: 1,
                remote_id: Some("/image/IMG2".into()),
                url: None,
            },
            LrRemote {
                id: 3,
                photo_id: 3,
                collection_id: 2,
                remote_id: Some("/image/IMG3".into()),
                url: None,
            },
        ],
    );

    create_rawmakase_catalog(
        &rmk_v1,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "old-1"),
            RmkPhoto::simple(2, "/p/", "", "TWO.CR3", "old-2"),
            RmkPhoto::simple(3, "/p/", "", "THREE.CR3", "old-3"),
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let p1 = store.import(&lr_path, &rmk_v1, None).unwrap();
    store.import(&lr_path, &rmk_v1, Some(&p1.plan)).unwrap();

    // Plugin adds an extra copy of old-1 (not in Lightroom) AND a copy of an unrelated photo old-orphan.
    record_via_upload(
        &store,
        "old-1",
        "/api/v2/album/LOCAL",
        "/api/v2/image/LOC1",
        None,
    );
    record_via_upload(
        &store,
        "old-orphan",
        "/api/v2/album/LOCAL",
        "/api/v2/image/ORPH1",
        None,
    );

    // Corrupt ledger for old-2/old-3 ambiguity test: record IMG3 under old-2 as well (wait: IMG3 is already old-3).
    // Instead, make an ambiguous 2->1 case by replacing IMG3's recorded photo_uuid with old-2 in a fresh test below,
    // and here test old-2 split across two new UUIDs (new-2 and new-3):
    let raw = Connection::open(dir.path().join("ledger.sqlite")).unwrap();
    raw.execute(
        "UPDATE published_copies SET photo_uuid = 'old-2' WHERE image = '/api/v2/image/IMG3'",
        [],
    )
    .unwrap();
    drop(raw);

    // Re-imported RAWmakase catalog with brand-new UUIDs:
    // - old-1 -> new-1 (unambiguous!)
    // - old-2 -> {new-2, new-3} (ambiguous! must stay put and become problems)
    // - old-orphan is not in rmk_v2 -> counted in `missing` (along with un-remapped old-2!)
    create_rawmakase_catalog(
        &rmk_v2,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "new-1"),
            RmkPhoto::simple(2, "/p/", "", "TWO.CR3", "new-2"),
            RmkPhoto::simple(3, "/p/", "", "THREE.CR3", "new-3"),
        ],
    );

    let preview = store.import(&lr_path, &rmk_v2, None).unwrap();
    assert_eq!(preview.matched, 1);
    assert_eq!(preview.problems.len(), 2);
    // Missing recorded photos after import: old-2 (stayed put) and old-orphan -> 2!
    assert_eq!(preview.missing, 2);

    let applied = store
        .import(&lr_path, &rmk_v2, Some(&preview.plan))
        .unwrap();
    assert_eq!(applied, preview);

    // ALL of old-1's copies moved to new-1, including the plugin-added LOC1!
    assert!(store.copies_of("old-1").unwrap().is_empty());
    let new1_images: Vec<String> = store
        .copies_of("new-1")
        .unwrap()
        .into_iter()
        .map(|c| c.image)
        .collect();
    assert_eq!(
        new1_images,
        vec!["/api/v2/image/IMG1", "/api/v2/image/LOC1"]
    );

    // Ambiguous old-2 stayed put; new-2 and new-3 got nothing.
    assert_eq!(store.copies_of("old-2").unwrap().len(), 2);
    assert!(store.copies_of("new-2").unwrap().is_empty());
    assert!(store.copies_of("new-3").unwrap().is_empty());
    // Orphan stayed put.
    assert_eq!(store.copies_of("old-orphan").unwrap().len(), 1);
}

#[test]
fn reimport_rejects_reverse_ambiguity_two_old_uuids_to_one_new() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_v2 = dir.path().join("v2.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[LrPhoto::simple(1, "/p/", "", "ONE.CR3")],
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB1".into()),
            },
            LrCollection {
                id: 2,
                remote_id: Some("/album/ALB2".into()),
            },
        ],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG1".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 1,
                collection_id: 2,
                remote_id: Some("/image/IMG2".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_v2,
        true,
        &[RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "new-1")],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // Two distinct old UUIDs both claim images that belong to new-1 -> ambiguous!
    record_via_upload(
        &store,
        "old-a",
        "/api/v2/album/ALB1",
        "/api/v2/image/IMG1",
        None,
    );
    record_via_upload(
        &store,
        "old-b",
        "/api/v2/album/ALB2",
        "/api/v2/image/IMG2",
        None,
    );

    let preview = store.import(&lr_path, &rmk_v2, None).unwrap();
    assert_eq!(preview.matched, 0);
    assert_eq!(preview.problems.len(), 2);
    assert_eq!(preview.missing, 2);

    store
        .import(&lr_path, &rmk_v2, Some(&preview.plan))
        .unwrap();
    assert_eq!(store.copies_of("old-a").unwrap().len(), 1);
    assert_eq!(store.copies_of("old-b").unwrap().len(), 1);
    assert!(store.copies_of("new-1").unwrap().is_empty());
}

#[test]
fn master_virtual_copy_difference_is_not_matched_and_not_reimport() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_path = dir.path().join("rmk.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto {
                id: 10,
                file_id: 100,
                root_path: "/p/".into(),
                path_from_root: "".into(),
                idx_filename: "IMG.CR3".into(),
                base_name: "IMG".into(),
                extension: "CR3".into(),
                master_image: None,
            },
            LrPhoto {
                id: 11,
                file_id: 100,
                root_path: "/p/".into(),
                path_from_root: "".into(),
                idx_filename: "IMG.CR3".into(),
                base_name: "IMG".into(),
                extension: "CR3".into(),
                master_image: Some(10),
            },
            LrPhoto::simple(20, "/p/", "", "OTHER.CR3"),
        ],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB1".into()),
        }],
        &[
            LrRemote {
                id: 1,
                photo_id: 10,
                collection_id: 1,
                remote_id: Some("/image/IMGM".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 11,
                collection_id: 1,
                remote_id: Some("/image/IMGV".into()),
                url: None,
            },
            LrRemote {
                id: 3,
                photo_id: 20,
                collection_id: 1,
                remote_id: Some("/image/IMGO".into()),
                url: None,
            },
        ],
    );

    // In RAWmakase, virtual copy 11 was promoted to master (Set Copy as Master):
    // id=10 now has master_id=11, id=11 has master_id=None.
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto {
                id: 10,
                filename: "IMG.CR3".into(),
                original_path: "/p/IMG.CR3".into(),
                master_id: Some(11),
                uuid: Some("new-10".into()),
            },
            RmkPhoto {
                id: 11,
                filename: "IMG.CR3".into(),
                original_path: "/p/IMG.CR3".into(),
                master_id: None,
                uuid: Some("new-11".into()),
            },
            RmkPhoto::simple(20, "/p/", "", "OTHER.CR3", "u-20"),
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // Pre-record IMGM under an old UUID to confirm it is NOT remapped when master_id differs.
    record_via_upload(
        &store,
        "old-10",
        "/api/v2/album/ALB1",
        "/api/v2/image/IMGM",
        None,
    );

    let report = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(report.matched, 1); // Only photo 20 matched
    assert_eq!(report.problems.len(), 2);

    store
        .import(&lr_path, &rmk_path, Some(&report.plan))
        .unwrap();
    // old-10 was NOT remapped to new-10!
    assert_eq!(store.copies_of("old-10").unwrap().len(), 1);
    assert!(store.copies_of("new-10").unwrap().is_empty());
    assert!(store.copies_of("new-11").unwrap().is_empty());
}

// ---- Point 6: Stronger photo match (original_path + master_id) ----

#[test]
fn original_path_mismatch_is_problem_not_match() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_path = dir.path().join("rmk.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto::simple(1, "/vol/", "2024/", "A.DNG"),
            LrPhoto::simple(2, "/vol/", "2024/", "B.DNG"),
            LrPhoto::simple(3, "/vol/", "2024/", "C.DNG"),
        ],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB1".into()),
        }],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG1".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 2,
                collection_id: 1,
                remote_id: Some("/image/IMG2".into()),
                url: None,
            },
            LrRemote {
                id: 3,
                photo_id: 3,
                collection_id: 1,
                remote_id: Some("/image/IMG3".into()),
                url: None,
            },
        ],
    );

    // Same id and filename for photo 3, but different original_path!
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto::simple(1, "/vol/", "2024/", "A.DNG", "u1"),
            RmkPhoto::simple(2, "/vol/", "2024/", "B.DNG", "u2"),
            RmkPhoto::simple(3, "/other-drive/", "2024/", "C.DNG", "u3"),
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let report = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(report.matched, 2);
    assert_eq!(report.problems.len(), 1);
    assert!(
        report.problems[0].contains("path"),
        "got: {}",
        report.problems[0]
    );

    store
        .import(&lr_path, &rmk_path, Some(&report.plan))
        .unwrap();
    assert!(store.copies_of("u3").unwrap().is_empty());
}

// ---- Point 7: Approved plan check, recomputation inside tx, unsettled send refusal ----

#[test]
fn import_requires_matching_plan_and_no_unsettled_sends() {
    let dir = TempDir::new().unwrap();
    let (lr_path, rmk_path) = sample_pair(dir.path(), false);
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    let preview = store.import(&lr_path, &rmk_path, None).unwrap();
    assert!(!preview.plan.is_empty());
    assert_eq!(store.published_photos().unwrap(), 0);

    // Stable across repeated dry runs.
    let preview2 = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(preview.plan, preview2.plan);

    // Wrong plan string is refused and writes nothing.
    let bad = store
        .import(&lr_path, &rmk_path, Some("0000000000000000"))
        .unwrap_err();
    assert!(
        bad.to_string().to_lowercase().contains("plan"),
        "got: {bad}"
    );
    assert_eq!(store.published_photos().unwrap(), 0);

    // Unsettled send refuses even with the exact right plan!
    let send = match store
        .claim_upload("some-other-photo", "/api/v2/album/ALB9", "abcd")
        .unwrap()
    {
        Claim::Go(s) => s,
        other => panic!("expected Go, got {other:?}"),
    };
    let err = store
        .import(&lr_path, &rmk_path, Some(&preview.plan))
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unsettled"),
        "expected unsettled error, got: {err}"
    );
    assert_eq!(store.published_photos().unwrap(), 0);

    // Dry run still works while a send is unsettled.
    assert_eq!(
        store.import(&lr_path, &rmk_path, None).unwrap().plan,
        preview.plan
    );

    store.abandon(send.id).unwrap();

    // If the ledger changes before apply, the earlier plan is stale and refused!
    record_via_upload(
        &store,
        "uuid-photo-20",
        "/api/v2/album/ALB002",
        "/api/v2/image/IMG0004",
        None,
    );
    let stale = store
        .import(&lr_path, &rmk_path, Some(&preview.plan))
        .unwrap_err();
    assert!(
        stale.to_string().to_lowercase().contains("plan"),
        "expected stale plan error, got: {stale}"
    );

    // Fresh preview produces a new plan, which now succeeds.
    let fresh = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_ne!(fresh.plan, preview.plan);
    assert_eq!(fresh.already_known, 1);

    // If the RAWmakase catalog changes between preview and apply, the plan is refused.
    let rmk_conn = Connection::open(&rmk_path).unwrap();
    rmk_conn
        .execute(
            "UPDATE photo_uuids SET uuid = 'uuid-master-10-changed' WHERE photo = 10",
            [],
        )
        .unwrap();
    drop(rmk_conn);
    let drifted = store
        .import(&lr_path, &rmk_path, Some(&fresh.plan))
        .unwrap_err();
    assert!(
        drifted.to_string().to_lowercase().contains("plan"),
        "expected plan mismatch after catalog change, got: {drifted}"
    );

    let after_drift = store.import(&lr_path, &rmk_path, None).unwrap();
    let applied = store
        .import(&lr_path, &rmk_path, Some(&after_drift.plan))
        .unwrap();
    assert_eq!(applied, after_drift);
    assert_eq!(store.published_photos().unwrap(), 3);
}

#[test]
fn live_uuid_conflict_and_malformed_lightroom_uri_are_reported_not_remapped() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_path = dir.path().join("rmk.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto {
                id: 10,
                file_id: 100,
                root_path: "/p/".into(),
                path_from_root: "".into(),
                idx_filename: "IMG.CR3".into(),
                base_name: "IMG".into(),
                extension: "CR3".into(),
                master_image: None,
            },
            LrPhoto {
                id: 11,
                file_id: 100,
                root_path: "/p/".into(),
                path_from_root: "".into(),
                idx_filename: "IMG.CR3".into(),
                base_name: "IMG".into(),
                extension: "CR3".into(),
                master_image: Some(10),
            },
        ],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB1".into()),
        }],
        &[
            LrRemote {
                id: 1,
                photo_id: 11,
                collection_id: 1,
                remote_id: Some("/image/IMGVC".into()),
                url: None,
            },
            // Malformed SmugMug image URI in Lightroom
            LrRemote {
                id: 2,
                photo_id: 10,
                collection_id: 1,
                remote_id: Some("/image/BAD_KEY".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto {
                id: 10,
                filename: "IMG.CR3".into(),
                original_path: "/p/IMG.CR3".into(),
                master_id: None,
                uuid: Some("uuid-master".into()),
            },
            RmkPhoto {
                id: 11,
                filename: "IMG.CR3".into(),
                original_path: "/p/IMG.CR3".into(),
                master_id: Some(10),
                uuid: Some("uuid-vcopy".into()),
            },
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // Ledger has IMGVC recorded under uuid-master (which is still live in rmk),
    // while Lightroom claims it for uuid-vcopy -> must NOT remap uuid-master to uuid-vcopy.
    record_via_upload(
        &store,
        "uuid-master",
        "/api/v2/album/ALB1",
        "/api/v2/image/IMGVC",
        None,
    );

    let report = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(report.published, 2);
    assert_eq!(report.matched, 0);
    assert_eq!(report.already_known, 1);
    assert_eq!(report.missing, 0);
    assert_eq!(report.problems.len(), 2);

    store
        .import(&lr_path, &rmk_path, Some(&report.plan))
        .unwrap();
    assert_eq!(store.copies_of("uuid-master").unwrap().len(), 1);
    assert!(store.copies_of("uuid-vcopy").unwrap().is_empty());
}

// ---- Retained core invariants: byte-identical sources, wrong pair, validation, WAL, caps, schema ----

#[test]
fn match_virtual_copy_two_galleries_flickr_and_dry_run_byte_identical() {
    let sources_dir = TempDir::new().unwrap();
    let ledger_dir = TempDir::new().unwrap();
    let (lr_path, rmk_path) = sample_pair(sources_dir.path(), true);

    let before = dir_snapshot(sources_dir.path());
    assert_eq!(
        before.keys().cloned().collect::<Vec<_>>(),
        vec!["sample.lrcat", "sample.rawmakase"]
    );

    let store = Store::open(ledger_dir.path().join("ledger.sqlite")).unwrap();

    let dry = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(dry.published, 4);
    assert_eq!(dry.matched, 4);
    assert_eq!(dry.photos, 3);
    assert_eq!(dry.galleries, 2);
    assert_eq!(dry.other_services, 1);
    assert_eq!(dry.already_known, 0);
    assert_eq!(dry.missing, 0);
    assert!(dry.problems.is_empty());
    assert!(store.copies_of("uuid-master-10").unwrap().is_empty());

    let applied = store.import(&lr_path, &rmk_path, Some(&dry.plan)).unwrap();
    assert_eq!(applied, dry);
    assert_eq!(store.published_photos().unwrap(), 3);

    // Serial suffix "-0" on IMG0002-0 was stripped to canonical /api/v2/image/IMG0002.
    let master_copies = store.copies_of("uuid-master-10").unwrap();
    assert_eq!(
        master_copies,
        vec![
            PublishedCopy {
                photo_uuid: "uuid-master-10".into(),
                album: "/api/v2/album/ALB001".into(),
                image: "/api/v2/image/IMG0001".into(),
                url: Some("https://example.smugmug.com/g1/i-IMG0001".into()),
            },
            PublishedCopy {
                photo_uuid: "uuid-master-10".into(),
                album: "/api/v2/album/ALB002".into(),
                image: "/api/v2/image/IMG0002".into(),
                url: Some("https://example.smugmug.com/g2/i-IMG0002".into()),
            },
        ]
    );
    assert_eq!(store.copies_of("uuid-vcopy-11").unwrap().len(), 1);
    assert_eq!(store.copies_of("uuid-photo-20").unwrap().len(), 1);

    // Rerun adds nothing.
    let rerun_preview = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(rerun_preview.already_known, 4);
    assert_eq!(rerun_preview.matched, 4);
    assert_eq!(rerun_preview.missing, 0);
    store
        .import(&lr_path, &rmk_path, Some(&rerun_preview.plan))
        .unwrap();

    let after = dir_snapshot(sources_dir.path());
    assert_eq!(before, after);
}

#[test]
fn wrong_catalog_pair_fails_clearly_and_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_path = dir.path().join("other.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto::simple(1, "/catA/", "", "A1.RAF"),
            LrPhoto::simple(2, "/catA/", "", "A2.RAF"),
            LrPhoto::simple(3, "/catA/", "", "A3.RAF"),
        ],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB001".into()),
        }],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG0001".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 2,
                collection_id: 1,
                remote_id: Some("/image/IMG0002".into()),
                url: None,
            },
            LrRemote {
                id: 3,
                photo_id: 3,
                collection_id: 1,
                remote_id: Some("/image/IMG0003".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[
            RmkPhoto::simple(1, "/catA/", "", "A1.RAF", "u1"),
            RmkPhoto::simple(2, "/catB/", "", "B2.RAF", "u2"),
            RmkPhoto::simple(3, "/catB/", "", "B3.RAF", "u3"),
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let err = store.import(&lr_path, &rmk_path, None).unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("belong together"),
        "got: {err}"
    );
}

#[test]
fn newer_schema_version_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("future.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 99u32).unwrap();
    }

    let err = Store::open(&path).err().expect("expected error");
    assert!(err.to_string().contains("99"));
    assert!(err.to_string().contains("newer"));
}

#[test]
fn catalog_validation_and_missing_photo_uuids() {
    let dir = TempDir::new().unwrap();
    let (lr_path, rmk_path) = sample_pair(dir.path(), false);
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    let swapped_lr = store.import(&rmk_path, &rmk_path, None).unwrap_err();
    assert!(
        swapped_lr.to_string().contains("RAWmakase"),
        "got: {swapped_lr}"
    );

    let swapped_rmk = store.import(&lr_path, &lr_path, None).unwrap_err();
    assert!(
        swapped_rmk.to_string().contains("Lightroom"),
        "got: {swapped_rmk}"
    );

    let no_uuids = dir.path().join("no_uuids.rawmakase");
    create_rawmakase_catalog(
        &no_uuids,
        false,
        &[RmkPhoto {
            id: 10,
            filename: "IMG_0001.CR3".into(),
            original_path: "/photos/2024/01/IMG_0001.CR3".into(),
            master_id: None,
            uuid: None,
        }],
    );
    let missing_uuids_err = store.import(&lr_path, &no_uuids, None).unwrap_err();
    assert!(
        missing_uuids_err.to_string().contains("photo_uuids"),
        "got: {missing_uuids_err}"
    );
}

#[test]
fn open_wal_and_unreadable_catalog_handling() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("open.lrcat");
    let rmk_path = dir.path().join("open.rawmakase");
    create_rawmakase_catalog(
        &rmk_path,
        true,
        &[RmkPhoto::simple(1, "/p/", "", "OPEN.ARW", "u-open")],
    );

    let lr_writer = Connection::open(&lr_path).unwrap();
    lr_writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder, pathFromRoot);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder, baseName, extension, idx_filename);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, masterImage, rootFile);
             CREATE TABLE AgLibraryPublishedCollection (id_local INTEGER PRIMARY KEY, name NOT NULL DEFAULT '', parent, remoteCollectionId);
             CREATE TABLE AgRemotePhoto (id_local INTEGER PRIMARY KEY, collection, photo, remoteId, url);
             INSERT INTO AgLibraryRootFolder VALUES (1, '/p/');
             INSERT INTO AgLibraryFolder VALUES (1, 1, '');
             INSERT INTO AgLibraryFile VALUES (1, 1, 'OPEN', 'ARW', 'OPEN.ARW');
             INSERT INTO Adobe_images VALUES (1, NULL, 1);
             INSERT INTO AgLibraryPublishedCollection VALUES (1, 'Open', NULL, '/album/OPEN01');
             INSERT INTO AgRemotePhoto VALUES (1, 1, 1, '/image/OPENIMG', NULL);",
        )
        .unwrap();

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let report = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(report.matched, 1);

    drop(lr_writer);
    let orphan_lr = dir.path().join("orphan.lrcat");
    fs::copy(&lr_path, &orphan_lr).unwrap();
    fs::write(format!("{}-wal", orphan_lr.display()), b"uncheckpointed").unwrap();
    let err = store.import(&orphan_lr, &rmk_path, None).unwrap_err();
    assert!(err.to_string().to_lowercase().contains("close lightroom"));
    assert!(!Path::new(&format!("{}-shm", orphan_lr.display())).exists());

    let hot_rmk = dir.path().join("hot.rawmakase");
    fs::copy(&rmk_path, &hot_rmk).unwrap();
    fs::write(format!("{}-journal", hot_rmk.display()), b"hot-journal").unwrap();
    let err = store.import(&lr_path, &hot_rmk, None).unwrap_err();
    assert!(err.to_string().to_lowercase().contains("close rawmakase"));

    let rmk_locker = Connection::open(&rmk_path).unwrap();
    rmk_locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let err = store.import(&lr_path, &rmk_path, None).unwrap_err();
    assert!(err.to_string().to_lowercase().contains("close rawmakase"));
    rmk_locker.execute_batch("ROLLBACK;").unwrap();
}

#[test]
fn problems_are_capped_with_count_of_rest() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("many.lrcat");
    let rmk_path = dir.path().join("many.rawmakase");

    let mut lr_photos = Vec::new();
    let mut remotes = Vec::new();
    let mut rmk_photos = Vec::new();

    for i in 1..=130 {
        let name = format!("IMG_{i:04}.DNG");
        lr_photos.push(LrPhoto::simple(i, "/p/", "", &name));
        let collection_id = if i <= 70 { 1 } else { 2 };
        remotes.push(LrRemote {
            id: i,
            photo_id: i,
            collection_id,
            remote_id: Some(format!("/image/K{i:06}")),
            url: None,
        });
        rmk_photos.push(RmkPhoto::simple(i, "/p/", "", &name, &format!("uuid-{i}")));
    }

    create_lightroom_catalog(
        &lr_path,
        false,
        &lr_photos,
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB001".into()),
            },
            LrCollection {
                id: 2,
                remote_id: None,
            },
        ],
        &remotes,
    );
    create_rawmakase_catalog(&rmk_path, true, &rmk_photos);

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let report = store.import(&lr_path, &rmk_path, None).unwrap();
    assert_eq!(report.published, 130);
    assert_eq!(report.matched, 70);
    assert_eq!(report.problems.len(), 51);
    assert!(
        report.problems.last().unwrap().contains("10 more problems"),
        "unexpected summary line: {:?}",
        report.problems.last()
    );
}

#[test]
fn point6_begin_upload_blocks_same_album_and_md5_under_another_photo_uuid() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    let Claim::Go(first) = store
        .claim_upload(
            "uuid-old",
            "/api/v2/album/ALB1",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap()
    else {
        panic!("expected Claim::Go for first upload");
    };

    // Another photo UUID uploading the same file MD5 to the same gallery MUST be blocked!
    let second = store
        .claim_upload(
            "uuid-new",
            "/api/v2/album/ALB1",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
    assert_eq!(
        second,
        Claim::Unsettled(first),
        "same album + file_md5 under another photo_uuid must return Claim::Unsettled"
    );

    // Different album with same MD5 is allowed.
    assert!(matches!(
        store
            .claim_upload(
                "uuid-new",
                "/api/v2/album/ALB2",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .unwrap(),
        Claim::Go(_)
    ));
}

#[test]
fn point7_import_moves_none_when_any_copy_of_old_uuid_conflicts_and_applies_per_image() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_v2 = dir.path().join("v2.rawmakase");

    // Photo 1 has two Lightroom copies: IMG1 in ALB1 and IMG2 in ALBLR.
    create_lightroom_catalog(
        &lr_path,
        false,
        &[LrPhoto::simple(1, "/p/", "", "ONE.CR3")],
        &[
            LrCollection {
                id: 1,
                remote_id: Some("/album/ALB1".into()),
            },
            LrCollection {
                id: 2,
                remote_id: Some("/album/ALBLR".into()),
            },
        ],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG1".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 1,
                collection_id: 2,
                remote_id: Some("/image/IMG2".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_v2,
        true,
        &[RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "new-1")],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // Ledger has IMG1 in ALB1 (matches Lightroom) AND IMG2 in ALBOTHER (album conflict!),
    // plus a plugin-added copy LOC1 — all under old-1!
    record_via_upload(
        &store,
        "old-1",
        "/api/v2/album/ALB1",
        "/api/v2/image/IMG1",
        None,
    );
    record_via_upload(
        &store,
        "old-1",
        "/api/v2/album/ALBOTHER",
        "/api/v2/image/IMG2",
        None,
    );
    record_via_upload(
        &store,
        "old-1",
        "/api/v2/album/LOCAL",
        "/api/v2/image/LOC1",
        None,
    );

    let preview = store.import(&lr_path, &rmk_v2, None).unwrap();
    assert!(
        !preview.problems.is_empty(),
        "must report conflict on old-1"
    );

    store
        .import(&lr_path, &rmk_v2, Some(&preview.plan))
        .unwrap();

    // Because IMG2 of old-1 is in conflict, NONE of old-1's copies may move!
    assert_eq!(
        store.copies_of("old-1").unwrap().len(),
        3,
        "none of old-1's copies may move when any copy is in conflict"
    );
    assert!(
        store.copies_of("new-1").unwrap().is_empty(),
        "new-1 must receive no copies when old-1 has a conflict"
    );

    // Plan digest covers the exact per-image remaps applied: adding a new copy under
    // an old UUID between preview and apply changes the plan digest and is refused.
    let dir2 = TempDir::new().unwrap();
    let lr2 = dir2.path().join("lr2.lrcat");
    let rmk2 = dir2.path().join("rmk2.rawmakase");
    create_lightroom_catalog(
        &lr2,
        false,
        &[LrPhoto::simple(1, "/p/", "", "CLEAN.CR3")],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB1".into()),
        }],
        &[LrRemote {
            id: 1,
            photo_id: 1,
            collection_id: 1,
            remote_id: Some("/image/IMG10".into()),
            url: None,
        }],
    );
    create_rawmakase_catalog(
        &rmk2,
        true,
        &[RmkPhoto::simple(1, "/p/", "", "CLEAN.CR3", "new-2")],
    );
    let store2 = Store::open(dir2.path().join("ledger.sqlite")).unwrap();
    record_via_upload(
        &store2,
        "old-2",
        "/api/v2/album/ALB1",
        "/api/v2/image/IMG10",
        None,
    );

    let clean_preview = store2.import(&lr2, &rmk2, None).unwrap();
    // Add another copy under old-2 after preview — must change plan digest!
    record_via_upload(
        &store2,
        "old-2",
        "/api/v2/album/ALB2",
        "/api/v2/image/IMG11",
        None,
    );
    let err = store2
        .import(&lr2, &rmk2, Some(&clean_preview.plan))
        .expect_err("adding an image under old-2 must invalidate the approved plan digest");
    assert!(
        err.to_string().to_lowercase().contains("plan changed"),
        "{err}"
    );
    // Neither copy moved.
    assert_eq!(store2.copies_of("old-2").unwrap().len(), 2);
    assert!(store2.copies_of("new-2").unwrap().is_empty());
}

#[test]
fn point8_old_schema_version_is_refused_without_migrating() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 2u32).unwrap();
    }

    let err = Store::open(&path)
        .err()
        .expect("old schema v2 must be refused");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("2") && (msg.contains("old") || msg.contains("version")),
        "{err}"
    );

    // Confirm user_version was not mutated.
    let conn = Connection::open(&path).unwrap();
    let ver: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 2);
}

#[test]
fn bytes_that_reached_the_album_after_it_was_listed_are_already_there() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let album = album_at("/api/v2/album/ALB1");
    let upload = |uuid: &str, md5: &str, listed: i64| {
        store
            .begin_upload(uuid, &album, "a.jpg", md5, listed, "nicky", None)
            .unwrap()
    };
    let image = |key: &str| RemoteImage {
        uri: format!("/api/v2/image/{key}"),
        url: None,
    };

    let listed = store.mark().unwrap();
    let Claim::Go(first) = upload("u1", "aaaa", listed) else {
        panic!("expected Go");
    };
    let Claim::Go(gone) = upload("u2", "bbbb", listed) else {
        panic!("expected Go");
    };
    // Both settle after the listing, whatever the order they began in.
    store.abandon(gone.id).unwrap();
    store.finish_upload(first.id, &image("IMG1")).unwrap();
    let copy = store.copies_of("u1").unwrap().remove(0);
    assert_eq!(
        upload("u3", "AAAA", listed),
        Claim::AlreadyThere(copy.clone())
    );

    // A replacement puts new bytes there too.
    let relisted = store.mark().unwrap();
    assert!(relisted > listed);
    let Claim::Go(edit) = store
        .claim_replacement("u1", "/api/v2/image/IMG1", "aaaa", "cccc")
        .unwrap()
    else {
        panic!("expected Go");
    };
    store.finish_replacement(edit.id).unwrap();
    assert_eq!(upload("u3", "cccc", relisted), Claim::AlreadyThere(copy));

    // An abandoned send put nothing there, and a newer listing shows the rest.
    let Claim::Go(sent) = upload("u3", "bbbb", listed) else {
        panic!("expected Go");
    };
    store.abandon(sent.id).unwrap();
    assert!(matches!(
        upload("u3", "aaaa", store.mark().unwrap()),
        Claim::Go(_)
    ));
}

#[test]
fn bytes_sent_lately_are_there_though_a_listing_misses_them() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let store = Store::open(&path).unwrap();
    for (uuid, image) in [("u1", "/api/v2/image/IMG1"), ("u2", "/api/v2/image/IMG2")] {
        record_via_upload(&store, uuid, "/api/v2/album/ALB1", image, None);
    }
    let db = Connection::open(&path).unwrap();
    let set = |sql: &str| db.execute_batch(sql).unwrap();
    set("UPDATE sends SET file_md5 = 'aaaa' WHERE photo_uuid = 'u1'");
    let album = album_at("/api/v2/album/ALB1");
    let upload = || {
        let mark = store.mark().unwrap();
        store.begin_upload("u3", &album, "a.jpg", "aaaa", mark, "nicky", None)
    };
    let replace = |uuid, image| store.claim_replacement(uuid, image, "bbbb", "aaaa");
    assert!(matches!(upload().unwrap(), Claim::AlreadyThere(_)));
    let other = replace("u2", "/api/v2/image/IMG2").unwrap();
    assert!(matches!(other, Claim::AlreadyThere(_)), "{other:?}");
    // The very same image may get them again.
    let Claim::Go(same) = replace("u1", "/api/v2/image/IMG1").unwrap() else {
        panic!("expected Go");
    };
    store.abandon(same.id).unwrap();

    // Lag counts from when it settled, not when it started.
    set("UPDATE sends SET started = started - 3601");
    assert!(matches!(upload().unwrap(), Claim::AlreadyThere(_)));
    set("UPDATE sends SET settled_at = settled_at - 3601");
    assert!(matches!(upload().unwrap(), Claim::Go(_)));
}

const VIEW_TABLES: &str = "ALTER TABLE photos ADD COLUMN copy_name TEXT NOT NULL DEFAULT '';
     ALTER TABLE photos ADD COLUMN edited_at TEXT;
     CREATE TABLE collections (
         id INTEGER PRIMARY KEY,
         name TEXT NOT NULL,
         parent INTEGER,
         kind TEXT NOT NULL DEFAULT 'com.adobe.ag.library.collection'
     );
     CREATE TABLE collection_photos (collection INTEGER, photo INTEGER);
     CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

const V3_SCHEMA: &str = "
CREATE TABLE published_copies (
    image TEXT PRIMARY KEY,
    photo_uuid TEXT NOT NULL,
    album TEXT NOT NULL,
    url TEXT
);
CREATE INDEX idx_published_copies_photo_album
    ON published_copies (photo_uuid, album);
CREATE TABLE sends (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    photo_uuid TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('upload', 'replace')),
    album TEXT NOT NULL,
    image TEXT,
    backup_path TEXT,
    backup_md5 TEXT,
    file_name TEXT NOT NULL,
    file_md5 TEXT NOT NULL,
    gallery TEXT,
    link TEXT,
    started INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'unsettled'
        CHECK(state IN ('unsettled', 'finished', 'abandoned')),
    settled INTEGER
);
CREATE UNIQUE INDEX idx_sends_unsettled_photo
    ON sends (photo_uuid)
    WHERE state = 'unsettled';
CREATE UNIQUE INDEX idx_sends_unsettled_image
    ON sends (image)
    WHERE state = 'unsettled' AND image IS NOT NULL;
CREATE UNIQUE INDEX idx_sends_unsettled_upload_album_md5
    ON sends (album, file_md5)
    WHERE state = 'unsettled' AND kind = 'upload';
CREATE INDEX idx_sends_album_md5 ON sends (album, file_md5);
CREATE INDEX idx_sends_settled ON sends (settled);
PRAGMA user_version = 3;
";

const V4_SCHEMA: &str = "
CREATE TABLE published_copies (
    image TEXT PRIMARY KEY,
    photo_uuid TEXT NOT NULL,
    album TEXT NOT NULL,
    url TEXT,
    exported INTEGER
);
CREATE TABLE galleries (album TEXT PRIMARY KEY, path TEXT NOT NULL);
CREATE INDEX idx_published_copies_photo_album
    ON published_copies (photo_uuid, album);
CREATE TABLE sends (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    photo_uuid TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('upload', 'replace')),
    album TEXT NOT NULL,
    image TEXT,
    backup_path TEXT,
    backup_md5 TEXT,
    file_name TEXT NOT NULL,
    file_md5 TEXT NOT NULL,
    gallery TEXT,
    link TEXT,
    started INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'unsettled'
        CHECK(state IN ('unsettled', 'finished', 'abandoned')),
    settled INTEGER
);
CREATE UNIQUE INDEX idx_sends_unsettled_photo
    ON sends (photo_uuid)
    WHERE state = 'unsettled';
CREATE UNIQUE INDEX idx_sends_unsettled_image
    ON sends (image)
    WHERE state = 'unsettled' AND image IS NOT NULL;
CREATE UNIQUE INDEX idx_sends_unsettled_upload_album_md5
    ON sends (album, file_md5)
    WHERE state = 'unsettled' AND kind = 'upload';
CREATE INDEX idx_sends_album_md5 ON sends (album, file_md5);
CREATE INDEX idx_sends_settled ON sends (settled);
PRAGMA user_version = 4;
";

#[test]
fn fresh_database_is_version_6_without_pre_upgrade_copy() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("published.sqlite");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.published_photos().unwrap(), 0);
    assert!(store.unsettled().unwrap().is_empty());
    assert!(store.unsettled_creations().unwrap().is_empty());
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 6);
    let legacy = "SELECT COUNT(*) FROM legacy";
    let legacy: i64 = conn.query_row(legacy, [], |r| r.get(0)).unwrap();
    assert_eq!(legacy, 0);
    assert!(!dir.path().join("published-v0.sqlite").exists());
    assert!(!dir.path().join("published-v4.sqlite").exists());
}

#[test]
fn a_version_3_ledger_is_upgraded_in_place_with_verified_backup() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("ledger.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V3_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO published_copies (image, photo_uuid, album, url)
             VALUES ('/api/v2/image/K1', 'u1', '/api/v2/album/A', 'https://example.com/k1'),
                    ('/api/v2/image/K2', 'u2', '/api/v2/album/A', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sends (photo_uuid, kind, album, image, file_name, file_md5, started, state, settled)
             VALUES ('u1', 'upload', '/api/v2/album/A', '/api/v2/image/K1', 'a.jpg', 'aaaa', 100, 'finished', 1)",
            [],
        )
        .unwrap();
    }

    // Re-opening after upgrade must be idempotent and not create extra copies.
    for _ in 0..2 {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.copies_of("u1").unwrap().len(), 1);
        assert_eq!(store.copies_of("u2").unwrap().len(), 1);
    }

    // Main DB is now v6, with exported = NULL on migrated copies.
    let conn = Connection::open(&path).unwrap();
    let ver: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 6);
    let exported = |image: &str| -> Option<i64> {
        conn.query_row(
            "SELECT exported FROM published_copies WHERE image = ?1",
            [image],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(exported("/api/v2/image/K1"), None);
    assert_eq!(exported("/api/v2/image/K2"), None);

    // Pre-upgrade copy exists, opens cleanly, has user_version 3 and old rows.
    let backup = dir.path().join("ledger-v3.sqlite");
    assert!(backup.exists());
    assert!(!dir.path().join("ledger-v3-2.sqlite").exists());
    let bconn = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let bver: u32 = bconn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(bver, 3);
    let count: i64 = bconn
        .query_row("SELECT COUNT(*) FROM published_copies", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn a_version_4_ledger_upgrades_and_preserves_unsettled_replacement_with_backup() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("published.sqlite");
    // Pre-populate published-v4.sqlite so the upgrade must pick a different free name
    // and never overwrite the existing file.
    let existing_backup = dir.path().join("published-v4.sqlite");
    fs::write(&existing_backup, b"existing-do-not-overwrite").unwrap();

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        conn.execute_batch(V4_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO published_copies (image, photo_uuid, album, url, exported)
             VALUES ('/api/v2/image/IMG1', 'u1', '/api/v2/album/ALB1', 'https://example.com/i1', 1700000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO galleries (album, path)
             VALUES ('/api/v2/album/ALB1', '[\"Trips\",\"Spring\"]')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sends (photo_uuid, kind, album, image, backup_path, backup_md5, file_name, file_md5, gallery, link, started, state)
             VALUES ('u1', 'replace', '/api/v2/album/ALB1', '/api/v2/image/IMG1',
                     '/synthetic/backups/orig.jpg', 'deadbeefdeadbeefdeadbeefdeadbeef',
                     'new.jpg', 'cafebabecafebabecafebabecafebabe', 'Spring',
                     'https://example.com/i1', 1700000100, 'unsettled')",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path).unwrap();
    let legacy: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM legacy", [], |r| r.get(0))
        .unwrap();
    assert_eq!(legacy, 1);
    let unsettled = store.unsettled().unwrap();
    assert_eq!(unsettled.len(), 1);
    assert_eq!(
        unsettled[0].what,
        SendKind::Replace {
            image: "/api/v2/image/IMG1".into(),
            before: "deadbeefdeadbeefdeadbeefdeadbeef".into(),
            backup: Some(PathBuf::from("/synthetic/backups/orig.jpg")),
        }
    );

    // Finish the v4 replacement and begin a new v5 replacement (backup must be None).
    store.finish_replacement(unsettled[0].id).unwrap();
    let Claim::Go(v5_rep) = store
        .begin_replacement(
            "u1",
            "/api/v2/image/IMG1",
            Some("Spring"),
            "ABCDEF0123456789ABCDEF0123456789",
            "v5.jpg",
            "11111111111111111111111111111111",
            "nicky",
            None,
        )
        .unwrap()
    else {
        panic!("expected Claim::Go");
    };
    assert_eq!(
        v5_rep.what,
        SendKind::Replace {
            image: "/api/v2/image/IMG1".into(),
            before: "abcdef0123456789abcdef0123456789".into(),
            backup: None,
        }
    );

    // Existing file was untouched; a free alternate copy was written and opens at v4 with all rows.
    assert_eq!(
        fs::read(&existing_backup).unwrap(),
        b"existing-do-not-overwrite"
    );
    let alt_backup = dir.path().join("published-v4-2.sqlite");
    assert!(alt_backup.exists());
    let bconn = Connection::open_with_flags(&alt_backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let bver: u32 = bconn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(bver, 4);
    let (bp, bm): (String, String) = bconn
        .query_row(
            "SELECT backup_path, backup_md5 FROM sends WHERE state = 'unsettled'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(bp, "/synthetic/backups/orig.jpg");
    assert_eq!(bm, "deadbeefdeadbeefdeadbeefdeadbeef");
}

#[cfg(unix)]
#[test]
fn upgrade_is_refused_when_pre_upgrade_copy_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePerm(PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let dir = TempDir::new().unwrap();
    let locked_dir = dir.path().join("ro");
    fs::create_dir(&locked_dir).unwrap();
    let path = locked_dir.join("published.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V4_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO published_copies (image, photo_uuid, album)
             VALUES ('/api/v2/image/K1', 'u1', '/api/v2/album/A')",
            [],
        )
        .unwrap();
    }

    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let _restore = RestorePerm(locked_dir.clone());

    assert!(
        Store::open(&path).is_err(),
        "upgrade must fail when the pre-upgrade backup cannot be created"
    );

    // Original file stays at v4 with its original rows and no v5 tables.
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let ver: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 4);
    let has_v5: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'remembered_catalog')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_v5);
}

#[test]
fn an_import_learns_each_gallerys_folders() {
    let dir = TempDir::new().unwrap();
    let (lr, rmk) = sample_pair(dir.path(), false);
    let conn = Connection::open(&lr).unwrap();
    conn.execute_batch(
        "INSERT INTO AgLibraryPublishedCollection (id_local, name, parent)
             VALUES (9000, 'My SmugMug', NULL), (9001, 'Travel', 9000), (9002, 'Asia', 9001);
         UPDATE AgLibraryPublishedCollection SET name = 'g' || id_local, parent = 9002
             WHERE id_local < 9000;",
    )
    .unwrap();
    drop(conn);
    let conn = Connection::open(&rmk).unwrap();
    conn.execute_batch(VIEW_TABLES).unwrap();
    drop(conn);

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // A gallery known only from an upload has its name.
    let new = "/api/v2/album/New";
    record_via_upload(&store, "u-new", new, "/api/v2/image/N1", None);
    let checked = store.import(&lr, &rmk, None).unwrap();
    assert_eq!(store.view(&rmk).unwrap().galleries.len(), 1);
    store.import(&lr, &rmk, Some(&checked.plan)).unwrap();

    let view = store.view(&rmk).unwrap();
    assert!(view.galleries.len() > 1);
    for gallery in &view.galleries {
        let path = gallery.path.as_ref().unwrap();
        if gallery.album == new {
            assert_eq!(path, &["Trip"]);
        } else {
            assert_eq!(path[..2], ["Travel", "Asia"]);
            assert!(path.len() == 3 && path[2].starts_with('g'), "{path:?}");
            assert!(!gallery.images.is_empty());
        }
        assert!(gallery.edited.is_empty());
    }
}

#[test]
fn a_view_waits_out_a_write_in_progress() {
    let dir = TempDir::new().unwrap();
    let (_, rmk) = sample_pair(dir.path(), false);
    let conn = Connection::open(&rmk).unwrap();
    conn.execute_batch(VIEW_TABLES).unwrap();
    conn.execute_batch(
        "BEGIN IMMEDIATE;
         INSERT INTO collections (id, name, parent, kind)
         VALUES (1, 'x', NULL, 'com.adobe.ag.library.collection');",
    )
    .unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        conn.execute_batch("COMMIT").unwrap();
    });
    assert_eq!(store.view(&rmk).unwrap().collections.len(), 1);
    writer.join().unwrap();
}

#[test]
fn remembered_catalog_seed_observe_ready_link_gone_and_refusals() {
    let dir = TempDir::new().unwrap();
    let rmk = dir.path().join("cat.rawmakase");
    let other_rmk = dir.path().join("other.rawmakase");
    create_rawmakase_catalog(
        &rmk,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "A.NEF", "u1"),
            RmkPhoto::simple(2, "/p/", "", "B.NEF", "u2"),
            RmkPhoto::simple(3, "/p/", "", "C.NEF", "u3"),
        ],
    );
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute_batch(VIEW_TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO collections (id, name, parent, kind) VALUES
                (10, 'Gallery One', NULL, 'com.adobe.ag.library.collection'),
                (11, 'Gallery Two', NULL, 'com.adobe.ag.library.collection'),
                (12, 'Gallery Three', NULL, 'com.adobe.ag.library.collection');
             INSERT INTO meta (key, value) VALUES
                ('collection_id_high', '20'),
                ('photo_id_high', '30');",
        )
        .unwrap();
    }
    create_rawmakase_catalog(
        &other_rmk,
        true,
        &[RmkPhoto::simple(1, "/p/", "", "A.NEF", "u1")],
    );
    Connection::open(&other_rmk)
        .unwrap()
        .execute_batch(VIEW_TABLES)
        .unwrap();

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    // Before seeding: view.id comes from meta high keys, remembered is default,
    // and observe/ready/link all fail.
    let v0 = store.view(&rmk).unwrap();
    assert_eq!(
        v0.id,
        CatalogId {
            path: rmk.clone(),
            collections: 20,
            photos: 30,
        }
    );
    assert_eq!(v0.remembered, Remembered::default());
    assert!(
        store
            .observe(&v0.id, 0, None, &Observed::default())
            .is_err()
    );
    assert!(store.ready(&v0.id, 0, Some(&Placed::default())).is_err());
    assert!(
        store
            .link(
                &v0.id,
                0,
                None,
                10,
                "/api/v2/album/A1",
                &["Gallery One".into()],
                None,
                None,
            )
            .is_err()
    );

    // Seed with duplicate album across two collections must fail atomically.
    let dup_links = BTreeMap::from([
        (10, "/api/v2/album/SAME".into()),
        (11, "/api/v2/album/SAME".into()),
    ]);
    assert!(
        store
            .seed(
                &v0.id,
                0,
                None,
                &dup_links,
                &BTreeMap::new(),
                &BTreeSet::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
            )
            .is_err()
    );
    assert!(!store.view(&rmk).unwrap().remembered.known);

    // Seed cleanly.
    let initial_links = BTreeMap::from([
        (10, "/api/v2/album/A1".into()),
        (11, "/api/v2/album/A2".into()),
    ]);
    let initial_link_names = BTreeMap::from([(10, "A1".into()), (11, "A2".into())]);
    let list = OwnList {
        name: "Needs publishing".into(),
        seen: "Needs publishing".into(),
        active: true,
    };
    let lists = BTreeMap::from([(12, list)]);
    let initial_held = BTreeSet::from([1, 2, 3]);
    let mut rev = store
        .seed(
            &v0.id,
            v0.remembered.revision,
            None,
            &initial_links,
            &initial_link_names,
            &initial_held,
            &BTreeMap::new(),
            &lists,
            &BTreeMap::new(),
        )
        .unwrap();

    let v1 = store.view(&rmk).unwrap();
    assert!(!v1.remembered.known, "no refresh has finished");
    assert!(!v1.remembered.ready);
    assert_eq!(v1.remembered.revision, rev);
    assert_eq!(v1.remembered.links, initial_links);
    assert_eq!(v1.remembered.held, initial_held);
    assert!(v1.remembered.list_known.is_empty());
    assert!(v1.remembered.marked.is_empty());

    // View of another catalog path leaves remembered empty except its revision
    // and any held photos present in that catalog (photo 1 shares uuid "u1").
    assert_eq!(
        store.view(&other_rmk).unwrap().remembered,
        Remembered {
            revision: rev,
            held: BTreeSet::from([1]),
            ..Default::default()
        }
    );

    // Refusals for wrong path, backwards counts, and stale revision on observe, ready, link.
    let wrong_path = CatalogId {
        path: other_rmk.clone(),
        collections: 20,
        photos: 30,
    };
    let lower_cols = CatalogId {
        path: rmk.clone(),
        collections: 19,
        photos: 30,
    };
    let lower_photos = CatalogId {
        path: rmk.clone(),
        collections: 20,
        photos: 29,
    };
    for bad in [&wrong_path, &lower_cols, &lower_photos] {
        assert!(store.observe(bad, rev, None, &Observed::default()).is_err());
        assert!(store.ready(bad, rev, None).is_err());
        assert!(
            store
                .link(
                    bad,
                    rev,
                    None,
                    12,
                    "/api/v2/album/A3",
                    &["Gallery Three".into()],
                    None,
                    None,
                )
                .is_err()
        );
    }

    // Observe advances counts, releases one held photo, adds mark, sets list_known.
    let cat_adv = CatalogId {
        path: rmk.clone(),
        collections: 21,
        photos: 31,
    };
    let obs1 = Observed {
        hold: BTreeSet::new(),
        gone: BTreeSet::new(),
        links: BTreeMap::new(),
        link_names: BTreeMap::new(),
        release: BTreeSet::from([1]),
        ignore: BTreeMap::new(),
        unignore: BTreeMap::new(),
        sorted: false,
        marked: BTreeSet::from([2]),
        unmarked: BTreeSet::new(),
        list_known: BTreeMap::from([
            (10, BTreeMap::from([(1, true), (2, true)])),
            (11, BTreeMap::from([(3, true)])),
        ]),
        retire_lists: BTreeSet::new(),
        restored: false,
    };
    rev = store.observe(&cat_adv, rev, None, &obs1).unwrap();

    // Catalog's own counts (20, 30) are now below recorded (21, 31): links,
    // lists, list_known, holds, marks, and revision all stay (ready = false).
    let restored_view = Remembered {
        revision: rev,
        lists: BTreeMap::from([(
            12,
            OwnList {
                name: "Needs publishing".into(),
                seen: "Needs publishing".into(),
                active: true,
            },
        )]),
        links: initial_links.clone(),
        link_names: initial_link_names.clone(),
        list_known: obs1.list_known.clone(),
        held: BTreeSet::from([2, 3]),
        marked: BTreeSet::from([2]),
        ..Default::default()
    };
    assert_eq!(store.view(&rmk).unwrap().remembered, restored_view);

    // Raise catalog meta counts to match (21, 31).
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute_batch(
            "UPDATE meta SET value = '21' WHERE key = 'collection_id_high';
             UPDATE meta SET value = '31' WHERE key = 'photo_id_high';",
        )
        .unwrap();
    }
    let v2 = store.view(&rmk).unwrap();
    assert_eq!(v2.remembered.held, BTreeSet::from([2, 3]));
    assert_eq!(v2.remembered.list_known, obs1.list_known);
    assert_eq!(v2.remembered.marked, BTreeSet::from([2]));

    // Linking a collection id that is one of the plugin's own lists (col 12) is refused.
    let bad_own_list_link = Observed {
        gone: BTreeSet::from([10]),
        links: BTreeMap::from([(12, "/api/v2/album/A1".into())]),
        ..Default::default()
    };
    assert!(
        store
            .observe(&cat_adv, rev, None, &bad_own_list_link)
            .is_err()
    );

    // A second observe with marked adds to marks rather than replacing them,
    // and gone wipes links and list_known (not holds!) before links are inserted.
    let obs2 = Observed {
        hold: BTreeSet::new(),
        gone: BTreeSet::from([10]),
        links: BTreeMap::from([(14, "/api/v2/album/A1".into())]),
        link_names: BTreeMap::from([(14, "A1".into())]),
        release: BTreeSet::new(),
        ignore: BTreeMap::new(),
        unignore: BTreeMap::new(),
        sorted: false,
        marked: BTreeSet::from([3]),
        unmarked: BTreeSet::new(),
        list_known: BTreeMap::from([(11, BTreeMap::from([(3, true)]))]),
        retire_lists: BTreeSet::new(),
        restored: false,
    };
    rev = store.observe(&cat_adv, rev, None, &obs2).unwrap();
    let v3 = store.view(&rmk).unwrap();
    assert_eq!(
        v3.remembered.links,
        BTreeMap::from([
            (11, "/api/v2/album/A2".into()),
            (14, "/api/v2/album/A1".into()),
        ])
    );
    assert_eq!(v3.remembered.held, BTreeSet::from([2, 3]));
    assert_eq!(
        v3.remembered.list_known,
        BTreeMap::from([(11, BTreeMap::from([(3, true)]))])
    );
    assert_eq!(v3.remembered.marked, BTreeSet::from([2, 3]));

    // unmark clears a photo by UUID and bumps the revision.
    store.unmark("u2").unwrap();
    let v_unmarked = store.view(&rmk).unwrap();
    assert_eq!(v_unmarked.remembered.marked, BTreeSet::from([3]));
    assert!(v_unmarked.remembered.revision > rev);
    rev = v_unmarked.remembered.revision;

    // Failed observe (album already linked to another collection, or collection already linked
    // to another album) changes NOTHING at all (counts, gone, links, release, marked, list_known).
    let cat_bumped = CatalogId {
        path: rmk.clone(),
        collections: 25,
        photos: 35,
    };
    let bad_album_taken = Observed {
        hold: BTreeSet::new(),
        gone: BTreeSet::from([11]),
        links: BTreeMap::from([(13, "/api/v2/album/A1".into())]), // A1 taken by col 14!
        release: BTreeSet::from([3]),
        ignore: BTreeMap::new(),
        unignore: BTreeMap::new(),
        marked: BTreeSet::from([1]),
        unmarked: BTreeSet::new(),
        list_known: BTreeMap::new(),
        ..Default::default()
    };
    assert!(
        store
            .observe(&cat_bumped, rev, None, &bad_album_taken)
            .is_err()
    );

    let bad_col_taken = Observed {
        links: BTreeMap::from([(11, "/api/v2/album/NEW".into())]), // col 11 taken by A2!
        marked: BTreeSet::from([1]),
        ..Default::default()
    };
    assert!(
        store
            .observe(&cat_bumped, rev, None, &bad_col_taken)
            .is_err()
    );

    // State and recorded counts remain exactly as before the failed observes.
    let v_after_fail = store.view(&rmk).unwrap();
    assert_eq!(v_after_fail.remembered.links.len(), 2);
    assert_eq!(v_after_fail.remembered.links, v3.remembered.links);
    assert_eq!(v_after_fail.remembered.held, v3.remembered.held);
    assert_eq!(v_after_fail.remembered.list_known, v3.remembered.list_known);
    assert_eq!(v_after_fail.remembered.marked, BTreeSet::from([3]));

    // link refusals on both sides (collection taken, album taken), then valid link & ready.
    assert!(
        store
            .link(
                &cat_adv,
                rev,
                None,
                11,
                "/api/v2/album/OTHER",
                &["Other".into()],
                None,
                None,
            )
            .is_err()
    );
    assert!(
        store
            .link(
                &cat_adv,
                rev,
                None,
                99,
                "/api/v2/album/A1",
                &["Dup".into()],
                None,
                None,
            )
            .is_err()
    );
    rev = store
        .link(
            &cat_adv,
            rev,
            None,
            13,
            "/api/v2/album/EMPTY",
            &["Trips".into(), "Empty Gallery".into()],
            None,
            None,
        )
        .unwrap();
    // What a refresh is about to put in a list counts as known, and placing
    // replaces that list's known set without touching other lists.
    rev = store
        .placing(&cat_adv, rev, 12, &BTreeMap::from([(1, true), (2, false)]))
        .unwrap();
    let known = |list| store.view(&rmk).unwrap().remembered.list_known[&list].clone();
    assert_eq!(
        (known(12), known(11)),
        (
            BTreeMap::from([(1, true), (2, false)]),
            BTreeMap::from([(3, true)])
        )
    );
    let placed = Placed {
        lists: BTreeMap::from([(12, BTreeSet::from([2]))]),
    };
    rev = store.ready(&cat_adv, rev, Some(&placed)).unwrap();
    assert_eq!(
        (known(12), known(11)),
        (BTreeMap::from([(2, true)]), BTreeMap::from([(3, true)]))
    );

    let v4 = store.view(&rmk).unwrap();
    assert!(v4.remembered.ready);
    assert_eq!(
        v4.remembered.links.get(&13).map(String::as_str),
        Some("/api/v2/album/EMPTY")
    );
    // Galleries without recorded copies still appear in view.galleries with empty photos/edited.
    let empty_gallery = v4
        .galleries
        .iter()
        .find(|g| g.album == "/api/v2/album/EMPTY")
        .expect("gallery with only a path row must appear in CatalogView.galleries");
    assert_eq!(
        empty_gallery.path.as_deref(),
        Some(&["Trips".to_string(), "Empty Gallery".to_string()][..])
    );
    assert!(empty_gallery.images.is_empty());
    assert!(empty_gallery.edited.is_empty());

    // Re-seeding clears links/list_known/ready but keeps marks, retires dropped own lists
    // without forgetting their ids, and adds holds without ever removing any.
    store
        .seed(
            &cat_adv,
            rev,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::from([1]),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
    let v5 = store.view(&rmk).unwrap();
    assert!(!v5.remembered.known);
    assert!(!v5.remembered.ready);
    assert!(v5.remembered.links.is_empty());
    assert_eq!(v5.remembered.held, BTreeSet::from([1, 2, 3]));
    assert_eq!(
        v5.remembered.lists,
        BTreeMap::from([(
            12,
            OwnList {
                name: "Needs publishing".into(),
                seen: "Needs publishing".into(),
                active: false,
            }
        )])
    );
    assert!(v5.remembered.list_known.is_empty());
    assert_eq!(v5.remembered.marked, BTreeSet::from([3]));
}

#[test]
fn catalog_id_falls_back_to_max_table_id_when_meta_keys_are_missing() {
    let dir = TempDir::new().unwrap();
    let rmk = dir.path().join("no_meta_keys.rawmakase");
    create_rawmakase_catalog(
        &rmk,
        true,
        &[
            RmkPhoto::simple(5, "/p/", "", "A.NEF", "u5"),
            RmkPhoto::simple(42, "/p/", "", "B.NEF", "u42"),
        ],
    );
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute_batch(VIEW_TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO collections (id, name, parent, kind)
             VALUES (7, 'Set', NULL, 'com.adobe.ag.library.group'),
                    (19, 'Col', 7, 'com.adobe.ag.library.collection');",
        )
        .unwrap();
    }

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let view = store.view(&rmk).unwrap();
    assert_eq!(view.id.collections, 19);
    assert_eq!(view.id.photos, 42);
}

#[test]
fn creations_persist_across_reopen_race_cleanly_and_enforce_settling_rules() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("creations.sqlite");

    // Racing connections: exactly one gets Go, all others get Unsettled.
    let store_a = Arc::new(Store::open(&db_path).unwrap());
    let store_b = Arc::new(Store::open(&db_path).unwrap());
    let mut handles = Vec::new();
    for i in 0..8 {
        let store = if i % 2 == 0 {
            Arc::clone(&store_a)
        } else {
            Arc::clone(&store_b)
        };
        handles.push(thread::spawn(move || {
            store
                .begin_creation(
                    "/api/v2/node/ROOT",
                    "Spring",
                    false,
                    "Spring",
                    "nicky",
                    None,
                )
                .unwrap()
        }));
    }
    let claims: Vec<CreationClaim> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let go: Vec<_> = claims
        .iter()
        .filter_map(|c| match c {
            CreationClaim::Go(cr) => Some(cr.clone()),
            _ => None,
        })
        .collect();
    let unsettled_count = claims
        .iter()
        .filter(|c| matches!(c, CreationClaim::Unsettled(_)))
        .count();
    assert_eq!(go.len(), 1);
    assert_eq!(unsettled_count, 7);
    let gallery_creation = go[0].clone();

    // Same parent & name with a different kind (folder = true) is independent.
    let CreationClaim::Go(folder_creation) = store_a
        .begin_creation("/api/v2/node/ROOT", "Spring", true, "Spring", "nicky", None)
        .unwrap()
    else {
        panic!("expected Go for folder with same parent/name as gallery");
    };

    // DB partial unique index enforces uniqueness directly.
    let raw = Connection::open(&db_path).unwrap();
    let dup = raw.execute(
        "INSERT INTO creations (parent, name, folder, shown, started)
         VALUES ('/api/v2/node/ROOT', 'Spring', 0, 'Spring', 1)",
        [],
    );
    assert!(dup.unwrap_err().to_string().contains("UNIQUE constraint"));
    drop(raw);

    // Persists across a reopened store, oldest first.
    drop(store_a);
    drop(store_b);
    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(
        reopened.unsettled_creations().unwrap(),
        vec![gallery_creation.clone(), folder_creation.clone()]
    );
    assert_eq!(
        reopened
            .begin_creation(
                "/api/v2/node/ROOT",
                "Spring",
                false,
                "Spring",
                "nicky",
                None
            )
            .unwrap(),
        CreationClaim::Unsettled(gallery_creation.clone())
    );

    // Settling twice the same way is harmless; settling a different way is an error.
    reopened.settle_creation(gallery_creation.id, true).unwrap();
    reopened.settle_creation(gallery_creation.id, true).unwrap();
    assert!(
        reopened
            .settle_creation(gallery_creation.id, false)
            .is_err()
    );

    reopened.settle_creation(folder_creation.id, false).unwrap();
    reopened.settle_creation(folder_creation.id, false).unwrap();
    assert!(reopened.settle_creation(folder_creation.id, true).is_err());

    assert!(reopened.settle_creation(999_999, true).is_err());
    assert!(reopened.unsettled_creations().unwrap().is_empty());

    // After settling, a new creation for the same (parent, folder, name) succeeds.
    assert!(matches!(
        reopened
            .begin_creation("/api/v2/node/ROOT", "Spring", true, "Spring", "nicky", None)
            .unwrap(),
        CreationClaim::Go(_)
    ));
}

#[test]
fn copy_daily_writes_verified_copy_once_per_day_and_prunes_only_its_own_files() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("published.sqlite");
    let backup_dir = dir.path().join("record-copies");
    fs::create_dir_all(&backup_dir).unwrap();

    // Seed older daily files and unrelated files that must never be touched.
    for old in [
        "published-2024-01-01.sqlite",
        "published-2024-01-02.sqlite",
        "published-2024-01-03.sqlite",
        "published-2024-01-04.sqlite",
    ] {
        fs::write(backup_dir.join(old), b"old-daily").unwrap();
    }
    let keep_untouched = [
        "published-v4.sqlite",
        "other-2024-01-01.sqlite",
        "published-2024-02-30.sqlite",
        "published-2024-01-01-extra.sqlite",
        "notes.txt",
    ];
    for name in keep_untouched {
        fs::write(backup_dir.join(name), b"keep").unwrap();
    }
    // Even a directory with a matching name must not be deleted.
    fs::create_dir(backup_dir.join("published-2020-01-01.sqlite")).unwrap();

    let store = Store::open(&db_path).unwrap();
    record_via_upload(&store, "u1", "/api/v2/album/A", "/api/v2/image/K1", None);

    store.copy_daily(&backup_dir, 3).unwrap();

    // Exactly 3 daily files remain: 2024-01-03, 2024-01-04, and today's.
    let mut daily_files: Vec<String> = fs::read_dir(&backup_dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().unwrap().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            n.starts_with("published-")
                && n.ends_with(".sqlite")
                && n.len() == "published-YYYY-MM-DD.sqlite".len()
                && n != "published-2024-02-30.sqlite"
        })
        .collect();
    daily_files.sort();
    assert_eq!(daily_files.len(), 3, "got: {daily_files:?}");
    assert_eq!(daily_files[0], "published-2024-01-03.sqlite");
    assert_eq!(daily_files[1], "published-2024-01-04.sqlite");
    let today_file = backup_dir.join(&daily_files[2]);

    // Unrelated files and directory are still present.
    for name in keep_untouched {
        assert!(backup_dir.join(name).is_file(), "{name} should remain");
    }
    assert!(backup_dir.join("published-2020-01-01.sqlite").is_dir());

    // Today's copy opens as a valid v5 SQLite database with the recorded copy.
    let bconn = Connection::open_with_flags(&today_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count: i64 = bconn
        .query_row(
            "SELECT COUNT(*) FROM published_copies WHERE photo_uuid = 'u1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(bconn);

    // Calling copy_daily again on the same day does nothing (even after new writes).
    record_via_upload(&store, "u2", "/api/v2/album/A", "/api/v2/image/K2", None);
    let before_bytes = fs::read(&today_file).unwrap();
    store.copy_daily(&backup_dir, 1).unwrap();
    assert_eq!(fs::read(&today_file).unwrap(), before_bytes);
    assert!(backup_dir.join("published-2024-01-03.sqlite").exists());
}

#[test]
fn view_tracks_per_gallery_edited_virtual_copy_names_kinds_and_uuids() {
    let dir = TempDir::new().unwrap();
    let rmk = dir.path().join("view.rawmakase");
    create_rawmakase_catalog(
        &rmk,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "MASTER.NEF", "u-master"),
            RmkPhoto {
                id: 2,
                filename: "MASTER.NEF".into(),
                original_path: "/p/MASTER.NEF".into(),
                master_id: Some(1),
                uuid: Some("u-vc-named".into()),
            },
            RmkPhoto {
                id: 3,
                filename: "MASTER.NEF".into(),
                original_path: "/p/MASTER.NEF".into(),
                master_id: Some(1),
                uuid: Some("u-vc-empty".into()),
            },
            RmkPhoto::simple(4, "/p/", "", "UNLISTED.NEF", "u-unlisted"),
        ],
    );
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute_batch(VIEW_TABLES).unwrap();
        conn.execute_batch(
            "UPDATE photos SET edited_at = '2026-06-01 12:00:00' WHERE id = 1;
             UPDATE photos SET copy_name = 'B&W' WHERE id = 2;
             UPDATE photos SET copy_name = '' WHERE id = 3;
             INSERT INTO collections (id, name, parent, kind) VALUES
                (10, 'Root Set', NULL, 'com.adobe.ag.library.group'),
                (11, 'Col A', 10, 'com.adobe.ag.library.collection'),
                (12, 'Smart', 10, 'com.adobe.ag.library.smart_collection'),
                (13, 'Book', 10, 'com.adobe.ag.print');
             INSERT INTO collection_photos (collection, photo) VALUES
                (11, 2),
                (11, 3);",
        )
        .unwrap();
    }

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    // Photo 1 is published in two galleries: exported BEFORE edit in A1, AFTER edit in A2.
    record_via_upload(
        &store,
        "u-master",
        "/api/v2/album/A1",
        "/api/v2/image/I1",
        None,
    );
    record_via_upload(
        &store,
        "u-master",
        "/api/v2/album/A2",
        "/api/v2/image/I2",
        None,
    );
    // 2026-06-01 12:00:00 UTC is 1780315200.
    store
        .note_exported("u-master", "/api/v2/image/I1", 1_780_315_100)
        .unwrap();
    store
        .note_exported("u-master", "/api/v2/image/I2", 1_780_315_300)
        .unwrap();

    let view = store.view(&rmk).unwrap();
    assert_eq!(view.photos, 4);

    // Per-gallery edited: edited in A1, NOT edited in A2.
    let g1 = view
        .galleries
        .iter()
        .find(|g| g.album == "/api/v2/album/A1")
        .unwrap();
    let g2 = view
        .galleries
        .iter()
        .find(|g| g.album == "/api/v2/album/A2")
        .unwrap();
    assert_eq!(g1.edited.keys().collect::<Vec<_>>(), [&1]);
    assert!(g1.edited[&1].is_subset(&g1.images[&1]));
    assert!(g2.edited.is_empty());

    // Names & uuids cover published photos (1) and collection members (2, 3), not unlisted (4).
    assert_eq!(
        view.names,
        BTreeMap::from([
            (1, "MASTER.NEF".into()),
            (2, "MASTER.NEF (B&W)".into()),
            (3, "MASTER.NEF (copy)".into()),
        ])
    );
    assert_eq!(
        view.uuids,
        BTreeMap::from([
            (1, "u-master".into()),
            (2, "u-vc-named".into()),
            (3, "u-vc-empty".into()),
        ])
    );

    // Collections carry mapped kinds.
    assert_eq!(
        view.collections,
        BTreeMap::from([
            (
                10,
                CollectionEntry {
                    name: "Root Set".into(),
                    parent: None,
                    kind: "set".into(),
                }
            ),
            (
                11,
                CollectionEntry {
                    name: "Col A".into(),
                    parent: Some(10),
                    kind: "collection".into(),
                }
            ),
            (
                12,
                CollectionEntry {
                    name: "Smart".into(),
                    parent: Some(10),
                    kind: "smart".into(),
                }
            ),
            (
                13,
                CollectionEntry {
                    name: "Book".into(),
                    parent: Some(10),
                    kind: "com.adobe.ag.print".into(),
                }
            ),
        ])
    );
}

#[test]
fn owner_keeps_first_member_across_reopen() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("owner.sqlite");
    let store = Store::open(&db_path).unwrap();
    assert_eq!(store.owner().unwrap(), None);
    assert_eq!(store.claim_owner("alice").unwrap(), "alice");
    assert_eq!(store.claim_owner("bob").unwrap(), "alice");
    drop(store);

    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(reopened.claim_owner("charlie").unwrap(), "alice");
}

#[test]
fn approved_import_moves_marks_with_remapped_uuids() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_v1 = dir.path().join("v1.rawmakase");
    let rmk_v2 = dir.path().join("v2.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto::simple(1, "/p/", "", "ONE.CR3"),
            LrPhoto::simple(2, "/p/", "", "TWO.CR3"),
        ],
        &[LrCollection {
            id: 1,
            remote_id: Some("/album/ALB1".into()),
        }],
        &[
            LrRemote {
                id: 1,
                photo_id: 1,
                collection_id: 1,
                remote_id: Some("/image/IMG1".into()),
                url: None,
            },
            LrRemote {
                id: 2,
                photo_id: 2,
                collection_id: 1,
                remote_id: Some("/image/IMG2".into()),
                url: None,
            },
        ],
    );
    create_rawmakase_catalog(
        &rmk_v1,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "old-1"),
            RmkPhoto::simple(2, "/p/", "", "TWO.CR3", "old-2"),
        ],
    );
    Connection::open(&rmk_v1)
        .unwrap()
        .execute_batch(VIEW_TABLES)
        .unwrap();

    let db_path = dir.path().join("ledger.sqlite");
    let store = Store::open(&db_path).unwrap();
    let p1 = store.import(&lr_path, &rmk_v1, None).unwrap();
    store.import(&lr_path, &rmk_v1, Some(&p1.plan)).unwrap();

    // Seed v1 and mark and hold photo 1 (old-1).
    let v1 = store.view(&rmk_v1).unwrap();
    let rev = store
        .seed(
            &v1.id,
            v1.remembered.revision,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::from([1]),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
    store
        .observe(
            &v1.id,
            rev,
            None,
            &Observed {
                marked: BTreeSet::from([1]),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        store.view(&rmk_v1).unwrap().remembered.marked,
        BTreeSet::from([1])
    );

    // Re-imported catalog has new UUIDs for both photos.
    create_rawmakase_catalog(
        &rmk_v2,
        true,
        &[
            RmkPhoto::simple(1, "/p/", "", "ONE.CR3", "new-1"),
            RmkPhoto::simple(2, "/p/", "", "TWO.CR3", "new-2"),
        ],
    );
    Connection::open(&rmk_v2)
        .unwrap()
        .execute_batch(VIEW_TABLES)
        .unwrap();

    // Dry run must NOT move marks.
    let preview = store.import(&lr_path, &rmk_v2, None).unwrap();
    let raw = Connection::open(&db_path).unwrap();
    let marked_before: Vec<String> = raw
        .prepare("SELECT photo_uuid FROM marked ORDER BY photo_uuid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(marked_before, vec!["old-1"]);

    // Approved import moves old-1's mark and hold to new-1; unmarked old-2 stays unmarked.
    store
        .import(&lr_path, &rmk_v2, Some(&preview.plan))
        .unwrap();
    let marked_after: Vec<String> = raw
        .prepare("SELECT photo_uuid FROM marked ORDER BY photo_uuid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(marked_after, vec!["new-1"]);
    let held_after: Vec<String> = raw
        .prepare("SELECT photo_uuid FROM held ORDER BY photo_uuid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(held_after, vec!["new-1"]);
}

#[test]
fn a_link_settles_its_creation_and_a_catalog_from_before_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("published.sqlite")).unwrap();
    let id = |collections| CatalogId {
        path: dir.path().join("c.rawmakase"),
        collections,
        photos: 9,
    };
    let rev = store
        .seed(
            &id(5),
            0,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
    let rev = store.own(&id(6), rev, "Needs publishing", 6).unwrap();
    let go = |folder| match store.begin_creation(
        "/api/v2/node/P",
        "Lisbon",
        folder,
        "Lisbon",
        "nicky",
        None,
    ) {
        Ok(CreationClaim::Go(creation)) => creation.id,
        other => panic!("{other:?}"),
    };
    let gallery = go(false);
    let link = |at, rev, collection, album| {
        store.link(
            &id(at),
            rev,
            None,
            collection,
            album,
            &["Lisbon".into()],
            Some(gallery),
            Some("nicky"),
        )
    };
    // From before the last collection was made, and already another's.
    assert!(link(5, rev, 7, "/api/v2/album/L").is_err());
    assert_eq!(store.unsettled_creations().unwrap().len(), 1);
    let rev = link(7, rev, 7, "/api/v2/album/L").unwrap();
    assert!(store.unsettled_creations().unwrap().is_empty());
    assert!(link(7, rev, 8, "/api/v2/album/L").is_err());

    // SmugMug may not list it yet, so it isn't created again.
    let again = store.begin_creation("/api/v2/node/P", "Lisbon", false, "Lisbon", "nicky", None);
    assert_eq!(again.unwrap(), CreationClaim::Recent);
    // One that was never made may be tried at once.
    store.settle_creation(go(true), false).unwrap();
    go(true);
}

#[test]
fn stale_revision_changed_catalog_and_atomic_owner_claims() {
    let dir = TempDir::new().unwrap();
    let rmk = dir.path().join("cat.rawmakase");
    create_rawmakase_catalog(&rmk, true, &[RmkPhoto::simple(1, "/p/", "", "A.NEF", "u1")]);
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute_batch(VIEW_TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO collections (id, name, parent, kind) VALUES
                (10, 'Trip', NULL, 'com.adobe.ag.library.collection'),
                (11, 'Needs publishing', NULL, 'com.adobe.ag.library.collection');",
        )
        .unwrap();
    }

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let v0 = store.view(&rmk).unwrap();

    // Mutate catalog after v0 was read: seed with v0's fingerprint must fail before committing.
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute("INSERT INTO collection_photos VALUES (10, 1)", [])
            .unwrap();
    }
    let err = store
        .seed(
            &v0.id,
            v0.remembered.revision,
            Some(&v0.fingerprint),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
    assert!(err.is::<contract::StaleCatalog>(), "{err}");
    assert_eq!(store.view(&rmk).unwrap().remembered.revision, 0);

    // Fresh view seeds cleanly (rev 0 -> 1).
    let v1 = store.view(&rmk).unwrap();
    let rev1 = store
        .seed(
            &v1.id,
            v1.remembered.revision,
            Some(&v1.fingerprint),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
    assert_eq!(rev1, 1);

    // Stale revision (0) is refused by seed, observe, own, placing, link, and ready.
    assert!(
        store
            .seed(
                &v1.id,
                0,
                None,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeSet::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
            )
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .observe(&v1.id, 0, None, &Observed::default())
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .own(&v1.id, 0, "Needs publishing", 11)
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .placing(&v1.id, 0, 11, &BTreeMap::from([(1, true)]))
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .link(
                &v1.id,
                0,
                None,
                10,
                "/api/v2/album/A1",
                &["Trip".into()],
                None,
                None,
            )
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .ready(&v1.id, 0, None)
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );

    // Mutate catalog after v1: observe with v1's fingerprint must fail before committing.
    {
        let conn = Connection::open(&rmk).unwrap();
        conn.execute("INSERT INTO collection_photos VALUES (11, 1)", [])
            .unwrap();
    }
    let err = store
        .observe(
            &v1.id,
            rev1,
            Some(&v1.fingerprint),
            &Observed {
                hold: BTreeSet::from([1]),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(err.is::<contract::StaleCatalog>(), "{err}");
    let after = store.view(&rmk).unwrap();
    assert_eq!(after.remembered.revision, rev1);
    assert!(after.remembered.held.is_empty());

    // Gate checks inside begin_upload, begin_replacement and begin_creation reject
    // stale revision and stale fingerprint without writing anything.
    let ready_rev = store
        .ready(
            &after.id,
            after.remembered.revision,
            Some(&Placed::default()),
        )
        .unwrap();
    let stale_rev_gate = Gate {
        catalog: after.id.clone(),
        revision: rev1,
        fingerprint: after.fingerprint.clone(),
    };
    let stale_fp_gate = Gate {
        catalog: after.id.clone(),
        revision: ready_rev,
        fingerprint: v1.fingerprint.clone(),
    };
    assert!(
        store
            .begin_upload(
                "u1",
                &album_at("/api/v2/album/A1"),
                "a.jpg",
                "aa",
                0,
                "alice",
                Some(&stale_rev_gate),
            )
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .begin_upload(
                "u1",
                &album_at("/api/v2/album/A1"),
                "a.jpg",
                "aa",
                0,
                "alice",
                Some(&stale_fp_gate),
            )
            .unwrap_err()
            .is::<contract::StaleCatalog>()
    );
    assert!(
        store
            .begin_replacement(
                "u1",
                "/api/v2/image/NOPE",
                None,
                "aa",
                "a.jpg",
                "bb",
                "alice",
                Some(&stale_rev_gate),
            )
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .begin_replacement(
                "u1",
                "/api/v2/image/NOPE",
                None,
                "aa",
                "a.jpg",
                "bb",
                "alice",
                Some(&stale_fp_gate),
            )
            .unwrap_err()
            .is::<contract::StaleCatalog>()
    );
    assert!(
        store
            .begin_creation(
                "/api/v2/node/P",
                "Trip",
                false,
                "Trip",
                "alice",
                Some(&stale_fp_gate),
            )
            .unwrap_err()
            .is::<contract::StaleCatalog>()
    );
    assert!(store.unsettled().unwrap().is_empty());
    assert!(store.unsettled_creations().unwrap().is_empty());
    assert_eq!(store.owner().unwrap(), None);

    // Refused replacement (image missing) must NOT claim owner.
    assert_eq!(
        store
            .begin_replacement(
                "u1",
                "/api/v2/image/NOPE",
                None,
                "aa",
                "a.jpg",
                "bb",
                "alice",
                None,
            )
            .unwrap(),
        Claim::Changed
    );
    assert_eq!(store.owner().unwrap(), None);

    // First actual claim (begin_upload -> Go) claims owner atomically; wrong owner is refused.
    let Claim::Go(send) = store
        .begin_upload(
            "u1",
            &album_at("/api/v2/album/A1"),
            "a.jpg",
            "aa",
            0,
            "alice",
            None,
        )
        .unwrap()
    else {
        panic!("expected Go");
    };
    assert_eq!(store.owner().unwrap().as_deref(), Some("alice"));
    assert!(
        store
            .begin_creation("/api/v2/node/P", "Trip", false, "Trip", "bob", None)
            .unwrap_err()
            .is::<contract::WrongOwner>()
    );
    assert!(
        store
            .link(
                &after.id,
                ready_rev,
                None,
                10,
                "/api/v2/album/A1",
                &["Trip".into()],
                None,
                Some("bob"),
            )
            .unwrap_err()
            .is::<contract::WrongOwner>()
    );
    // Finish the upload as REAL1 so begin_replacement stale gates run against a live copy.
    store
        .finish_upload(
            send.id,
            &RemoteImage {
                uri: "/api/v2/image/REAL1".into(),
                url: None,
            },
        )
        .unwrap();
    assert!(
        store
            .begin_replacement(
                "u1",
                "/api/v2/image/REAL1",
                None,
                "aa",
                "a.jpg",
                "bb",
                "alice",
                Some(&stale_rev_gate),
            )
            .unwrap_err()
            .is::<contract::StaleRevision>()
    );
    assert!(
        store
            .begin_replacement(
                "u1",
                "/api/v2/image/REAL1",
                None,
                "aa",
                "a.jpg",
                "bb",
                "alice",
                Some(&stale_fp_gate),
            )
            .unwrap_err()
            .is::<contract::StaleCatalog>()
    );
    assert!(store.unsettled().unwrap().is_empty());
}

/// Version 5 set photos aside by itself, so its holds are to be sorted once.
#[test]
fn a_version_5_ledger_keeps_its_holds_and_says_they_are_old() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("published.sqlite");
    drop(Store::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE gaps; DROP TABLE old_holds;
         INSERT INTO held VALUES ('u1');
         PRAGMA user_version = 5;",
    )
    .unwrap();
    drop(conn);
    drop(Store::open(&path).unwrap());
    let count = |file: &str, of: &str| -> i64 {
        let conn = Connection::open(dir.path().join(file)).unwrap();
        let sql = format!("SELECT COUNT(*) FROM {of}");
        conn.query_row(&sql, [], |r| r.get(0)).unwrap()
    };
    let now = |of| count("published.sqlite", of);
    assert_eq!((now("held"), now("gaps"), now("old_holds")), (1, 0, 1));
    assert_eq!(count("published-v5.sqlite", "held"), 1);
    // Opening it again changes nothing more.
    drop(Store::open(&path).unwrap());
    assert_eq!((now("held"), now("old_holds")), (1, 1));
    assert!(!dir.path().join("published-v5-2.sqlite").exists());
}
