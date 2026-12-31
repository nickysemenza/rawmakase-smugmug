//! Failing cases of a review of the redesign: what the person set aside stays so,
//! whatever happens to the collections it was in.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, sync, synced, take};
use super::*;
use crate::collections::refresh;

#[test]
fn never_published_holds_before_the_photo_is_in_any_gallery() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {tree:?} {done:?} {result:?}",
        sends(&h)
    );
}

#[test]
fn a_photo_set_aside_during_a_sync_stays_set_aside() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let first = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty());
    take(&app, "Never published", 3);
    let second = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {first:?} {second:?}", sends(&h));
}

#[test]
fn a_renamed_list_brought_back_after_a_refresh_is_no_gallery() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    app.sql(
        "UPDATE collections SET name='Do not send' WHERE name='Never published';
        CREATE TABLE gone AS SELECT * FROM collections WHERE name='Do not send';
        DELETE FROM collection_photos WHERE collection IN (SELECT id FROM gone);
        DELETE FROM collections WHERE name='Do not send';",
    );
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    // Undo add, Undo create, Undo delete, and include unheld photo 4 to prove
    // the former list can never become a gallery.
    app.sql("INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM collections WHERE name='Never published');
         DELETE FROM collections WHERE name='Never published';
         INSERT INTO collections SELECT * FROM gone;
         INSERT INTO collection_photos SELECT id,3 FROM gone;
         INSERT INTO collection_photos SELECT id,4 FROM gone;");
    let tree = app.tree();
    let err = h.begin(2, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(
        err.message
            .contains("Never published is now called Do not send"),
        "{err:?} {tree:?}"
    );
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
    answer_doubt(&h, "retire-list-", "It's my own collection");
    refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3, 4]);
    assert!(sends(&h).is_empty(), "{:?} {tree:?} {result:?}", sends(&h));
}

#[test]
fn a_gallery_collection_brought_back_keeps_its_photos_set_aside() {
    let (h, app) = synced();
    collection(&app, "collection", "Private", "SmugMug");
    put(&app, "Private", 3);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;
        CREATE TABLE gone AS SELECT * FROM collections WHERE name='Private';
        DELETE FROM collection_photos WHERE collection IN (SELECT id FROM gone);
        DELETE FROM collections WHERE name='Private';",
    );
    sync(&h, &[1]);
    app.sql(
        "INSERT INTO collections SELECT * FROM gone;
         INSERT INTO collection_photos SELECT id,3 FROM gone;",
    );
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {tree:?} {result:?}", sends(&h));
}

#[test]
fn a_renamed_collection_without_its_photos_stays_linked() {
    let (h, app) = synced();
    app.sql("UPDATE collections SET name='Summer' WHERE name='Trip'");
    take(&app, "Summer", 1);
    take(&app, "Summer", 2);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.link_doubts.len(), 1, "{done:?}");
    assert!(app.tree()["SmugMug/Summer"].is_empty());
    put(&app, "Summer", 3);
    let skipped = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {skipped:?}", sends(&h));
    answer_doubt(&h, "keep-link-", "Still Trip");
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).len() == 1 && sends(&h)[0].contains(TRIP),
        "{:?} {done:?} {tree:?} {result:?}",
        sends(&h)
    );
}

struct LostReply<'a>(&'a FakeApp);
impl crate::collections::App for LostReply<'_> {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.0.catalog.clone())
    }
    fn ask(&self, request: Value) -> Result<Value, String> {
        let result = self.0.ask(request.clone())?;
        if request["cmd"] == "remove_from_collection" {
            return Err("reply lost after removal".into());
        }
        Ok(result)
    }
}

#[test]
fn a_photo_put_back_after_an_interrupted_refresh_is_set_aside() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    put(&app, "Needs publishing", 3);
    let err = refresh(&LostReply(&app), &*h.ledger).unwrap_err();
    assert!(err.contains("reply lost"));
    assert_eq!(app.tree()[NEVER], Vec::<i64>::new());
    assert_eq!(app.tree()[NEW], vec![3]);
    // Undo the last thing the extension did, or just drag 3 back to Never.
    put(&app, "Never published", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {tree:?} {done:?} {result:?}",
        sends(&h)
    );
}

#[test]
fn never_published_works_after_it_was_brought_back() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql(
        "CREATE TABLE gone AS SELECT * FROM collections WHERE name='Never published';
        DELETE FROM collections WHERE name='Never published';",
    );
    refresh(&*app, &*h.ledger).unwrap();
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;
         DELETE FROM collections WHERE name='Never published';
         INSERT INTO collections SELECT * FROM gone;",
    );
    put(&app, "Never published", 3);
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {tree:?} {result:?}", sends(&h));
}

#[test]
fn a_claim_that_waited_is_checked_again() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    // Another writer (e.g. a refresh in observe) has the ledger write slot.
    let writer = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE;UPDATE remembered_catalog SET revision=revision+1")
        .unwrap();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let start = Instant::now();
    while !h
        .log
        .snapshot()
        .iter()
        .any(|e| e.starts_with("ledger.begin_upload"))
    {
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::yield_now();
    }
    take(&app, "Trip", 3);
    writer.execute_batch("COMMIT").unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn a_decision_without_a_known_owner_waits_for_the_account_too() {
    let log = Arc::new(CallLog::default());
    let mut ledger = FakeLedger::new(log.clone());
    let path = ledger._dir.path().join("v4.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let schema = include_str!("decisions.rs")
        .split_once("const V4_SCHEMA: &str = \"")
        .unwrap()
        .1
        .split_once("\";")
        .unwrap()
        .0;
    db.execute_batch(schema).unwrap();
    db.execute_batch("INSERT INTO sends(photo_uuid,kind,album,file_name,file_md5,started) VALUES ('u1','upload','/api/v2/album/Trip','1.jpg','bytes',123);").unwrap();
    drop(db);
    Arc::get_mut(&mut ledger).unwrap().store = ledger::Store::open(&path).unwrap();
    let h = Harness::from_parts(
        default_settings(),
        log.clone(),
        FakeSmug::new(log),
        ledger,
        FakeSignIn::new(Some("nicky")),
    );
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "look-send-1").unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    h.smug.offline.store(true, Ordering::SeqCst);
    h.host.click(PANEL_ID, "abandon-send-1").unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 2);
    assert_eq!(h.ledger.unsettled().unwrap().len(), 1);
}

