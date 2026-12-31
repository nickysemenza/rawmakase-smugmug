//! Failing cases of a third review. What the person decided has to survive
//! whatever else runs, and a check has to hold when the thing it allows happens.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, sync, synced, take};
use super::*;
use crate::collections::refresh;

fn start() -> (Harness, Arc<FakeApp>) {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection')");
    (h, app)
}

#[test]
fn starting_over_doesnt_take_its_own_additions_for_a_release() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], vec![3]);
    app.sql("UPDATE meta SET value='500'");
    let done = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {done:?} {tree:?} {result:?}",
        sends(&h)
    );
}
#[test]
fn a_release_holds_without_a_refresh_in_between() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], Vec::<i64>::new());
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    let result2 = sync(&h, &[3]);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(
        sends(&h).len(),
        1,
        "{result:?} {result2:?} {done:?} {:?}",
        app.tree()
    );
}
#[test]
fn an_older_export_leaves_a_newer_upload_alone() {
    let (h, _app) = synced();
    for d in ["older", "newer"] {
        h.host
            .request(begin_req(
                d,
                h.export_dir.path(),
                1,
                json!({"action":"Add to gallery","gallery":"Trip"}),
            ))
            .unwrap();
    }
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });
    for d in ["newer", "older"] {
        let f = h.write_export(&format!("{d}.jpg"));
        h.host.request(file_req(d, 0, &f, Some("u3"))).unwrap();
        h.host.request(end_req(d, 1, false)).unwrap();
    }
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
}
#[test]
fn an_older_update_leaves_a_newer_file_that_was_there_alone() {
    let (h, _app) = synced();
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });
    for d in ["older", "newer"] {
        h.host
            .request(begin_req(
                d,
                h.export_dir.path(),
                1,
                json!({"action":"Update published"}),
            ))
            .unwrap();
    }
    for d in ["newer", "older"] {
        let f = h.write_export(&format!("{d}.jpg"));
        h.host.request(file_req(d, 0, &f, Some("u1"))).unwrap();
        h.host.request(end_req(d, 1, false)).unwrap();
    }
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}
#[test]
fn a_photo_taken_back_during_the_lookup_creates_nothing() {
    let (h, app) = synced();
    collection(&app, "set", "Travel", "SmugMug");
    collection(&app, "collection", "New", "Travel");
    put(&app, "New", 3);
    let hold = h.smug.folders.lock().unwrap();
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let start = Instant::now();
    while !h
        .log
        .snapshot()
        .iter()
        .any(|e| e.starts_with("smug.children"))
    {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::yield_now();
    }
    take(&app, "New", 3);
    drop(hold);
    let result = h.end(1, false).unwrap();
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    assert!(sends(&h).is_empty(), "{:?} {result:?} {links:?}", sends(&h));
}
#[test]
fn a_gallery_it_refuses_doesnt_claim_the_record() {
    let (h, app) = synced();
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album: album_at("/api/v2/album/Wed"),
            privacy: Privacy::Public,
        },
    );
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty());
    assert_eq!(h.ledger.owner().unwrap(), None, "{result:?}");
}
#[test]
fn a_stored_link_shows_no_secret() {
    let h = Harness::new();
    let mut album = album_at(TRIP);
    album.url = "https://example.org/Trip?token=old-fake-secret".into();
    h.ledger
        .store
        .begin_upload("u1", &album, "1.jpg", "bytes", 0, "nicky", None)
        .unwrap();
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    let mut texts = vec![];
    collect_texts(&panel, &mut texts);
    assert!(!texts.join(" ").contains("old-fake-secret"), "{texts:?}");
}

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
fn a_link_from_an_older_record_shows_no_secret() {
    let log = Arc::new(CallLog::default());
    let mut ledger = FakeLedger::new(log.clone());
    let path = ledger._dir.path().join("v4.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(V4_SCHEMA).unwrap();
    db.execute_batch("INSERT INTO sends(photo_uuid,kind,album,file_name,file_md5,link,started) VALUES ('u1','upload','/api/v2/album/Trip','1.jpg','bytes','https://example.org/Trip?token=old-fake-secret',123);").unwrap();
    drop(db);
    Arc::get_mut(&mut ledger).unwrap().store = ledger::Store::open(&path).unwrap();
    let h = Harness::from_parts(
        default_settings(),
        log.clone(),
        FakeSmug::new(log),
        ledger,
        FakeSignIn::new(Some("nicky")),
    );
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    let mut texts = vec![];
    collect_texts(&panel, &mut texts);
    assert!(!texts.join(" ").contains("old-fake-secret"), "{texts:?}");
}
#[test]
fn a_hold_survives_leaving_a_collection_and_setting_aside_again_holds_during_sync() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    assert_eq!(app.tree()[NEVER], vec![3]);
    put(&app, "Needs publishing", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], vec![3]);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    let tree = app.tree();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {tree:?} {result:?}", sends(&h));
}
#[test]
fn starting_over_keeps_a_held_photo_out_of_every_gallery() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    app.sql("UPDATE meta SET value='500'");
    let done = refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}
