//! Per-collection identity, catalog moves and restores, collection id reuse,
//! renamed/duplicate/blocked lists, and doubt resolution via the panel.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, start_with_trip, sync, synced, take};
use super::*;
use crate::collections::{App, refresh};

fn reopen(h: &Harness, path: PathBuf) -> Arc<FakeApp> {
    let app = Arc::new(FakeApp::open(path));
    serve(&app, h.data_dir.path());
    app
}

fn moved(h: &Harness, app: &FakeApp) -> Arc<FakeApp> {
    let new_path = h.data_dir.path().join("Moved.rawmakase");
    std::fs::rename(&app.catalog, &new_path).unwrap();
    reopen(h, new_path)
}

fn upload_to_album(h: &Harness, uuid: &str, album: &Album, image: &str) {
    let mark = h.ledger.store.mark().unwrap();
    let s = went(
        h.ledger
            .store
            .begin_upload(uuid, album, "p.jpg", image, mark, "nicky", None),
    );
    h.ledger
        .store
        .finish_upload(
            s.id,
            &RemoteImage {
                uri: format!("/api/v2/image/{image}"),
                url: None,
            },
        )
        .unwrap();
}

// ---- Catalog moves and renames ----

#[test]
fn pending_list_decisions_survive_catalog_rename() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    put(&app, "Needs republishing", 1);
    let app = moved(&h, &app);
    refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    put(&app, "Trip", 3);
    let result = sync(&h, &[1, 3]);
    assert_eq!(
        sends(&h),
        vec!["smug.replace:/api/v2/image/K1"],
        "{tree:?} {result:?}"
    );
}

#[test]
fn renamed_linked_collection_survives_catalog_rename() {
    let (h, app) = synced();
    app.sql("UPDATE collections SET name='Summer' WHERE name='Trip'");
    refresh(&*app, &*h.ledger).unwrap();
    let app = moved(&h, &app);
    refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    put(&app, "Summer", 3);
    let result = sync(&h, &[3]);
    assert_eq!(
        sends(&h),
        vec![format!("smug.upload:{TRIP}:3.jpg")],
        "{tree:?} {result:?}"
    );
}

#[test]
fn two_renamed_lists_after_catalog_rename_do_not_publish_held_photos() {
    let (h, app) = synced();
    app.sql(
        "UPDATE collections SET name='Queue' WHERE name='Needs publishing';
         UPDATE collections SET name='Hold' WHERE name='Never published';",
    );
    let app = moved(&h, &app);
    let refreshed = refresh(&*app, &*h.ledger);
    put(&app, "Hold", 3);
    put(&app, "Trip", 3);
    if h.begin(1, json!({"action": "Sync galleries"})).is_ok() {
        h.file(0, "3.jpg", Some("u3")).unwrap();
        let _ = h.end(1, false);
    }
    assert!(sends(&h).is_empty(), "{:?} {refreshed:?}", sends(&h));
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
    let app = reopen(&h, renamed);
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

#[test]
fn moving_to_unrelated_catalog_drops_remembered_ids_and_keeps_holds_and_marks() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    put(&app, "Needs republishing", 1);
    refresh(&*app, &*h.ledger).unwrap();

    let other_dir = tempfile::tempdir().unwrap();
    let other = Arc::new(FakeApp::new(other_dir.path()));
    other.sql(
        "INSERT INTO collections VALUES (1, 'SmugMug', NULL, 'set'), (2, 'BrandNew', 1, 'collection');
         INSERT INTO collection_photos VALUES (2, 4);",
    );
    serve(&other, h.data_dir.path());

    let before = h.ledger.view(&other.catalog).unwrap();
    assert!(!before.remembered.known);
    assert!(before.remembered.lists.is_empty());
    assert!(before.remembered.links.is_empty());
    assert!(before.remembered.held.contains(&3));
    assert!(before.remembered.marked.contains(&1));

    refresh(&*other, &*h.ledger).unwrap();
    let after = h.ledger.view(&other.catalog).unwrap();
    assert!(after.remembered.held.contains(&3));
    assert!(after.remembered.held.contains(&4));
    assert!(after.remembered.marked.contains(&1));
}

