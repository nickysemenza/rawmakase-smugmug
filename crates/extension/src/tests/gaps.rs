//! Initial gaps, explicit holds ("Never published"), releases/undo, and v5 -> v6 holds migration.
use super::collections::{EDITED, FakeApp, TRIP, setup};
use super::sync::{NEVER, NEW, collection, put, sends, start_with_trip, sync, synced, take};
use super::*;
use crate::collections::{App, Refreshed, refresh};

const NONE: [i64; 0] = [];

/// Trip has photo 1 on SmugMug, and photos 1 and 3 in its collection.
fn start_with_gap() -> (Harness, Arc<FakeApp>) {
    let (h, app) = start_with_trip();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    (h, app)
}

fn look(h: &Harness, app: &FakeApp) -> Refreshed {
    refresh(app, &*h.ledger).unwrap()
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

/// Fails the first removal, before (`after = false`) or after (`after = true`) the app did it.
struct Interrupt<'a>(&'a FakeApp, bool);
impl App for Interrupt<'_> {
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

// ---- Initial gaps & holds lifecycle ----

#[test]
fn an_old_gap_is_ignored_but_other_galleries_get_the_photo() {
    let (h, app) = start_with_gap();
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
    for case in [
        "needs_publishing_after_refresh",
        "re_added_to_gallery",
        "needs_publishing_without_refresh",
    ] {
        let (h, app) = start_with_gap();
        look(&h, &app);
        match case {
            "needs_publishing_after_refresh" => {
                put(&app, "Needs publishing", 3);
                let done = look(&h, &app);
                assert_eq!(
                    (done.ignored, app.tree()[NEW].clone()),
                    (0, vec![3]),
                    "case {case}"
                );
                assert_eq!(sync(&h, &[3])[0].0, Sent::Sent, "case {case}");
                assert_eq!(sends(&h).len(), 1, "case {case}");
                assert!(sends(&h)[0].contains(TRIP), "case {case}");
            }
            "re_added_to_gallery" => {
                take(&app, "Trip", 3);
                assert_eq!(look(&h, &app).ignored, 0, "case {case}");
                put(&app, "Trip", 3);
                let done = look(&h, &app);
                assert_eq!(
                    (done.ignored, app.tree()[NEW].clone()),
                    (0, vec![3]),
                    "case {case}"
                );
                assert_eq!(sync(&h, &[3])[0].0, Sent::Sent, "case {case}");
                assert!(sends(&h)[0].contains(TRIP), "case {case}");
            }
            "needs_publishing_without_refresh" => {
                assert_eq!(app.tree()[NEVER], NONE, "case {case}");
                put(&app, "Needs publishing", 3);
                let r1 = sync(&h, &[3]);
                let r2 = sync(&h, &[3]);
                let done = look(&h, &app);
                assert_eq!(sends(&h).len(), 1, "case {case}: {r1:?} {r2:?} {done:?}");
            }
            _ => unreachable!(),
        }
        h.host.finish().unwrap();
    }
}

#[test]
fn photos_that_were_never_published_stay_out_until_the_person_says_so() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
             (51, 'Trip', 50, 'collection'), (52, 'Old', 50, 'collection');
         INSERT INTO collection_photos VALUES (51, 1), (51, 3), (52, 4);",
    );
    let first = refresh(&app, &*ledger).unwrap();
    assert_eq!((first.ignored, first.aside, first.publish.len()), (1, 1, 0));
    assert_eq!(app.tree()[NEVER], [4]);

    for _ in 0..2 {
        take(&app, "Never published", 4);
        let undone = refresh(&app, &*ledger).unwrap();
        assert_eq!((undone.aside, undone.publish.len()), (1, 0));
        assert_eq!(app.tree()[NEVER], [4]);
    }
    put(&app, "Needs publishing", 3);
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!(done.aside, 1);
    assert_eq!(done.publish["Trip"], ["3.NEF"]);
    assert_eq!((&app.tree()[NEW], &app.tree()[NEVER]), (&vec![3], &vec![4]));

    put(&app, "Never published", 3);
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!((done.aside, done.publish.len()), (2, 0));
    assert_eq!(
        (&app.tree()[NEW], &app.tree()[NEVER]),
        (&vec![], &vec![3, 4])
    );
}

#[test]
fn a_held_photo_stays_held_in_new_galleries_until_released_to_both() {
    let (h, app) = start_with_gap();
    look(&h, &app);
    put(&app, "Never published", 3);
    let first = look(&h, &app);
    assert_eq!(first.aside, 1);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let two = look(&h, &app);
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let again = look(&h, &app);
    let held_result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {two:?} {again:?} {held_result:?}",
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
        "{sent:?} {result:?}"
    );
}