#[test]
fn an_export_that_read_too_early_leaves_the_history_alone() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let old = crate::collections::settled(
        &*h.ledger,
        &app.catalog,
        Duration::ZERO,
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let error = crate::collections::observe(&*h.ledger, old)
        .err()
        .unwrap()
        .into_message();
    let done = refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {done:?} {result:?} {error}",
        sends(&h)
    );
}
#[test]
fn a_decision_waits_until_the_account_can_be_told() {
    let h = Harness::new();
    h.ledger.claim_owner("other").unwrap();
    h.ledger
        .begin_creation(TOP, "Trip", false, "Trip", "other", None)
        .unwrap();
    let id = h.ledger.unsettled_creations().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.smug.offline.store(true, Ordering::SeqCst);
    h.host
        .click(PANEL_ID, &format!("not-created-{id}"))
        .unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(h.ledger.unsettled_creations().unwrap().len(), 1);
}
#[test]
fn somebody_elses_creation_isnt_settled() {
    let h = Harness::new();
    h.ledger.claim_owner("other").unwrap();
    h.ledger
        .begin_creation(TOP, "Trip", false, "Trip", "other", None)
        .unwrap();
    let id = h.ledger.unsettled_creations().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.host
        .click(PANEL_ID, &format!("not-created-{id}"))
        .unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(h.ledger.unsettled_creations().unwrap().len(), 1);
}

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

#[test]
fn a_record_from_before_collections_gets_no_links_by_name() {
    let log = Arc::new(CallLog::default());
    let mut ledger = FakeLedger::new(log.clone());
    let path = ledger._dir.path().join("v3.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(V3_SCHEMA).unwrap();
    db.execute_batch("INSERT INTO sends(photo_uuid,kind,album,image,file_name,file_md5,gallery,started,state,settled) VALUES ('u1','upload','/api/v2/album/Trip','/api/v2/image/K1','1.jpg','bytes','Trip',123,'finished',1);
    INSERT INTO published_copies VALUES('/api/v2/image/K1','u1','/api/v2/album/Trip',NULL);").unwrap();
    drop(db);
    Arc::get_mut(&mut ledger).unwrap().store = ledger::Store::open(&path).unwrap();
    let h = Harness::from_parts(
        default_settings(),
        log.clone(),
        FakeSmug::new(log),
        ledger,
        FakeSignIn::new(Some("nicky")),
    );
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    app.sql("INSERT INTO collections VALUES(50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'),(52,'Needs republishing',50,'collection');INSERT INTO collection_photos VALUES (52,4);");
    let done = refresh(&*app, &*h.ledger);
    let tree = app.tree();
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    put(&app, "Trip", 3);
    if done.is_ok() {
        sync(&h, &[3]);
    }
    assert!(
        sends(&h).is_empty() && tree[EDITED] == vec![4] && !links.contains_key(&51),
        "{:?} {links:?} {tree:?} {done:?}",
        sends(&h)
    );
}
#[test]
fn an_older_sync_leaves_a_newer_file_that_was_there_alone() {
    let (h, app) = synced();
    app.sql("UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });
    for d in ["older", "newer"] {
        h.host
            .request(begin_req(
                d,
                h.export_dir.path(),
                1,
                json!({"action":"Sync galleries"}),
            ))
            .unwrap();
    }
    for d in ["newer", "older"] {
        let f = h.write_export(&format!("{d}.jpg"));
        h.host.request(file_req(d, 0, &f, Some("u1"))).unwrap();
        h.host.request(end_req(d, 1, false)).unwrap();
    }
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}
#[test]
fn a_held_photo_stays_held_in_new_galleries_until_released_to_both() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let done = refresh(&*app, &*h.ledger).unwrap();
    let held_result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {done:?} {held_result:?}",
        sends(&h)
    );
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    let sent = sends(&h);
    assert!(
        sent.iter().any(|s| s.contains(TRIP))
            && sent
                .iter()
                .any(|s| s.contains("smug.create_gallery") && s.contains("Friends"))
            && sent
                .iter()
                .filter(|s| s.starts_with("smug.upload:"))
                .count()
                == 2,
        "{sent:?} {done:?} {result:?}",
    );
}
#[test]
fn a_collection_made_again_replaces_nothing() {
    let (h, app) = synced();
    app.sql("DELETE FROM collection_photos; DELETE FROM collections WHERE name='Trip'; INSERT INTO collections VALUES (100,'Trip',1,'collection'); UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
    refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[1]);
    assert!(
        sends(&h).is_empty() && result[0].0 == Sent::Failed,
        "{:?} {result:?}",
        sends(&h)
    );
}
#[test]
fn a_replacement_isnt_sent_if_another_image_has_the_file() {
    let (h, _app) = synced();
    h.smug.on_album_images(|_, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/Other".into(),
                url: None,
            },
            md5: md5_bytes(b"1.jpg"),
            processing: false,
            name: "other.jpg".into(),
        }])
    });
    h.begin(1, json!({"action":"Add to gallery", "gallery":"Trip"}))
        .unwrap();
    h.file(0, "1.jpg", Some("u1")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(
        sends(&h).is_empty(),
        "{:?} {result:?} {:?}",
        sends(&h),
        h.log.snapshot()
    );
}
#[test]
fn a_release_holds_after_a_refresh() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Needs publishing", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let results = sync(&h, &[3]);
    assert_eq!(sends(&h).len(), 1, "{results:?}");
}

