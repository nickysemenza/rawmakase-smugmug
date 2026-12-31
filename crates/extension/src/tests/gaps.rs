//! Photos a gallery lacked from the start are left out of that gallery only,
//! with nothing for the person to sort out.
use super::collections::{FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, sync, take};
use super::*;
use crate::collections::{Refreshed, refresh};

/// Trip has photo 1 on SmugMug, and photos 1 and 3 in its collection.
fn start() -> (Harness, Arc<FakeApp>) {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection')");
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    (h, app)
}

fn look(h: &Harness, app: &FakeApp) -> Refreshed {
    refresh(app, &*h.ledger).unwrap()
}

const NONE: [i64; 0] = [];

#[test]
fn an_old_gap_is_ignored_but_other_galleries_get_the_photo() {
    let (h, app) = start();
    let first = look(&h, &app);
    assert_eq!((first.ignored, first.aside), (1, 0));
    assert_eq!(
        (&app.tree()[NEW][..], &app.tree()[NEVER][..]),
        (&NONE[..], &NONE[..])
    );
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Skipped);
    assert!(result[0].1.contains("never had it"), "{result:?}");

    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let done = look(&h, &app);
    assert_eq!(done.publish.keys().collect::<Vec<_>>(), ["Friends"]);
    assert_eq!(app.tree()[NEW], [3]);
    assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
    let sent = sends(&h);
    assert_eq!(sent.iter().filter(|s| s.contains("upload")).count(), 1);
    assert!(!sent.iter().any(|s| s.contains(TRIP)), "{sent:?}");
    h.host.finish().unwrap();
}

#[test]
fn asking_for_the_photo_or_adding_it_again_ends_the_gap() {
    for again in [false, true] {
        let (h, app) = start();
        look(&h, &app);
        if again {
            take(&app, "Trip", 3);
            assert_eq!(look(&h, &app).ignored, 0);
            put(&app, "Trip", 3);
        } else {
            put(&app, "Needs publishing", 3);
        }
        let done = look(&h, &app);
        assert_eq!((done.ignored, app.tree()[NEW].clone()), (0, vec![3]));
        assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
        assert!(sends(&h)[0].contains(TRIP));
        h.host.finish().unwrap();
    }
}

/// Makes the record what version 5 left: every gap a hold, and listed.
fn as_version_5(h: &Harness, app: &FakeApp) {
    let conn = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    conn.execute_batch(
        "INSERT INTO held SELECT DISTINCT photo_uuid FROM gaps;
         DELETE FROM gaps;
         INSERT INTO old_holds VALUES (1);
         INSERT INTO list_known SELECT o.collection, 3, 1 FROM own_lists o
         WHERE o.name = 'Never published';",
    )
    .unwrap();
    put(app, "Never published", 3);
}

#[test]
fn the_list_an_earlier_version_filled_empties_itself() {
    let (h, app) = start();
    look(&h, &app);
    as_version_5(&h, &app);
    let done = look(&h, &app);
    assert_eq!((done.ignored, done.aside, done.publish.len()), (1, 0, 0));
    assert_eq!(app.tree()[NEVER], NONE);
    app.take_changes();
    assert_eq!(look(&h, &app).ignored, 1);
    assert_eq!(app.take_changes(), [""; 0]);
    assert!(sends(&h).is_empty());

    // From now on what is put there stays there, and out of every gallery.
    put(&app, "Never published", 3);
    look(&h, &app);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let done = look(&h, &app);
    assert_eq!((done.aside, done.publish.len()), (1, 0));
    assert_eq!(app.tree()[NEVER], [3]);
    h.host.finish().unwrap();
}

/// A sync, a new gallery or an interruption before the first refresh of the
/// new version changes nothing about that.
#[test]
fn holds_of_an_earlier_version_never_send_the_photo_to_its_old_gallery() {
    let (h, app) = start();
    look(&h, &app);
    as_version_5(&h, &app);
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
    let done = look(&h, &app);
    assert_eq!((done.ignored, done.aside), (1, 0));
    assert_eq!(app.tree()[NEVER], NONE);
    h.host.finish().unwrap();
}