#[test]
fn a_hold_survives_leaving_a_collection_and_setting_aside_again_holds_during_sync() {
    let (h, app) = start_with_gap();
    look(&h, &app);
    put(&app, "Never published", 3);
    look(&h, &app);
    take(&app, "Trip", 3);
    look(&h, &app);
    assert_eq!(app.tree()[NEVER], vec![3]);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    look(&h, &app);
    assert_eq!((&app.tree()[NEW], &app.tree()[NEVER]), (&vec![], &vec![3]));

    put(&app, "Needs publishing", 3);
    look(&h, &app);
    assert_eq!(app.tree()[NEW], vec![3]);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn never_published_holds_before_joining_any_gallery() {
    for case in ["after_refresh", "after_sync"] {
        let (h, app) = synced();
        put(&app, "Never published", 3);
        if case == "after_refresh" {
            look(&h, &app);
        } else {
            sync(&h, &[1]);
        }
        put(&app, "Trip", 3);
        let result = sync(&h, &[3]);
        assert!(
            sends(&h).is_empty(),
            "case {case}: {:?} {result:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn a_photo_set_aside_during_a_sync_stays_set_aside() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    look(&h, &app);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let first = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty());
    take(&app, "Never published", 3);
    let second = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {first:?} {second:?}", sends(&h));
}

#[test]
fn never_published_counts_until_right_before_the_send() {
    let (h, app) = start_with_trip();
    put(&app, "Trip", 4);
    look(&h, &app);
    put(&app, "Trip", 3);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    let now = look(&h, &app);
    assert_eq!(now.aside, 2);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {now:?} {result:?}", sends(&h));
}

#[test]
fn undoing_changes_doesnt_release_a_photo_that_was_set_aside() {
    let (_dir, app, ledger) = setup();
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,3);");
    refresh(&app, &*ledger).unwrap();
    refresh(&app, &*ledger).unwrap();
    take(&app, "Trip", 3);
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    put(&app, "Trip", 3);
    let done = refresh(&app, &*ledger).unwrap();
    assert!(done.publish.is_empty(), "{done:?}");
    assert_eq!(app.tree()[NEVER], vec![3]);
}

#[test]
fn a_photo_newly_in_both_lists_stays_in_never_published() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Needs publishing", 3);
    put(&app, "Never published", 3);
    let done = look(&h, &app);
    assert_eq!((done.aside, done.publish.len()), (1, 0), "{done:?}");
    assert_eq!((&app.tree()[NEVER], &app.tree()[NEW]), (&vec![3], &vec![]));
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn releasing_a_held_photo_not_in_any_gallery_ends_the_hold() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    let done = look(&h, &app);
    assert_eq!((done.aside, app.tree()[NEVER].clone()), (1, vec![3]));
    put(&app, "Needs publishing", 3);
    let done = look(&h, &app);
    assert_eq!(
        (done.aside, &app.tree()[NEVER][..], &app.tree()[NEW][..]),
        (0, &NONE[..], &NONE[..])
    );
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert_eq!(sends(&h).len(), 1, "{:?} {result:?}", sends(&h));
}

#[test]
fn a_hold_blocks_new_uploads_but_still_replaces_already_published_copies() {
    let (h, app) = synced();
    put(&app, "Never published", 1);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 1);
    app.sql("UPDATE photos SET edited_at = '2030-01-01 00:00:00' WHERE id = 1");
    let done = look(&h, &app);
    assert_eq!(
        (&app.tree()[NEVER], &app.tree()[NEW], &app.tree()[EDITED]),
        (&vec![1], &vec![], &vec![1])
    );
    let result = sync(&h, &[1]);
    let sent = sends(&h);
    assert_eq!(sent.len(), 1, "{sent:?} {done:?} {result:?}");
    assert!(
        sent[0].starts_with("smug.replace:/api/v2/image/K1"),
        "{sent:?}"
    );
}

#[test]
fn add_to_gallery_uploads_a_held_photo_and_keeps_it_held_for_sync() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    look(&h, &app);
    assert_eq!((&app.tree()[NEVER], &app.tree()[NEW]), (&vec![3], &vec![]));

    h.begin(1, add_to("Trip")).unwrap();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert_eq!(result.files[0].result, Sent::Sent, "{result:?}");
    assert_eq!(sends(&h), vec![format!("smug.upload:{TRIP}:3.jpg")]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);

    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    look(&h, &app);
    assert_eq!((&app.tree()[NEVER], &app.tree()[NEW]), (&vec![3], &vec![]));
    let sync_result = sync(&h, &[3]);
    assert_eq!(
        sends(&h),
        vec![format!("smug.upload:{TRIP}:3.jpg")],
        "{sync_result:?}"
    );
}

#[test]
fn undo_in_needs_publishing_releases_held_photo() {
    for case in ["after_initial_gap", "after_fresh_addition"] {
        let (h, app) = start_with_trip();
        put(&app, "Trip", 1);
        if case == "after_initial_gap" {
            put(&app, "Trip", 3);
            look(&h, &app);
            assert_eq!(
                (&app.tree()[NEVER][..], &app.tree()[NEW][..]),
                (&NONE[..], &NONE[..]),
                "case {case}"
            );
            put(&app, "Needs publishing", 3);
            look(&h, &app);
            assert_eq!(app.tree()[NEW], vec![3], "case {case}");
        } else {
            put(&app, "Trip", 4);
            look(&h, &app);
            put(&app, "Trip", 3);
            look(&h, &app);
            assert_eq!(app.tree()[NEW], vec![3], "case {case}");
        }
        put(&app, "Never published", 3);
        look(&h, &app);
        if case == "after_fresh_addition" {
            look(&h, &app);
        }
        assert_eq!(
            (&app.tree()[NEVER], &app.tree()[NEW]),
            (&vec![3], &vec![]),
            "case {case}"
        );

        // Undo puts 3 back in Needs publishing.
        put(&app, "Needs publishing", 3);
        let result = sync(&h, &[3]);
        assert_eq!(result[0].0, Sent::Sent, "case {case}: {result:?}");
        assert_eq!(sends(&h).len(), 1, "case {case}: {:?}", sends(&h));
        h.host.finish().unwrap();
    }
}