// ---- Catalog restores and collection id reuse ----

#[test]
fn a_restored_catalog_starts_over_and_publishes_nothing_by_itself() {
    let (h, app) = synced();
    let high = |n: u32| {
        app.sql(&format!(
            "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', '{n}')"
        ));
    };
    high(900);
    refresh(&*app, &*h.ledger).unwrap();
    high(500);
    put(&app, "Trip", 3);
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(err.message.contains("refresh first"), "{err:?}");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.ignored, done.publish.len()), (1, 0));
    h.host.finish().unwrap();
}

#[test]
fn catalog_restored_during_export_sends_nothing() {
    for case in ["without_refresh_renamed", "with_refresh_before_file"] {
        let (h, app) = synced();
        app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
        if case == "without_refresh_renamed" {
            put(&app, "Trip", 3);
            refresh(&*app, &*h.ledger).unwrap();
        } else {
            refresh(&*app, &*h.ledger).unwrap();
            put(&app, "Trip", 3);
        }
        h.begin(1, json!({"action": "Sync galleries"})).unwrap();
        if case == "without_refresh_renamed" {
            app.sql("UPDATE meta SET value='500'; UPDATE collections SET name='Private' WHERE name='Trip'");
            assert!(
                !h.ledger.view(&app.catalog).unwrap().remembered.ready,
                "case {case}"
            );
        } else {
            app.sql("UPDATE meta SET value='500'");
            let now = refresh(&*app, &*h.ledger).unwrap();
            assert_eq!(now.ignored, 1, "case {case}");
        }
        h.file(0, "3.jpg", Some("u3")).unwrap();
        let result = h.end(1, false).unwrap();
        assert!(
            sends(&h).is_empty(),
            "case {case}: {:?} {result:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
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
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

#[test]
fn starting_over_keeps_a_held_photo_out_of_every_gallery() {
    let (h, app) = start_with_trip();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((&app.tree()[NEVER], &app.tree()[NEW]), (&vec![3], &vec![]));
    app.sql("UPDATE meta SET value='500'");
    let done = refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

#[test]
fn a_restored_catalog_releases_no_photo() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], [3]);
    let backup = h.data_dir.path().join("Before.rawmakase");
    app.sql(&format!("VACUUM INTO '{}'", backup.display()));
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((&app.tree()[NEW], &app.tree()[NEVER]), (&vec![], &vec![3]));
    assert!(
        h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .held
            .contains(&3)
    );
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    let restored = h.ledger.view(&app.catalog).unwrap();
    let result = refresh(&*app, &*h.ledger).unwrap();
    let after = h.ledger.view(&app.catalog).unwrap();
    let sent = sync(&h, &[3]);
    assert!(
        after.remembered.held.contains(&3) && sends(&h).is_empty(),
        "restore={}, held={:?}, refresh={result:?}, sync={sent:?}, sends={:?}",
        restored.remembered.restored,
        after.remembered.held,
        sends(&h)
    );
}

#[test]
fn a_restored_catalog_holds_what_a_returning_collection_had_unpublished() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections");
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let backup = h.data_dir.path().join("Before.rawmakase");
    app.sql(&format!("VACUUM INTO '{}'", backup.display()));
    app.sql(
        "DELETE FROM collection_photos WHERE collection IN
             (SELECT id FROM collections WHERE name='Trip');
         DELETE FROM collections WHERE name='Trip';",
    );
    sync(&h, &[1]);
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    refresh(&*app, &*h.ledger).unwrap();
    assert!(app.tree()[NEVER].contains(&3));
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn restored_catalog_reusing_a_gallery_id_does_not_publish_there() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    app.sql(
        "INSERT INTO collections VALUES(1,'SmugMug',NULL,'set'),(2,'Old',1,'collection');
         INSERT INTO collection_photos VALUES(2,1);
         INSERT INTO meta VALUES('collection_id_high','2');",
    );
    refresh(&*app, &*h.ledger).unwrap();
    let backup = h.data_dir.path().join("Before.rawmakase");
    app.sql(&format!("VACUUM INTO '{}'", backup.display()));
    collection(&app, "collection", "Travel", "SmugMug");
    app.sql("UPDATE meta SET value=(SELECT max(id) FROM collections)");
    put(&app, "Travel", 2);
    sync(&h, &[2]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let target = h.ledger.copies_of("u2").unwrap()[0].album.clone();
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    collection(&app, "collection", "Private", "SmugMug");
    app.sql("UPDATE meta SET value=(SELECT max(id) FROM collections)");
    put(&app, "Private", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3]);
    assert!(
        !sends(&h)
            .iter()
            .any(|s| s == &format!("smug.upload:{target}:3.jpg")),
        "{:?} {result:?}",
        sends(&h)
    );
}