#[test]
fn a_deleted_empty_list_stays_deleted_until_a_photo_needs_it() {
    let (h, app) = start();
    look(&h, &app);
    app.sql("DELETE FROM collections WHERE name = 'Never published'");
    for _ in 0..2 {
        assert_eq!(look(&h, &app).ignored, 1);
        assert!(!app.tree().contains_key(NEVER));
    }
    assert_eq!(sync(&h, &[3])[0].0, Sent::Skipped);
    h.host.finish().unwrap();
}

/// Opens the record as version 5 left it, so that the real upgrade runs.
fn upgrade(h: &Harness) {
    let path = h.ledger._dir.path().join("published.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("DROP TABLE old_holds; DROP TABLE gaps; PRAGMA user_version = 5;")
        .unwrap();
    drop(db);
    drop(ledger::Store::open(&path).unwrap());
    assert!(path.with_file_name("published-v5.sqlite").exists());
}

fn upgrade_with_gap(h: &Harness, app: &FakeApp) {
    as_version_5(h, app);
    upgrade(h);
}

#[test]
fn new_never_before_upgrade_refresh() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    put(&app, "Never published", 4);
    look(&h, &app);
    let after = app.tree()[NEVER].clone();
    put(&app, "Trip", 4);
    let result = sync(&h, &[4]);
    assert!(
        sends(&h).is_empty(),
        "Never={after:?}, {result:?}, {:?}",
        sends(&h)
    );
}

#[test]
fn new_never_during_upgrade_sync() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    put(&app, "Trip", 4);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    put(&app, "Never published", 4);
    h.file(0, "4.jpg", Some("u4")).unwrap();
    h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
    look(&h, &app);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 4);
    let result = sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{result:?}, {:?}", sends(&h));
}

#[test]
fn moved_out_during_upgrade() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    app.sql("UPDATE collections SET parent=NULL WHERE name='Trip'");
    look(&h, &app);
    app.sql("UPDATE collections SET parent=50 WHERE name='Trip'");
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{result:?}, {:?}", sends(&h));
}

#[test]
fn delete_undo_during_upgrade_sync() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    app.sql(
        "DELETE FROM collection_photos WHERE collection=51; DELETE FROM collections WHERE id=51;",
    );
    sync(&h, &[1]);
    app.sql("INSERT INTO collections VALUES (51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,1),(51,3)");
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{result:?}, {:?}", sends(&h));
}

#[test]
fn new_add_in_rebuilt_collection() {
    let (h, app) = start();
    look(&h, &app);
    app.sql(
        "DELETE FROM collection_photos WHERE collection=51; DELETE FROM collections WHERE id=51;",
    );
    look(&h, &app);
    assert_eq!(app.tree()["SmugMug/Trip"], [1]);
    put(&app, "Trip", 3);
    let done = look(&h, &app);
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Sent, "{result:?}, {done:?}");
}

#[test]
fn new_add_after_restore() {
    let (h, app) = start();
    look(&h, &app);
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    look(&h, &app);
    take(&app, "Trip", 3);
    app.sql("UPDATE meta SET value='500'");
    assert!(h.ledger.view(&app.catalog).unwrap().remembered.restored);
    look(&h, &app);
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Sent, "{result:?}");
}

/// Fails the first removal, before or after the app did it.
struct Interrupt<'a>(&'a FakeApp, bool);
impl crate::collections::App for Interrupt<'_> {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.0.catalog.clone())
    }
    fn ask(&self, request: Value) -> Result<Value, String> {
        let fails = request["cmd"] == "remove_from_collection";
        if !fails || self.1 {
            let reply = self.0.ask(request)?;
            if !fails {
                return Ok(reply);
            }
        }
        Err("interrupted".into())
    }
}

#[test]
fn new_never_after_interrupted_migration() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    assert_eq!(
        refresh(&Interrupt(&app, true), &*h.ledger).unwrap_err(),
        "interrupted"
    );
    assert_eq!(app.tree()[NEVER], NONE);
    put(&app, "Never published", 3);
    look(&h, &app);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{result:?}, {:?}", sends(&h));
}

