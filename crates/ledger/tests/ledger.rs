use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use contract::{Ledger, PublishedCopy};
use ledger::Store;
use rusqlite::{Connection, params};
use tempfile::TempDir;

struct LrPhoto {
    id: i64,
    file_id: i64,
    idx_filename: String,
    base_name: String,
    extension: String,
    master_image: Option<i64>,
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
    uuid: Option<String>,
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
        "CREATE TABLE AgLibraryFile (
            id_local INTEGER PRIMARY KEY,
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

    for p in photos {
        conn.execute(
            "INSERT OR IGNORE INTO AgLibraryFile (id_local, baseName, extension, idx_filename)
             VALUES (?1, ?2, ?3, ?4)",
            params![p.file_id, p.base_name, p.extension, p.idx_filename],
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
            filename TEXT NOT NULL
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
            "INSERT INTO photos (id, filename) VALUES (?1, ?2)",
            params![p.id, p.filename],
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
                idx_filename: "IMG_0001.CR3".into(),
                base_name: "IMG_0001".into(),
                extension: "CR3".into(),
                master_image: None,
            },
            // Virtual copy sharing rootFile=100, with its own Adobe_images.id_local
            LrPhoto {
                id: 11,
                file_id: 100,
                idx_filename: "IMG_0001.CR3".into(),
                base_name: "IMG_0001".into(),
                extension: "CR3".into(),
                master_image: Some(10),
            },
            // Photo with empty idx_filename, falling back to baseName.extension
            LrPhoto {
                id: 20,
                file_id: 200,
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
                remote_id: Some("/image/IMG0002".into()),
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
                uuid: Some("uuid-master-10".into()),
            },
            RmkPhoto {
                id: 11,
                filename: "IMG_0001.CR3".into(),
                uuid: Some("uuid-vcopy-11".into()),
            },
            RmkPhoto {
                id: 20,
                filename: "DSC_0020.NEF".into(),
                uuid: Some("uuid-photo-20".into()),
            },
        ],
    );

    (lr_path, rmk_path)
}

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

    // Dry run writes nothing to the ledger and leaves sources untouched.
    let dry = store.import(&lr_path, &rmk_path, false).unwrap();
    assert_eq!(dry.published, 4);
    assert_eq!(dry.matched, 4);
    assert_eq!(dry.photos, 3);
    assert_eq!(dry.galleries, 2);
    assert_eq!(dry.other_services, 1);
    assert_eq!(dry.already_known, 0);
    assert!(dry.problems.is_empty());
    assert!(store.copies_of("uuid-master-10").unwrap().is_empty());
    assert!(store.copies_of("uuid-vcopy-11").unwrap().is_empty());
    assert!(store.copies_of("uuid-photo-20").unwrap().is_empty());

    // Apply records all copies, including both galleries and the virtual copy's own UUID.
    let applied = store.import(&lr_path, &rmk_path, true).unwrap();
    assert_eq!(applied, dry);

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

    let vcopy_copies = store.copies_of("uuid-vcopy-11").unwrap();
    assert_eq!(
        vcopy_copies,
        vec![PublishedCopy {
            photo_uuid: "uuid-vcopy-11".into(),
            album: "/api/v2/album/ALB001".into(),
            image: "/api/v2/image/IMG0003".into(),
            url: Some("https://example.smugmug.com/g1/i-IMG0003".into()),
        }]
    );

    let photo20_copies = store.copies_of("uuid-photo-20").unwrap();
    assert_eq!(
        photo20_copies,
        vec![PublishedCopy {
            photo_uuid: "uuid-photo-20".into(),
            album: "/api/v2/album/ALB002".into(),
            image: "/api/v2/image/IMG0004".into(),
            url: None,
        }]
    );

    // Sources must remain byte-identical with no sidecar files created.
    let after = dir_snapshot(sources_dir.path());
    assert_eq!(before, after);
}