#[test]
fn restored_catalog_reusing_a_list_id_does_not_release_held_photo() {
    let (h, app) = synced();
    put(&app, "Trip", 4);
    put(&app, "Never published", 4);
    refresh(&*app, &*h.ledger).unwrap();
    let high = h.ledger.view(&app.catalog).unwrap().id.collections;
    app.sql(&format!(
        "INSERT OR REPLACE INTO meta VALUES('collection_id_high','{high}');
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM collections WHERE name='Needs publishing');
         DELETE FROM collections WHERE name='Needs publishing';"
    ));
    let backup = h.data_dir.path().join("Before.rawmakase");
    app.sql(&format!("VACUUM INTO '{}'", backup.display()));
    refresh(&*app, &*h.ledger).unwrap();
    assert!(
        h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .held
            .contains(&4)
    );
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    let id = high + 1;
    app.sql(&format!(
        "INSERT INTO collections VALUES({id},'Desk',NULL,'collection');
         INSERT OR REPLACE INTO meta VALUES('collection_id_high','{id}');
         INSERT INTO collection_photos VALUES({id},4),({id},3);"
    ));
    let refreshed = refresh(&*app, &*h.ledger);
    if h.begin(1, json!({"action": "Sync galleries"})).is_ok() {
        h.file(0, "4.jpg", Some("u4")).unwrap();
        let _ = h.end(1, false);
    }
    assert!(
        h.ledger.copies_of("u4").unwrap().is_empty(),
        "refreshed={refreshed:?}, sends={:?}",
        sends(&h)
    );
}

#[test]
fn undoing_the_list_of_photos_set_aside_doesnt_release_them() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE meta SET value='500'");
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
}

// ---- Own-list identity, renames, duplicates, and doubt resolution ----

#[test]
fn a_catalog_from_before_the_refresh_made_its_collections_is_refused() {
    let (h, app) = synced();
    let before = h.ledger.view(&app.catalog).unwrap();
    let trip_id = before
        .collections
        .iter()
        .find(|(_, c)| c.name == "Trip")
        .unwrap()
        .0;
    app.sql(&format!(
        "DELETE FROM collection_photos; DELETE FROM collections;
         INSERT INTO collections VALUES (1,'SmugMug',NULL,'set'),({trip_id},'Private',1,'collection');
         INSERT INTO collection_photos VALUES ({trip_id},3);"
    ));
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.publish.len(), done.link_doubts.len()), (0, 1));
    assert_eq!(app.tree()["SmugMug/Private"], [3]);

    answer_doubt(&h, "drop-link-", "Something else");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.aside, done.publish.len()), (1, 0));
    assert_eq!(app.tree()["SmugMug/Private"], [3]);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn a_renamed_list_is_still_the_plugins_own() {
    let (h, app) = start_with_trip();
    upload(&h.ledger, "u2", TRIP, "K2");
    app.sql("INSERT INTO collection_photos VALUES (51,3);");
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE collections SET name='Saved' WHERE name='Never published'");
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(err.contains("Never published is now called Saved"), "{err}");
    answer_doubt(&h, "keep-list-", "It's still the list");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert!(done.publish.is_empty(), "{done:?}");
}

