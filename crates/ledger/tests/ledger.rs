use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use contract::{Album, Claim, Ledger, LedgerError, PublishedCopy, RemoteImage, Saved, SendKind};
use ledger::Store;
use rusqlite::{Connection, params};
use tempfile::TempDir;

/// Claims right after the album was listed.
trait ClaimNow {
    fn claim_upload(&self, uuid: &str, album: &str, md5: &str) -> Result<Claim, LedgerError>;
    fn claim_replacement(
        &self,
        uuid: &str,
        image: &str,
        backup: &Saved,
        md5: &str,
    ) -> Result<Claim, LedgerError>;
}

impl ClaimNow for Store {
    fn claim_upload(&self, uuid: &str, album: &str, md5: &str) -> Result<Claim, LedgerError> {
        self.begin_upload(uuid, &album_at(album), "a.jpg", md5, self.mark()?)
    }

    fn claim_replacement(
        &self,
        uuid: &str,
        image: &str,
        backup: &Saved,
        md5: &str,
    ) -> Result<Claim, LedgerError> {
        self.begin_replacement(uuid, image, None, backup, "a.jpg", md5)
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
    let Claim::Go(sending) = store
        .claim_upload(photo_uuid, album, "0123456789abcdef0123456789abcdef")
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
    let backup = Saved {
        path: PathBuf::from("/backups/orig-img1.jpg"),
        md5: "11111111111111111111111111111111".into(),
    };
    assert_eq!(
        store
            .claim_replacement(
                "u-wrong",
                "/api/v2/image/IMG1",
                &backup,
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
                &backup,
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
            &backup,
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
            backup: backup.clone(),
        }
    );
    // Same image (even for another photo) -> Unsettled.
    assert_eq!(
        store
            .claim_replacement(
                "u-other",
                "/api/v2/image/IMG1",
                &backup,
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

    // Settled rows remain as history, including replacement's backup path and MD5,
    // and partial unique indexes enforce unsettled uniqueness directly in SQLite.
    let raw = Connection::open(&db_path).unwrap();
    let (bp, bm, state): (String, String, String) = raw
        .query_row(
            "SELECT backup_path, backup_md5, state FROM sends WHERE id = ?1",
            [rep.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(bp, "/backups/orig-img1.jpg");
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
            &backup,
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
        let backup = Saved {
            path: PathBuf::from("/b.jpg"),
            md5: "00".into(),
        };
        assert!(
            store
                .claim_replacement("u1", bad_image, &backup, "abcd")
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
            .begin_upload(uuid, &album, "a.jpg", md5, listed)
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
    let backup = Saved {
        path: PathBuf::from("/b.jpg"),
        md5: "aaaa".into(),
    };
    let Claim::Go(edit) = store
        .claim_replacement("u1", "/api/v2/image/IMG1", &backup, "cccc")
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

const VIEW_TABLES: &str = "ALTER TABLE photos ADD COLUMN edited_at TEXT;
     CREATE TABLE collections (id INTEGER PRIMARY KEY, name TEXT, parent INTEGER);
     CREATE TABLE collection_photos (collection INTEGER, photo INTEGER);";

#[test]
fn a_version_3_ledger_is_upgraded_in_place() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let store = Store::open(&path).unwrap();
    record_via_upload(&store, "u1", "/api/v2/album/A", "/api/v2/image/K1", None);
    let copies = store.copies_of("u1").unwrap();
    drop(store);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "INSERT INTO published_copies (image, photo_uuid, album)
             VALUES ('/api/v2/image/K2', 'u2', '/api/v2/album/A');
         ALTER TABLE published_copies DROP COLUMN exported;
         DROP TABLE galleries;
         PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(conn);

    for _ in 0..2 {
        assert_eq!(Store::open(&path).unwrap().copies_of("u1").unwrap(), copies);
    }
    let conn = Connection::open(&path).unwrap();
    let exported = |image: &str| -> Option<i64> {
        let sql = "SELECT exported FROM published_copies WHERE image = ?1";
        conn.query_row(sql, [image], |r| r.get(0)).unwrap()
    };
    // When a send started says nothing of when its file was exported.
    assert_eq!(exported("/api/v2/image/K1"), None);
    assert_eq!(exported("/api/v2/image/K2"), None);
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
            assert!(!gallery.photos.is_empty());
        }
    }
    assert!(view.edited.is_empty());
}

#[test]
fn a_view_waits_out_a_write_in_progress() {
    let dir = TempDir::new().unwrap();
    let (_, rmk) = sample_pair(dir.path(), false);
    let conn = Connection::open(&rmk).unwrap();
    conn.execute_batch(VIEW_TABLES).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO collections VALUES (1, 'x', NULL);")
        .unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        conn.execute_batch("COMMIT").unwrap();
    });
    assert_eq!(store.view(&rmk).unwrap().collections.len(), 1);
    writer.join().unwrap();
}
