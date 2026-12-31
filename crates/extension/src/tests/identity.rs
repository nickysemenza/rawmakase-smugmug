//! Per-collection identity, catalog moves and restores, unconfirmed list entries,
//! Add to gallery holds, and non-blocking catalog checks inside ledger writes.
use super::collections::{EDITED, FakeApp, TRIP, serve};
use super::sync::{NEVER, NEW, collection, put, sends, sync, synced, take};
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
    let before = sends(&h);
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    collection(&app, "collection", "Private", "SmugMug");
    app.sql("UPDATE meta SET value=(SELECT max(id) FROM collections)");
    put(&app, "Private", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(
        !sends(&h)
            .iter()
            .any(|s| s == &format!("smug.upload:{target}:3.jpg")),
        "before {before:?}, after {:?}, tree {tree:?}, {result:?}",
        sends(&h)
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
    let tree = app.tree();
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 1, "{tree:?} {result:?}");
}

#[test]
fn add_to_gallery_uploads_a_held_photo_and_keeps_it_held_for_sync() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], [3]);
    assert!(app.tree()[NEW].is_empty());

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert_eq!(result.files[0].result, Sent::Sent, "{result:?}");
    assert_eq!(sends(&h), vec![format!("smug.upload:{TRIP}:3.jpg")]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);

    // The hold still keeps photo 3 out of other galleries on Sync.
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], [3]);
    assert!(app.tree()[NEW].is_empty());
    let sync_result = sync(&h, &[3]);
    assert_eq!(
        sends(&h),
        vec![format!("smug.upload:{TRIP}:3.jpg")],
        "{sync_result:?}"
    );
}

#[test]
fn gate_blocks_send_when_catalog_changes_without_revision_bump() {
    for replace in [false, true] {
        let (h, app) = synced();
        let id = if replace { 1 } else { 3 };
        let marker = if replace {
            "ledger.begin_replacement"
        } else {
            "ledger.begin_upload"
        };
        if replace {
            put(&app, "Needs republishing", 1);
        } else {
            put(&app, "Trip", 3);
        }
        h.begin(1, json!({"action": "Sync galleries"})).unwrap();
        let writer =
            rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        h.file(0, &format!("{id}.jpg"), Some(&format!("u{id}")))
            .unwrap();
        let start = Instant::now();
        while !h.log.snapshot().iter().any(|e| e.starts_with(marker)) {
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
        take(&app, "Trip", id);
        writer.execute_batch("COMMIT").unwrap();
        let result = h.end(1, false).unwrap();
        assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
    }
}

#[test]
fn busy_catalog_does_not_block_other_ledger_writers() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    let view = h.ledger.view(&app.catalog).unwrap();
    let gate = Gate {
        catalog: view.id,
        revision: view.remembered.revision,
        fingerprint: view.fingerprint,
    };
    let db = rusqlite::Connection::open(&app.catalog).unwrap();
    db.execute_batch("BEGIN IMMEDIATE; UPDATE photos SET edited_at='2025-01-01' WHERE id=3;")
        .unwrap();
    let other = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    other.busy_timeout(Duration::from_secs(10)).unwrap();

    let ledger = h.ledger.clone();
    let start = Instant::now();
    let join = std::thread::spawn(move || {
        ledger
            .store
            .begin_upload(
                "u3",
                &album_at(TRIP),
                "3.jpg",
                "fake",
                0,
                "nicky",
                Some(&gate),
            )
            .unwrap_err()
            .to_string()
    });
    let mut max_wait = Duration::ZERO;
    while !join.is_finished() {
        let probe = Instant::now();
        other.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        max_wait = max_wait.max(probe.elapsed());
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed = start.elapsed();
    let err = join.join().unwrap();
    db.execute_batch("ROLLBACK").unwrap();
    assert!(
        max_wait < Duration::from_millis(400) && elapsed < Duration::from_millis(400),
        "other ledger writer waited {max_wait:?} (gate took {elapsed:?}, err={err})"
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
        "u4 was held and never added to Needs publishing: refreshed={refreshed:?}, sends={:?}",
        sends(&h)
    );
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
        "moved-out list must not offer keep-list: {buttons:?}"
    );
    let retire_id = buttons
        .iter()
        .find(|(id, _)| id.starts_with("retire-list-"))
        .unwrap()
        .0
        .clone();

    // Change the collection after the panel showed it: click must not take effect.
    app.sql("UPDATE collections SET name='Renamed' WHERE name='Never published'");
    let before = count_panel_updates(&h.host.recorded());
    h.host.click(PANEL_ID, &retire_id).unwrap();
    h.host.wait_for(|r| count_panel_updates(r) > before);
    assert!(
        refresh(&*app, &*h.ledger).is_err(),
        "stale click must not have retired the changed list"
    );

    // Reopen panel to see the current name, then retire cleanly.
    answer_doubt(&h, "retire-list-", "It's my own collection");
    refresh(&*app, &*h.ledger).unwrap();
}