#[test]
fn a_photo_put_back_after_an_interrupted_refresh_is_set_aside() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    look(&h, &app);
    assert_eq!(app.tree()[NEVER], vec![3]);
    put(&app, "Needs publishing", 3);
    assert!(refresh(&Interrupt(&app, true), &*h.ledger).is_err());
    assert_eq!((&app.tree()[NEVER], &app.tree()[NEW]), (&vec![], &vec![3]));
    put(&app, "Never published", 3);
    let done = look(&h, &app);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

// ---- v5 -> v6 upgrade & interrupted migration ----

#[test]
fn the_list_an_earlier_version_filled_empties_itself() {
    let (h, app) = start_with_gap();
    look(&h, &app);
    as_version_5(&h, &app);
    let done = look(&h, &app);
    assert_eq!((done.ignored, done.aside, done.publish.len()), (1, 0, 0));
    assert_eq!(app.tree()[NEVER], NONE);
    app.take_changes();
    assert_eq!(look(&h, &app).ignored, 1);
    assert_eq!(app.take_changes(), [""; 0]);
    assert!(sends(&h).is_empty());

    put(&app, "Never published", 3);
    look(&h, &app);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let done = look(&h, &app);
    assert_eq!((done.aside, done.publish.len()), (1, 0));
    assert_eq!(app.tree()[NEVER], [3]);
    h.host.finish().unwrap();
}

#[test]
fn holds_of_an_earlier_version_never_send_the_photo_to_its_old_gallery() {
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
    look(&h, &app);
    app.sql("DELETE FROM collections WHERE name = 'Never published'");
    for _ in 0..2 {
        assert_eq!(look(&h, &app).ignored, 1);
        assert!(!app.tree().contains_key(NEVER));
    }
    assert_eq!(sync(&h, &[3])[0].0, Sent::Skipped);
    h.host.finish().unwrap();
}

#[test]
fn v5_upgrade_preserves_explicit_never_published() {
    for case in [
        "new_before_upgrade_refresh_with_gap",
        "new_before_upgrade_refresh_empty_v5",
        "prior_explicit_never",
        "after_v5_catalog_restore",
    ] {
        let (h, app) = match case {
            "new_before_upgrade_refresh_with_gap" => {
                let (h, app) = start_with_gap();
                look(&h, &app);
                upgrade_with_gap(&h, &app);
                put(&app, "Never published", 4);
                (h, app)
            }
            "new_before_upgrade_refresh_empty_v5" => {
                let (h, app) = synced();
                upgrade(&h);
                put(&app, "Never published", 4);
                (h, app)
            }
            "prior_explicit_never" => {
                let (h, app) = synced();
                put(&app, "Never published", 4);
                look(&h, &app);
                assert_eq!(app.tree()[NEVER], [4], "case {case}");
                upgrade(&h);
                (h, app)
            }
            "after_v5_catalog_restore" => {
                let (h, app) = start_with_gap();
                look(&h, &app);
                app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
                look(&h, &app);
                upgrade_with_gap(&h, &app);
                app.sql("UPDATE meta SET value='500'");
                put(&app, "Never published", 4);
                assert!(
                    h.ledger.view(&app.catalog).unwrap().remembered.restored,
                    "case {case}"
                );
                (h, app)
            }
            _ => unreachable!(),
        };
        look(&h, &app);
        put(&app, "Trip", 4);
        let result = sync(&h, &[4]);
        assert!(
            sends(&h).is_empty(),
            "case {case}: {result:?} {:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn new_never_during_upgrade_sync() {
    let (h, app) = start_with_gap();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    put(&app, "Trip", 4);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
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
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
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

#[test]
fn new_never_after_interrupted_migration() {
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
    look(&h, &app);
    upgrade_with_gap(&h, &app);
    refresh(&Interrupt(&app, false), &*h.ledger).unwrap_err();
    assert_eq!(app.tree()[NEVER], [3]);
    let done = look(&h, &app);
    assert_eq!((done.ignored, done.aside), (1, 0));
    assert_eq!(app.tree()[NEVER], NONE);
}

#[test]
fn manual_recreation_after_deletion() {
    let (h, app) = synced();
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high', cast(max(id) as text) FROM collections;
         DELETE FROM collections WHERE name='Never published';",
    );
    put(&app, "Trip", 4);
    look(&h, &app);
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
    let (h, app) = start_with_gap();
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
    let (h, app) = start_with_gap();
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