#[test]
fn a_gallery_renamed_as_a_list_keeps_its_photos() {
    let (h, app) = synced();
    app.sql("UPDATE collections SET name='Never published' WHERE name='Trip'");
    put(&app, "Never published", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert!(app.tree()[NEVER].contains(&3), "{done:?} {:?}", app.tree());
}

#[test]
fn a_list_of_the_persons_own_is_never_emptied() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE meta SET value='500'; UPDATE collections SET name='Queue' WHERE name='Needs republishing'; INSERT INTO collections VALUES (90,'Needs republishing',1,'collection'); INSERT INTO collection_photos VALUES (90,3);");
    let result = refresh(&*app, &*h.ledger);
    assert_eq!(app.tree()[EDITED], vec![3], "{result:?} {:?}", app.tree());
}

#[test]
fn a_renamed_list_isnt_published_after_a_new_start() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    let mut best = album_at("/api/v2/album/Best");
    best.name = "Best".into();
    h.smug.set_albums(vec![album_at(TRIP), best.clone()]);
    upload(&h.ledger, "u1", TRIP, "K1");
    upload_to_album(&h, "u2", &best, "K2");
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE collections SET name='Queue' WHERE name='Needs publishing'; UPDATE collections SET name='Moved' WHERE name='Trip'; UPDATE collections SET name='Other' WHERE name='Best'");
    take(&app, "Moved", 1);
    take(&app, "Other", 2);
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Needs publishing is now called Queue"),
        "{err}"
    );
    answer_doubt(&h, "retire-list-", "It's my own collection");
    let now = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(now.link_doubts.len(), 2, "{now:?}");
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {now:?} {result:?}", sends(&h));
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
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM collections WHERE name='Never published');
         DELETE FROM collections WHERE name='Never published';
         INSERT INTO collections SELECT * FROM gone;
         INSERT INTO collection_photos SELECT id,3 FROM gone;
         INSERT INTO collection_photos SELECT id,4 FROM gone;",
    );
    let err = h.begin(2, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(
        err.message
            .contains("Never published is now called Do not send"),
        "{err:?}"
    );
    assert!(sends(&h).is_empty());
    answer_doubt(&h, "retire-list-", "It's my own collection");
    refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[3, 4]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).len() == 1 && sends(&h)[0].contains(TRIP),
        "{:?} {result:?}",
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
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).len() == 1 && sends(&h)[0].contains(TRIP),
        "{:?} {result:?}",
        sends(&h)
    );
}

#[test]
fn a_list_that_was_deleted_and_brought_back_is_still_the_plugins() {
    let (h, app) = synced();
    put(&app, "Needs publishing", 3);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("UPDATE collections SET name='Foo' WHERE name='Needs publishing'");
    put(&app, "Foo", 3);
    app.sql(
        "CREATE TABLE gone AS SELECT * FROM collections WHERE name='Foo';
         CREATE TABLE gone_photos AS SELECT * FROM collection_photos
             WHERE collection IN (SELECT id FROM gone);
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM gone);
         DELETE FROM collections WHERE name='Foo';",
    );
    sync(&h, &[1]);
    app.sql(
        "INSERT INTO collections SELECT * FROM gone;
         INSERT INTO collection_photos SELECT * FROM gone_photos;",
    );
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(
        err.message.contains("Needs publishing is now called Foo"),
        "{err:?}"
    );
    answer_doubt(&h, "keep-list-", "It's still the list");
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn duplicate_own_lists_both_count_and_are_reported() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Trip", 4);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 2);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql(
        "UPDATE collections SET name='Former' WHERE name='Never published';
         CREATE TABLE gone AS SELECT * FROM collections WHERE name='Former';
         DELETE FROM collections WHERE name='Former';",
    );
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("INSERT INTO collections SELECT * FROM gone;");
    put(&app, "Former", 3);
    put(&app, "Never published", 4);
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Never published is now called Former"),
        "{err}"
    );
    answer_doubt(&h, "keep-list-", "It's still the list");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.duplicate_lists.len(), 1, "{done:?}");
    assert!(
        done.duplicate_lists[0].contains("2 Never published"),
        "{done:?}"
    );
    assert!(done.publish.is_empty(), "{done:?}");
    assert_eq!(app.tree()[NEVER], vec![2, 3, 4]);
    let result = sync(&h, &[3, 4]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));

    done.save(h.data_dir.path(), &Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    assert!(texts(&panel).contains("2 Never published"));
}