#[test]
fn a_refused_removal_is_finished_by_the_next_refresh() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    refresh(&Interrupt(&app, false), &*h.ledger).unwrap_err();
    assert_eq!(app.tree()[NEVER], [3]);
    let done = look(&h, &app);
    assert_eq!((done.ignored, done.aside), (1, 0));
    assert_eq!(app.tree()[NEVER], NONE);
}

#[test]
fn new_never_with_empty_v5() {
    let (h, app) = super::sync::synced();
    upgrade(&h);
    put(&app, "Never published", 4);
    look(&h, &app);
    put(&app, "Trip", 4);
    sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn prior_explicit_never() {
    let (h, app) = super::sync::synced();
    put(&app, "Never published", 4);
    look(&h, &app);
    assert_eq!(app.tree()[NEVER], [4]);
    upgrade(&h);
    look(&h, &app);
    put(&app, "Trip", 4);
    sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn manual_recreation_after_deletion() {
    let (h, app) = super::sync::synced();
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high', cast(max(id) as text) FROM collections;
             DELETE FROM collections WHERE name='Never published';",
    );
    put(&app, "Trip", 4);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], [4]);
    if !app.tree().contains_key(NEVER) {
        app.sql("INSERT INTO collections SELECT 90,'Never published',id,'collection' FROM collections WHERE name='SmugMug'");
    }
    put(&app, "Never published", 4);
    let result = sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{result:?}, {:?}", sends(&h));
}

#[test]
fn apply_matches_persistence() {
    let (h, app) = start();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    let compare = || {
        let v = h.ledger.view(&app.catalog).unwrap();
        let in_memory = crate::collections::observe(&*h.ledger, v)
            .map_err(|e| e.into_message())
            .unwrap();
        assert_eq!(
            in_memory.remembered,
            h.ledger.view(&app.catalog).unwrap().remembered
        );
    };
    compare();
    look(&h, &app);
    put(&app, "Never published", 4);
    take(&app, "Trip", 3);
    compare();
    put(&app, "Needs publishing", 4);
    compare();
    app.sql(
        "DELETE FROM collection_photos WHERE collection=51; DELETE FROM collections WHERE id=51;",
    );
    compare();
    app.sql("INSERT INTO collections VALUES (51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,1),(51,3)");
    compare();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    compare();
    app.sql("UPDATE meta SET value='500'");
    compare();
}

/// Version 5 didn't keep when a photo joined a collection, so one that did
/// before the first refresh of the new version waits until it is asked for.
#[test]
fn new_add_to_second_gallery_before_first_upgrade_look() {
    let (h, app) = start();
    let mut friends = album_at("/api/v2/album/Friends");
    friends.name = "Friends".into();
    h.smug.set_albums(vec![album_at(TRIP), friends.clone()]);
    let s = went(h.ledger.store.begin_upload(
        "u2",
        &friends,
        "2.jpg",
        &md5_bytes(b"friends"),
        h.ledger.store.mark().unwrap(),
        "nicky",
        None,
    ));
    h.ledger
        .store
        .finish_upload(
            s.id,
            &RemoteImage {
                uri: "/api/v2/image/F2".into(),
                url: None,
            },
        )
        .unwrap();
    look(&h, &app);
    assert_eq!(app.tree()["SmugMug/Friends"], [2]);
    upgrade_with_gap(&h, &app);
    put(&app, "Friends", 3);
    assert_eq!(look(&h, &app).ignored, 1);
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
    put(&app, "Needs publishing", 3);
    look(&h, &app);
    assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
}

#[test]
fn v5_restore_preserves_new_never() {
    let (h, app) = start();
    look(&h, &app);
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    app.sql("UPDATE meta SET value='500'");
    put(&app, "Never published", 4);
    assert!(h.ledger.view(&app.catalog).unwrap().remembered.restored);
    look(&h, &app);
    put(&app, "Trip", 4);
    sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}
