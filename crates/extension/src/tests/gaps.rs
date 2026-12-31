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