#[test]
fn a_reused_former_list_id_in_a_restored_catalog_is_blocked_and_reported() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high', '900')");
    refresh(&*app, &*h.ledger).unwrap();
    app.sql(
        "UPDATE meta SET value = '500';
         UPDATE collections SET name = 'Vacation' WHERE name = 'Never published';",
    );
    put(&app, "Vacation", 3);
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Never published is now called Vacation"),
        "{err}"
    );
    answer_doubt(&h, "retire-list-", "It's my own collection");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.blocked_lists.len(), 1, "{done:?}");
    assert!(
        done.blocked_lists[0].contains("Vacation")
            && done.blocked_lists[0].contains("Never published")
    );

    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
    done.save(h.data_dir.path(), &Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    assert!(texts(&panel).contains("Vacation has the id of an earlier Never published list"));
}

#[test]
fn refresh_after_restoring_catalog_never_links_reused_former_list_id() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    let mut best = album_at("/api/v2/album/Best");
    best.name = "Best".into();
    h.smug.set_albums(vec![album_at(TRIP), best.clone()]);
    upload(&h.ledger, "u1", TRIP, "K1");
    upload_to_album(&h, "u2", &best, "K2");
    app.sql(
        "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'), (51, 'Trip', 50, 'collection');
         INSERT INTO collection_photos VALUES (51, 1), (51, 3);",
    );
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("DELETE FROM collection_photos WHERE collection = 54; DELETE FROM collections WHERE id = 54;");
    refresh(&*app, &*h.ledger).unwrap();
    assert!(
        h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .lists
            .contains_key(&56)
    );

    app.sql(
        "DELETE FROM collection_photos; DELETE FROM collections; DELETE FROM meta;
         INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'), (52, 'Friends', 50, 'collection');
         INSERT INTO collection_photos VALUES (52, 4);",
    );
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Needs republishing is now called Friends"),
        "{err}"
    );
    answer_doubt(&h, "retire-list-", "It's my own collection");
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert!(
        !h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .links
            .contains_key(&56)
    );
    assert!(
        done.blocked_lists
            .iter()
            .any(|msg| msg.contains("Best") && msg.contains("Never published"))
    );

    app.take_changes();
    refresh(&*app, &*h.ledger).unwrap();
    assert!(app.take_changes().is_empty());
}

struct Refused<'a>(&'a FakeApp);
impl App for Refused<'_> {
    fn catalog(&self) -> Result<PathBuf, String> {
        self.0.catalog()
    }
    fn ask(&self, r: Value) -> Result<Value, String> {
        if r["cmd"] == "add_to_collection" {
            return Err("busy".into());
        }
        self.0.ask(r)
    }
}

#[test]
fn interrupted_refresh_does_not_drop_manual_mark() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[EDITED], [1]);
    app.sql(
        "DELETE FROM collection_photos WHERE collection IN (SELECT id FROM collections WHERE name='Needs republishing');
         DELETE FROM collections WHERE name='Needs republishing';",
    );
    assert_eq!(refresh(&Refused(&app), &*h.ledger).unwrap_err(), "busy");
    assert!(
        h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .marked
            .contains(&1)
    );
    refresh(&*app, &*h.ledger).unwrap();
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 1, "{result:?}");
}

#[test]
fn list_moved_out_of_smugmug_offers_only_retire_and_stale_choice_is_refused() {
    let (h, app) = synced();
    app.sql("UPDATE collections SET parent=NULL WHERE name='Never published'");
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(err.contains("moved out of the SmugMug set"), "{err}");

    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let mut buttons = Vec::new();
    collect_buttons(&panel, &mut buttons);
    assert!(
        !buttons.iter().any(|(id, _)| id.starts_with("keep-list-")),
        "{buttons:?}"
    );
    let retire_id = buttons
        .iter()
        .find(|(id, _)| id.starts_with("retire-list-"))
        .unwrap()
        .0
        .clone();

    app.sql("UPDATE collections SET name='Renamed' WHERE name='Never published'");
    h.click_and_wait(&retire_id);
    assert!(refresh(&*app, &*h.ledger).is_err());

    answer_doubt(&h, "retire-list-", "It's my own collection");
    refresh(&*app, &*h.ledger).unwrap();
}