#[test]
fn rerun_changed_uuids_album_conflict_and_plugin_copies_preserved() {
    let dir = TempDir::new().unwrap();
    let (lr_path, rmk_path) = sample_pair(dir.path(), false);
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    // Pre-record a plugin-only copy (not in Lightroom) and an album-conflicting copy.
    let plugin_only = PublishedCopy {
        photo_uuid: "uuid-plugin-only".into(),
        album: "/api/v2/album/LOCAL1".into(),
        image: "/api/v2/image/LOC0001".into(),
        url: Some("https://example.smugmug.com/local/i-LOC0001".into()),
    };
    store.record(&plugin_only).unwrap();

    let album_conflict = PublishedCopy {
        photo_uuid: "uuid-photo-20".into(),
        album: "/api/v2/album/DIFFERENT".into(),
        image: "/api/v2/image/IMG0004".into(),
        url: Some("https://example.smugmug.com/diff/i-IMG0004".into()),
    };
    store.record(&album_conflict).unwrap();

    // First import: 3 matched, 1 album conflict left unchanged and reported.
    let first = store.import(&lr_path, &rmk_path, true).unwrap();
    assert_eq!(first.published, 4);
    assert_eq!(first.matched, 3);
    assert_eq!(first.already_known, 1);
    assert_eq!(first.problems.len(), 1);
    assert!(first.problems[0].contains("/api/v2/image/IMG0004"));
    assert!(first.problems[0].contains("/api/v2/album/DIFFERENT"));
    assert_eq!(
        store.copies_of("uuid-photo-20").unwrap(),
        vec![album_conflict.clone()]
    );
    assert_eq!(
        store.copies_of("uuid-plugin-only").unwrap(),
        vec![plugin_only.clone()]
    );

    // Rerun adds nothing; all 4 are now already_known (3 matched + 1 album conflict).
    let rerun = store.import(&lr_path, &rmk_path, true).unwrap();
    assert_eq!(rerun.published, 4);
    assert_eq!(rerun.matched, 3);
    assert_eq!(rerun.already_known, 4);
    assert_eq!(rerun.problems.len(), 1);

    // RAWmakase re-imported with brand new UUIDs -> repoint existing image rows.
    let rmk_reimported = dir.path().join("reimported.rawmakase");
    create_rawmakase_catalog(
        &rmk_reimported,
        true,
        &[
            RmkPhoto {
                id: 10,
                filename: "IMG_0001.CR3".into(),
                uuid: Some("uuid-new-10".into()),
            },
            RmkPhoto {
                id: 11,
                filename: "IMG_0001.CR3".into(),
                uuid: Some("uuid-new-11".into()),
            },
            RmkPhoto {
                id: 20,
                filename: "DSC_0020.NEF".into(),
                uuid: Some("uuid-new-20".into()),
            },
        ],
    );

    let repoint = store.import(&lr_path, &rmk_reimported, true).unwrap();
    assert_eq!(repoint.published, 4);
    assert_eq!(repoint.matched, 3);
    // Only the unchanged album-conflict row was left alone; the 3 repointed rows were updated.
    assert_eq!(repoint.already_known, 1);
    assert_eq!(repoint.problems.len(), 1);

    // Old UUIDs no longer hold the repointed copies; new UUIDs do.
    assert!(store.copies_of("uuid-master-10").unwrap().is_empty());
    assert!(store.copies_of("uuid-vcopy-11").unwrap().is_empty());
    assert_eq!(store.copies_of("uuid-new-10").unwrap().len(), 2);
    assert_eq!(store.copies_of("uuid-new-11").unwrap().len(), 1);
    // Album-conflicting row and plugin-only copy remain unchanged.
    assert_eq!(
        store.copies_of("uuid-photo-20").unwrap(),
        vec![album_conflict]
    );
    assert_eq!(
        store.copies_of("uuid-plugin-only").unwrap(),
        vec![plugin_only]
    );
}

#[test]
fn filename_mismatch_is_problem_not_match() {
    let dir = TempDir::new().unwrap();
    let lr_path = dir.path().join("lr.lrcat");
    let rmk_path = dir.path().join("rmk.rawmakase");

    create_lightroom_catalog(
        &lr_path,
        false,
        &[
            LrPhoto {
                id: 1,
                file_id: 1,
                idx_filename: "GOOD_01.DNG".into(),
                base_name: "GOOD_01".into(),
                extension: "DNG".into(),
                master_image: None,
            },
            LrPhoto {
                id: 2,
                file_id: 2,
                idx_filename: "GOOD_02.DNG".into(),
                base_name: "GOOD_02".into(),
                extension: "DNG".into(),
                master_image: None,
            },
            LrPhoto {
                id: 3,
                file_id: 3,
                idx_filename: "LR_NAME.DNG".into(),
                base_name: "LR_NAME".into(),
                extension: "DNG".into(),
                master_image: None,
            },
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
            RmkPhoto {
                id: 1,
                filename: "GOOD_01.DNG".into(),
                uuid: Some("u1".into()),
            },
            RmkPhoto {
                id: 2,
                filename: "GOOD_02.DNG".into(),
                uuid: Some("u2".into()),
            },
            RmkPhoto {
                id: 3,
                filename: "OTHER_NAME.DNG".into(),
                uuid: Some("u3".into()),
            },
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let report = store.import(&lr_path, &rmk_path, true).unwrap();
    assert_eq!(report.published, 3);
    assert_eq!(report.matched, 2);
    assert_eq!(report.photos, 2);
    assert_eq!(report.problems.len(), 1);
    assert!(report.problems[0].contains("LR_NAME.DNG"));
    assert!(report.problems[0].contains("OTHER_NAME.DNG"));
    assert!(store.copies_of("u3").unwrap().is_empty());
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
            LrPhoto {
                id: 1,
                file_id: 1,
                idx_filename: "CAT_A_1.RAF".into(),
                base_name: "CAT_A_1".into(),
                extension: "RAF".into(),
                master_image: None,
            },
            LrPhoto {
                id: 2,
                file_id: 2,
                idx_filename: "CAT_A_2.RAF".into(),
                base_name: "CAT_A_2".into(),
                extension: "RAF".into(),
                master_image: None,
            },
            LrPhoto {
                id: 3,
                file_id: 3,
                idx_filename: "CAT_A_3.RAF".into(),
                base_name: "CAT_A_3".into(),
                extension: "RAF".into(),
                master_image: None,
            },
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
            RmkPhoto {
                id: 1,
                filename: "CAT_A_1.RAF".into(),
                uuid: Some("u1".into()),
            },
            RmkPhoto {
                id: 2,
                filename: "CAT_B_2.RAF".into(),
                uuid: Some("u2".into()),
            },
            RmkPhoto {
                id: 3,
                filename: "CAT_B_3.RAF".into(),
                uuid: Some("u3".into()),
            },
        ],
    );

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let err = store.import(&lr_path, &rmk_path, true).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("belong together"),
        "expected wrong-catalog error, got: {msg}"
    );
    // Nothing written even for the single matching row.
    assert!(store.copies_of("u1").unwrap().is_empty());
}