#[test]
fn starting_over_makes_no_gallery_of_a_renamed_list() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE collections SET name='Queue' WHERE name='Never published'");
    app.sql("UPDATE meta SET value='500'");
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(err.contains("Never published is now called Queue"), "{err}");
    answer_doubt(&h, "retire-list-", "It's my own collection");
    refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).len() == 1 && sends(&h)[0].contains(TRIP),
        "{:?} {tree:?} {result:?}",
        sends(&h)
    );
}

struct Changing<'a>(&'a FakeApp, AtomicUsize);
impl crate::collections::App for Changing<'_> {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.0.catalog.clone())
    }
    fn ask(&self, request: Value) -> Result<Value, String> {
        let answer = self.0.ask(request.clone())?;
        if request["cmd"] == "photos" && request["limit"] == 1 {
            if self.1.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                put(self.0, "Trip", 4)
            } else {
                take(self.0, "Trip", 4)
            }
        }
        Ok(answer)
    }
}

#[test]
fn a_refresh_that_gave_up_keeps_decisions() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    let changing = Changing(&app, AtomicUsize::new(0));
    let failed = refresh(&changing, &*h.ledger);
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(changing.1.load(Ordering::SeqCst), 8);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn undo_in_needs_publishing_counts_as_adding() {
    let (h, app) = original_start();
    put(&app, "Trip", 1); // provide one shared photo for initial link
    put(&app, "Trip", 4);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], vec![3]);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3, 4]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    put(&app, "Needs publishing", 3); // Undo refresh's remove_from_collection
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(!sends(&h).is_empty(), "{:?} {tree:?} {result:?}", sends(&h));
}

#[test]
fn undo_in_needs_republishing_counts_as_adding() {
    let (h, app) = synced();
    app.sql("UPDATE photos SET edited_at='2020-01-01 00:00:00' WHERE id=1;");
    h.ledger
        .store
        .note_exported("u1", "/api/v2/image/K1", 1)
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[EDITED], vec![1]);
    sync(&h, &[1]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(app.tree()[EDITED].len(), 0);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Needs republishing", 1); // Undo refresh's remove_from_collection
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 2, "{:?} {result:?}", sends(&h));
}

fn original_start() -> (Harness, Arc<FakeApp>) {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection')");
    (h, app)
}

#[test]
fn a_collection_of_virtual_copies_refreshes() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    app.sql(
        "UPDATE photos SET master_id=1 WHERE id=3;
        INSERT INTO collections VALUES(50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection');
        INSERT INTO collection_photos VALUES(51,3);",
    );
    let done = refresh(&*app, &*h.ledger);
    assert!(done.is_ok(), "{done:?}");
}

#[test]
fn an_older_export_leaves_an_upload_the_person_confirmed_alone() {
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
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("lost".into())));
    h.smug.on_find(|_, _, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/ARRIVED".into(),
                url: None,
            },
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
            name: "newer.jpg".into(),
        }])
    });
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });
    let f = h.write_export("newer.jpg");
    h.host
        .request(file_req("newer", 0, &f, Some("u3")))
        .unwrap();
    h.host.request(end_req("newer", 1, false)).unwrap();
    let id = h.ledger.unsettled().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, &format!("look-send-{id}")).unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    h.host
        .click(PANEL_ID, &format!("record-send-{id}-ARRIVED"))
        .unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 2);
    assert_eq!(
        h.ledger.copies_of("u3").unwrap()[0].image,
        "/api/v2/image/ARRIVED"
    );
    let f = h.write_export("older.jpg");
    h.host
        .request(file_req("older", 0, &f, Some("u3")))
        .unwrap();
    h.host.request(end_req("older", 1, false)).unwrap();
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
}

#[test]
fn a_catalog_that_was_renamed_keeps_its_lists_and_decisions() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    put(&app, "Needs republishing", 1);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE collections SET name='Later' WHERE name='Needs publishing'");
    let renamed = h.data_dir.path().join("Renamed.rawmakase");
    app.sql(&format!("VACUUM INTO '{}'", renamed.display()));
    let app = Arc::new(FakeApp::open(renamed));
    serve(&app, h.data_dir.path());
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Needs publishing is now called Later"),
        "{err}"
    );
    answer_doubt(&h, "retire-list-", "It's my own collection");
    let done = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    assert_eq!((&tree[NEVER], &tree[EDITED]), (&vec![3], &vec![1]));
    assert_eq!(done.blocked_lists.len(), 1, "{done:?}");
    put(&app, "Later", 4);
    let result = sync(&h, &[1, 3, 4]);
    let sent = sends(&h);
    assert!(
        sent.len() == 1 && sent[0].starts_with("smug.replace"),
        "{sent:?} {result:?}"
    );
}