#[test]
fn both_copies_of_a_photo_in_a_gallery_are_replaced() {
    let (h, app) = synced();
    let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    db.execute("INSERT INTO published_copies(image,photo_uuid,album,exported) VALUES ('/api/v2/image/K9','u1',?1,2000000000)",[TRIP]).unwrap();
    put(&app, "Needs republishing", 1);
    let result = sync(&h, &[1]);
    let marked = h.ledger.view(&app.catalog).unwrap().remembered.marked;
    assert!(
        sends(&h).len() == 2 && marked.is_empty(),
        "{:?} {result:?} {marked:?}",
        sends(&h)
    );
}
#[test]
fn a_mark_by_hand_counts_for_a_photo_that_is_behind_too() {
    let (h, app) = synced();
    let best = Album {
        name: "Best".into(),
        ..album_at("/api/v2/album/Best")
    };
    let id = went(h.ledger.store.begin_upload(
        "u1",
        &best,
        "1.jpg",
        "k9",
        h.ledger.store.mark().unwrap(),
        "nicky",
        None,
    ))
    .id;
    h.ledger
        .store
        .finish_upload(
            id,
            &RemoteImage {
                uri: "/api/v2/image/K9".into(),
                url: None,
            },
        )
        .unwrap();
    h.ledger
        .store
        .note_exported("u1", "/api/v2/image/K9", 2000000000)
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[EDITED], Vec::<i64>::new());
    app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
    put(&app, "Needs republishing", 1);
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 2, "{:?} {result:?}", sends(&h));
}
#[test]
fn a_send_settled_late_still_counts_as_there() {
    let (h, app) = synced();
    let pending = h
        .ledger
        .pending_upload("u3", TRIP, "3.jpg", &md5_bytes(b"4.jpg"));
    let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    db.execute(
        "UPDATE sends SET started=started-3601 WHERE id=?1",
        [pending.id],
    )
    .unwrap();
    h.ledger
        .store
        .finish_upload(
            pending.id,
            &RemoteImage {
                uri: "/api/v2/image/K3".into(),
                url: None,
            },
        )
        .unwrap();
    put(&app, "Trip", 4);
    let result = sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}
#[test]
fn an_older_sync_of_a_fresh_edit_leaves_the_newer_file_alone() {
    let (h, app) = synced();
    app.sql("UPDATE photos SET edited_at=datetime('now') WHERE id=1;");
    h.ledger
        .store
        .note_exported("u1", "/api/v2/image/K1", 1)
        .unwrap();
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });
    for d in ["older", "newer"] {
        h.host
            .request(begin_req(
                d,
                h.export_dir.path(),
                1,
                json!({"action":"Sync galleries"}),
            ))
            .unwrap();
    }
    for d in ["newer", "older"] {
        let f = h.write_export(&format!("{d}.jpg"));
        h.host.request(file_req(d, 0, &f, Some("u1"))).unwrap();
        h.host.request(end_req(d, 1, false)).unwrap();
    }
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}