#[test]
fn replacement_begin_finish_and_newest_first_order() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    let first = store
        .begin_replacement("/api/v2/image/AAA1111", Path::new("/backups/first.jpg"))
        .unwrap();
    assert_eq!(first.image, "/api/v2/image/AAA1111");
    assert_eq!(first.backup, PathBuf::from("/backups/first.jpg"));
    assert!(first.finished.is_none());

    let second = store
        .begin_replacement("/api/v2/image/BBB2222", Path::new("/backups/second.jpg"))
        .unwrap();
    assert!(second.id > first.id);
    assert!(second.finished.is_none());

    store.finish_replacement(first.id).unwrap();

    let list = store.replacements().unwrap();
    assert_eq!(list.len(), 2);
    // Newest first.
    assert_eq!(list[0].id, second.id);
    assert_eq!(list[0].image, "/api/v2/image/BBB2222");
    assert_eq!(list[0].backup, PathBuf::from("/backups/second.jpg"));
    assert!(list[0].finished.is_none());

    assert_eq!(list[1].id, first.id);
    assert_eq!(list[1].image, "/api/v2/image/AAA1111");
    assert!(list[1].finished.is_some());

    // Finishing an unknown replacement ID fails cleanly.
    assert!(store.finish_replacement(999_999).is_err());
}

#[test]
fn record_same_image_updates_url_only() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    store
        .record(&PublishedCopy {
            photo_uuid: "u-orig".into(),
            album: "/api/v2/album/ALB1".into(),
            image: "/api/v2/image/IMG1".into(),
            url: Some("https://example.com/old".into()),
        })
        .unwrap();

    store
        .record(&PublishedCopy {
            photo_uuid: "u-other".into(),
            album: "/api/v2/album/ALB2".into(),
            image: "/api/v2/image/IMG1".into(),
            url: Some("https://example.com/new".into()),
        })
        .unwrap();

    assert!(store.copies_of("u-other").unwrap().is_empty());
    assert_eq!(
        store.copies_of("u-orig").unwrap(),
        vec![PublishedCopy {
            photo_uuid: "u-orig".into(),
            album: "/api/v2/album/ALB1".into(),
            image: "/api/v2/image/IMG1".into(),
            url: Some("https://example.com/new".into()),
        }]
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
    let msg = err.to_string();
    assert!(msg.contains("99"), "expected version in error, got: {msg}");
    assert!(
        msg.contains("newer"),
        "expected 'newer' in error, got: {msg}"
    );
}