#[test]
fn a_mark_stays_until_every_gallery_has_the_photo() {
    let (h, app) = synced();
    let best = Album {
        name: "Best".into(),
        ..album_at("/api/v2/album/Best")
    };
    h.smug.set_albums(vec![album_at(TRIP), best.clone()]);
    upload_to_album(&h, "u3", &best, "K3");
    upload_to_album(&h, "u4", &best, "K4");
    upload_to_album(&h, "u1", &best, "K9");

    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Needs republishing", 1);
    let first = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(first.edited[0].1.len(), 2);
    assert_eq!(app.tree()["SmugMug/Best"], [1, 3, 4]);
    take(&app, "Best", 3);
    take(&app, "Best", 4);
    app.sql("UPDATE collections SET name='Favorites' WHERE name='Best'");
    let pending = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(
        (pending.link_doubts.len(), app.tree()[EDITED].clone()),
        (1, vec![1])
    );

    sync(&h, &[1]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(sends(&h), ["smug.replace:/api/v2/image/K1"]);

    answer_doubt(&h, "keep-link-", "Still Best");
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()["SmugMug/Favorites"], [1, 3, 4]);
    refresh(&*app, &*h.ledger).unwrap();
    let two = sync(&h, &[1]);
    assert!(
        sends(&h).iter().any(|s| s.contains("K9")),
        "{two:?} {:?}",
        sends(&h)
    );
}

#[test]
fn a_deleted_collection_that_undo_brings_back_keeps_its_gallery() {
    let (h, app) = synced();
    app.sql(
        "UPDATE collections SET name='Summer' WHERE name='Trip';
         INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;",
    );
    refresh(&*app, &*h.ledger).unwrap();
    app.sql(
        "CREATE TABLE saved AS SELECT * FROM collections WHERE name='Summer';
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM saved);
         DELETE FROM collections WHERE name='Summer';",
    );
    sync(&h, &[1]);
    assert!(sends(&h).is_empty());
    app.sql(
        "INSERT INTO collections SELECT * FROM saved;
         INSERT INTO collection_photos SELECT id,1 FROM saved;
         INSERT INTO collection_photos SELECT id,2 FROM saved;",
    );
    refresh(&*app, &*h.ledger).unwrap();
    let second = sync(&h, &[1]);
    assert!(sends(&h).is_empty(), "{second:?} {:?}", sends(&h));
}

#[test]
fn an_answer_counts_only_for_the_photos_that_were_shown() {
    let (h, app) = synced();
    take(&app, "Trip", 1);
    take(&app, "Trip", 2);
    put(&app, "Trip", 3);
    app.sql("UPDATE collections SET name='Summer' WHERE name='Trip'");
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let mut buttons = Vec::new();
    collect_buttons(&panel, &mut buttons);
    let id = buttons
        .iter()
        .find(|(id, _)| id.starts_with("drop-link-"))
        .unwrap()
        .0
        .clone();
    let before = h.ledger.view(&app.catalog).unwrap().remembered;
    put(&app, "Summer", 4);
    h.click_and_wait(&id);
    let after = h.ledger.view(&app.catalog).unwrap().remembered;
    assert_eq!(before.revision, after.revision, "held={:?}", after.held);
}

#[test]
fn a_collection_whose_gallery_got_another_one_stays_out() {
    let (h, app) = synced();
    app.sql(
        "INSERT INTO meta SELECT 'collection_id_high',cast(max(id) as text) FROM collections;
         CREATE TABLE saved AS SELECT * FROM collections WHERE name='Trip';
         DELETE FROM collection_photos WHERE collection IN (SELECT id FROM saved);
         DELETE FROM collections WHERE name='Trip';",
    );
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()["SmugMug/Trip"], [1, 2]);
    app.sql(
        "UPDATE saved SET name='Old trip';
         INSERT INTO collections SELECT * FROM saved;
         INSERT INTO collection_photos SELECT id,3 FROM saved;",
    );
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.blocked_lists.len(), 1, "{done:?}");
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}