#[test]
fn moving_to_unrelated_catalog_drops_remembered_ids_and_keeps_holds_and_marks() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    put(&app, "Needs republishing", 1);
    refresh(&*app, &*h.ledger).unwrap();

    // Open a different catalog where nothing matches by name.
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
    assert!(app.tree()[NEW].is_empty());
    assert_eq!(app.tree()[NEVER], [3]);
    let prior = h.ledger.view(&app.catalog).unwrap();
    assert!(prior.remembered.held.contains(&3));
    std::fs::rename(backup, &app.catalog).unwrap();
    let app = reopen(&h, app.catalog.clone());
    let restored = h.ledger.view(&app.catalog).unwrap();
    let result = refresh(&*app, &*h.ledger).unwrap();
    let after = h.ledger.view(&app.catalog).unwrap();
    let tree = app.tree();
    let sent = sync(&h, &[3]);
    assert!(
        after.remembered.held.contains(&3) && sends(&h).is_empty(),
        "restore flag={}, held={:?}, tree={tree:?}, refresh={result:?}, sync={sent:?}, sends={:?}",
        restored.remembered.restored,
        after.remembered.held,
        sends(&h)
    );
}

#[test]
fn a_mark_stays_until_every_gallery_has_the_photo() {
    let (h, app) = synced();
    let best = Album {
        name: "Best".into(),
        ..album_at("/api/v2/album/Best")
    };
    h.smug.set_albums(vec![album_at(TRIP), best.clone()]);
    for (id, key) in [(3, "K3"), (4, "K4")] {
        let mark = h.ledger.store.mark().unwrap();
        let sent = h.ledger.store.begin_upload(
            &format!("u{id}"),
            &best,
            &format!("{id}.jpg"),
            key,
            mark,
            "nicky",
            None,
        );
        let image = RemoteImage {
            uri: format!("/api/v2/image/{key}"),
            url: None,
        };
        h.ledger.store.finish_upload(went(sent).id, &image).unwrap();
    }
    let mark = h.ledger.store.mark().unwrap();
    let sent = h
        .ledger
        .store
        .begin_upload("u1", &best, "1.jpg", "k9", mark, "nicky", None);
    let image = RemoteImage {
        uri: "/api/v2/image/K9".into(),
        url: None,
    };
    h.ledger.store.finish_upload(went(sent).id, &image).unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Needs republishing", 1);
    let first = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(first.edited[0].1.len(), 2);
    assert_eq!(app.tree()["SmugMug/Best"], [1, 3, 4]);
    take(&app, "Best", 3);
    take(&app, "Best", 4);
    app.sql("UPDATE collections SET name='Favorites' WHERE name='Best'");
    let pending = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(pending.link_doubts.len(), 1);
    assert_eq!(app.tree()[EDITED], [1]);
    let one = sync(&h, &[1]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(sends(&h), ["smug.replace:/api/v2/image/K1"]);
    answer_doubt(&h, "keep-link-", "Still Best");
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()["SmugMug/Favorites"], [1, 3, 4]);
    let again = refresh(&*app, &*h.ledger).unwrap();
    let two = sync(&h, &[1]);
    assert!(
        sends(&h).iter().any(|s| s.contains("K9")),
        "first={first:?} pending={pending:?}, first sync={one:?}, after confirmation={again:?}, second sync={two:?}, sends={:?}",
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
    // Sync while Summer is absent. No writes to catalog, Undo remains available.
    let first = sync(&h, &[1]);
    assert!(sends(&h).is_empty());
    app.sql(
        "INSERT INTO collections SELECT * FROM saved;
             INSERT INTO collection_photos SELECT id,1 FROM saved;
             INSERT INTO collection_photos SELECT id,2 FROM saved;",
    );
    let result = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    let second = sync(&h, &[1]);
    assert!(
        sends(&h).is_empty(),
        "first={first:?} tree={tree:?} refresh={result:?} second={second:?} sends={:?}",
        sends(&h)
    );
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
    let updates = count_panel_updates(&h.host.recorded());
    h.host.click(PANEL_ID, &id).unwrap();
    h.host.wait_for(|r| count_panel_updates(r) > updates);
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