#[test]
fn catalog_validation_and_missing_photo_uuids() {
    let dir = TempDir::new().unwrap();
    let (lr_path, rmk_path) = sample_pair(dir.path(), false);
    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();

    // Swapped catalogs are identified clearly.
    let swapped_lr = store.import(&rmk_path, &rmk_path, false).unwrap_err();
    assert!(
        swapped_lr.to_string().contains("RAWmakase"),
        "got: {swapped_lr}"
    );

    let swapped_rmk = store.import(&lr_path, &lr_path, false).unwrap_err();
    assert!(
        swapped_rmk.to_string().contains("Lightroom"),
        "got: {swapped_rmk}"
    );

    // RAWmakase catalog missing photo_uuids reports it specifically.
    let no_uuids = dir.path().join("no_uuids.rawmakase");
    create_rawmakase_catalog(
        &no_uuids,
        false,
        &[RmkPhoto {
            id: 10,
            filename: "IMG_0001.CR3".into(),
            uuid: None,
        }],
    );
    let missing_uuids_err = store.import(&lr_path, &no_uuids, false).unwrap_err();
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
        &[RmkPhoto {
            id: 1,
            filename: "OPEN.ARW".into(),
            uuid: Some("u-open".into()),
        }],
    );

    // Keep an open WAL writer connection on Lightroom (app is open with active -wal + -shm).
    let lr_writer = Connection::open(&lr_path).unwrap();
    lr_writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, baseName, extension, idx_filename);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, masterImage, rootFile);
             CREATE TABLE AgLibraryPublishedCollection (id_local INTEGER PRIMARY KEY, remoteCollectionId);
             CREATE TABLE AgRemotePhoto (id_local INTEGER PRIMARY KEY, collection, photo, remoteId, url);
             INSERT INTO AgLibraryFile VALUES (1, 'OPEN', 'ARW', 'OPEN.ARW');
             INSERT INTO Adobe_images VALUES (1, NULL, 1);
             INSERT INTO AgLibraryPublishedCollection VALUES (1, '/album/OPEN01');
             INSERT INTO AgRemotePhoto VALUES (1, 1, 1, '/image/OPENIMG', NULL);",
        )
        .unwrap();

    let store = Store::open(dir.path().join("ledger.sqlite")).unwrap();
    let report = store.import(&lr_path, &rmk_path, false).unwrap();
    assert_eq!(report.matched, 1);

    // Simulate an exclusive lock / orphaned WAL without -shm: must fail and say to close the app.
    drop(lr_writer);
    let orphan_lr = dir.path().join("orphan.lrcat");
    fs::copy(&lr_path, &orphan_lr).unwrap();
    fs::write(format!("{}-wal", orphan_lr.display()), b"uncheckpointed").unwrap();
    let err = store.import(&orphan_lr, &rmk_path, false).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("close lightroom"),
        "expected advice to close app, got: {msg}"
    );
    assert!(!Path::new(&format!("{}-shm", orphan_lr.display())).exists());

    // Active rollback journal on RAWmakase catalog must also fail and say to close the app.
    let hot_rmk = dir.path().join("hot.rawmakase");
    fs::copy(&rmk_path, &hot_rmk).unwrap();
    fs::write(format!("{}-journal", hot_rmk.display()), b"hot-journal").unwrap();
    let err = store.import(&lr_path, &hot_rmk, false).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("close rawmakase"),
        "expected advice to close RAWmakase, got: {msg}"
    );

    // Exclusive lock held on RAWmakase catalog fails and says to close the app.
    let rmk_locker = Connection::open(&rmk_path).unwrap();
    rmk_locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let err = store.import(&lr_path, &rmk_path, false).unwrap_err();
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("close rawmakase"),
        "expected advice to close RAWmakase on exclusive lock, got: {msg}"
    );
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

    // 70 good matches + 60 missing-album problems => 60 problems capped to 50 + summary line.
    for i in 1..=130 {
        let name = format!("IMG_{i:04}.DNG");
        lr_photos.push(LrPhoto {
            id: i,
            file_id: i,
            idx_filename: name.clone(),
            base_name: format!("IMG_{i:04}"),
            extension: "DNG".into(),
            master_image: None,
        });
        let collection_id = if i <= 70 { 1 } else { 2 };
        remotes.push(LrRemote {
            id: i,
            photo_id: i,
            collection_id,
            remote_id: Some(format!("/image/K{i:06}")),
            url: None,
        });
        rmk_photos.push(RmkPhoto {
            id: i,
            filename: name,
            uuid: Some(format!("uuid-{i}")),
        });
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
    let report = store.import(&lr_path, &rmk_path, false).unwrap();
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
fn concurrent_threads_and_multiple_open_stores() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("shared.sqlite");

    let store_a = Arc::new(Store::open(&db_path).unwrap());
    let store_b = Arc::new(Store::open(&db_path).unwrap());

    let mut handles = Vec::new();
    for worker in 0..4 {
        let store = if worker % 2 == 0 {
            Arc::clone(&store_a)
        } else {
            Arc::clone(&store_b)
        };
        handles.push(thread::spawn(move || {
            for i in 0..25 {
                let copy = PublishedCopy {
                    photo_uuid: format!("u-{worker}"),
                    album: "/api/v2/album/SHARED".into(),
                    image: format!("/api/v2/image/W{worker}I{i:02}"),
                    url: Some(format!("https://example.com/{worker}/{i}")),
                };
                store.record(&copy).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    for worker in 0..4 {
        let copies = store_a.copies_of(&format!("u-{worker}")).unwrap();
        assert_eq!(copies.len(), 25);
    }
    assert_eq!(store_b.published_photos().unwrap(), 4);
}
