//! Ways a sync could send something nobody asked for, found by a review.
use super::collections::{FakeApp, TRIP, serve, setup, upload};
use super::sync::{NEVER, collection, put, sends, sync, synced, take};
use super::*;
use crate::collections::refresh;
use crate::redact::Redactor;

fn redactor() -> Redactor {
    let redactor = Redactor::default();
    let settings = json!({"api-key": "test-api-key", "api-secret": "super-secret-value-xyz"});
    redactor.learn(Path::new("/nowhere"), settings.as_object().unwrap());
    redactor
}

#[test]
fn a_catalog_from_before_the_refresh_made_its_collections_is_refused() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    let mut best = album_at("/api/v2/album/Best");
    best.name = "Best".into();
    h.smug.set_albums(vec![album_at(TRIP), best.clone()]);
    upload(&h.ledger, "u1", TRIP, "K1");
    let mark = h.ledger.store.mark().unwrap();
    let s = went(
        h.ledger
            .store
            .begin_upload("u2", &best, "2.jpg", "k2", mark, "nicky", None),
    );
    h.ledger
        .store
        .finish_upload(
            s.id,
            &RemoteImage {
                uri: "/api/v2/image/K2".into(),
                url: None,
            },
        )
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    let before = h.ledger.view(&app.catalog).unwrap();
    let trip_id = before
        .collections
        .iter()
        .find(|(_, c)| c.name == "Trip")
        .unwrap()
        .0;
    let best_id = before
        .collections
        .iter()
        .find(|(_, c)| c.name == "Best")
        .unwrap()
        .0;
    app.sql(&format!("DELETE FROM collection_photos; DELETE FROM collections; INSERT INTO collections VALUES (1,'SmugMug',NULL,'set'),({trip_id},'Private',1,'collection'),({best_id},'Other',1,'collection'); INSERT INTO collection_photos VALUES ({trip_id},3);"));
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(err.message.contains("refresh first"), "{err:?}");
    // The next refresh takes it for what it is: nothing in it is news.
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.aside, done.publish.len()), (1, 0));
    assert_eq!(app.tree()["SmugMug/Private"], [3]);
}

#[test]
fn an_empty_collection_made_again_isnt_linked_by_its_name() {
    let (h, app) = synced();
    app.sql("DELETE FROM collection_photos; DELETE FROM collections WHERE name='Trip'; INSERT INTO collections VALUES (100,'Trip',1,'collection');");
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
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
fn a_photo_taken_out_while_the_gallery_is_listed_is_not_published() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    h.smug.on_album_images(move |_, _| {
        take(&app, "Trip", 3);
        Ok(vec![])
    });
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
}

#[test]
fn a_catalog_restored_during_an_export_stops_it() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    app.sql("UPDATE meta SET value='500'; UPDATE collections SET name='Private' WHERE name='Trip'");
    assert!(!h.ledger.view(&app.catalog).unwrap().remembered.ready);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn nothing_goes_in_a_folder_that_was_never_confirmed() {
    let (h, app) = synced();
    collection(&app, "set", "Travel", "SmugMug");
    collection(&app, "collection", "Lisbon", "Travel");
    put(&app, "Lisbon", 3);
    h.ledger
        .begin_creation(TOP, "Travel", true, "New", "nicky", None)
        .unwrap();
    h.smug.add_child(TOP, "Travel", ChildKind::Folder);
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
}

#[test]
fn a_renamed_list_is_still_the_plugins_own() {
    let (_dir, app, ledger) = setup();
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,3);");
    refresh(&app, &*ledger).unwrap();
    app.sql("UPDATE collections SET name='Saved' WHERE name='Never published'");
    let done = refresh(&app, &*ledger).unwrap();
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
fn the_record_knows_the_last_collection_a_refresh_made() {
    let (dir, app, ledger) = setup();
    let mut zulu = album_at("/api/v2/album/Zulu");
    zulu.name = "Zulu".into();
    let s = went(ledger.store.begin_upload(
        "u4",
        &zulu,
        "4.jpg",
        &md5_bytes(b"zulu"),
        ledger.store.mark().unwrap(),
        "nicky",
        None,
    ));
    ledger
        .store
        .finish_upload(
            s.id,
            &RemoteImage {
                uri: "/api/v2/image/Z4".into(),
                url: None,
            },
        )
        .unwrap();
    refresh(&app, &*ledger).unwrap();
    let before = ledger.view(&app.catalog).unwrap();
    assert_eq!(before.id.collections, 6);
    app.sql("DELETE FROM collection_photos; DELETE FROM collections; INSERT INTO collections VALUES (1,'SmugMug',NULL,'set'),(4,'Private',1,'collection'); INSERT INTO collection_photos VALUES (4,3);");
    let after = ledger.view(&app.catalog).unwrap();
    assert_eq!(after.id.collections, 4);
    assert!(
        !after.remembered.ready,
        "{:?} {:?} {:?}",
        dir,
        after.remembered,
        crate::plan::work(&after)
    );
}

#[test]
fn photos_of_two_galleries_of_one_name_are_not_published() {
    let (_dir, app, ledger) = setup();
    upload(&ledger, "u3", "/api/v2/album/Other", "K3");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,1),(51,3);");
    let done = refresh(&app, &*ledger).unwrap();
    assert!(done.publish.is_empty(), "{done:?}");
}

#[test]
fn nothing_is_added_to_a_gallery_that_was_never_confirmed() {
    let (h, _app) = synced();
    h.ledger
        .begin_creation(TOP, "Trip", false, "New", "nicky", None)
        .unwrap();
    let add = json!({"action": "Add to gallery", "gallery": "Trip", "create-gallery": true});
    let err = h.begin(1, add).unwrap_err();
    assert!(err.message.contains("never confirmed"), "{err:?}");
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn a_gallery_missing_from_the_list_isnt_created_twice() {
    let (h, _app) = synced();
    h.smug.on_albums(|_| Ok(vec![]));
    for (id, created) in [("a", true), ("b", false)] {
        let add = json!({"action": "Add to gallery", "gallery": "New", "create-gallery": true});
        let begun = h.host.request(begin_req(id, h.export_dir.path(), 1, add));
        assert_eq!(begun.is_ok(), created, "{begun:?}");
    }
    assert_eq!(
        h.smug.create_calls.load(Ordering::SeqCst),
        1,
        "{:?}",
        sends(&h)
    );
}

#[test]
fn a_secret_isnt_kept_with_the_last_refresh() {
    let (h, app) = synced();
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    let mut album = album_at("/api/v2/album/Wedding");
    album.url = "https://example.org/super-secret-value-xyz".into();
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album,
            privacy: Privacy::Public,
        },
    );
    let mut done = refresh(&*app, &*h.ledger).unwrap();
    crate::collections::find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    done.save(h.data_dir.path(), &redactor());
    let cached = std::fs::read_to_string(h.data_dir.path().join("last-refresh.json")).unwrap();
    assert!(!cached.contains("super-secret-value-xyz"));
}

#[test]
fn the_api_key_stays_out_of_messages() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    h.smug
        .on_album_images(|_, _| Err(SmugError::Refused("test-api-key".into())));
    let outcome = sync(&h, &[3]);
    assert!(!outcome[0].1.contains("test-api-key"), "{outcome:?}");
}

#[test]
fn a_photo_added_to_needs_republishing_needs_no_refresh_first() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    let outcome = sync(&h, &[1]);
    assert!(!sends(&h).is_empty(), "{outcome:?}");
}

#[test]
fn a_first_refresh_that_failed_starts_over() {
    let (_dir, app, ledger) = setup();
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'),(52,'Needs publishing',50,'set'); INSERT INTO collection_photos VALUES (51,3);");
    assert!(refresh(&app, &*ledger).is_err());
    app.sql("UPDATE collections SET name='Unrelated' WHERE id=52; INSERT INTO collection_photos VALUES (51,4);");
    let done = refresh(&app, &*ledger).unwrap();
    assert!(done.publish.is_empty(), "{done:?}");
}

#[test]
fn a_gallery_that_changed_isnt_linked_before_the_person_sees_it() {
    let (h, app) = synced();
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    let mut alb = album_at("/api/v2/album/Wed");
    alb.name = "Wedding".into();
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album: alb.clone(),
            privacy: Privacy::Unlisted,
        },
    );
    h.smug.set_albums(vec![album_at(TRIP), alb.clone()]);
    let mut done = refresh(&*app, &*h.ledger).unwrap();
    crate::collections::find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    done.save(h.data_dir.path(), &redactor());
    let id = done.unlinked[0].collection;
    h.smug.folders.lock().unwrap().clear();
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album: alb,
            privacy: Privacy::Public,
        },
    );
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    assert!(
        serde_json::to_string(&panel)
            .unwrap()
            .contains("which is unlisted")
    );
    h.host.click(PANEL_ID, &format!("link-{id}")).unwrap();
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
}

#[test]
fn two_galleries_of_one_name_dont_become_three() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    upload(&h.ledger, "u1", TRIP, "K1");
    upload(&h.ledger, "u3", "/api/v2/album/Other", "K3");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,1),(51,3);");
    let done = refresh(&*app, &*h.ledger).unwrap();
    h.smug
        .set_albums(vec![album_at(TRIP), album_at("/api/v2/album/Other")]);
    let outcome = sync(&h, &[1]);
    assert!(sends(&h).is_empty(), "{done:?} {:?} {outcome:?}", sends(&h));
}

#[test]
fn a_refresh_that_failed_lets_nothing_be_sent() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    upload(&h.ledger, "u1", TRIP, "K1");
    h.smug.set_albums(vec![album_at(TRIP)]);
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,3);");
    refresh(&*app, &*h.ledger).unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Never published", 3);
    app.sql("UPDATE collections SET kind='set' WHERE name='Needs publishing'");
    assert!(refresh(&*app, &*h.ledger).is_err());
    put(&app, "Never published", 3);
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(err.message.contains("refresh first"), "{err:?}");
}

#[test]
fn the_same_bytes_dont_go_out_as_an_upload_and_a_replacement() {
    let (h, _app) = synced();
    let md5 = md5_bytes(b"identical");
    let ledger = &h.ledger.store;
    let _pending = went(ledger.begin_upload(
        "u3",
        &album_at(TRIP),
        "3.jpg",
        &md5,
        ledger.mark().unwrap(),
        "nicky",
        None,
    ));
    let result = ledger
        .begin_replacement(
            "u1",
            "/api/v2/image/K1",
            None,
            &md5_bytes(b"old"),
            "1.jpg",
            &md5,
            "nicky",
            None,
        )
        .unwrap();
    assert!(!matches!(result, Claim::Go(_)), "{result:?}");
}

#[test]
fn a_mark_taken_back_right_before_the_export_counts() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Needs republishing", 1);
    let outcome = sync(&h, &[1]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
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

#[test]
fn a_creation_isnt_settled_while_it_is_on_its_way() {
    let (h, _app) = synced();
    let path = h.data_dir.path().to_owned();
    let ledger = h.ledger.clone();
    h.smug.on_create_album(move |_, _| {
        let lock = Arc::new(crate::locks::ProcessLock::default());
        if let Ok(_guard) = lock.acquire_alone(&path) {
            let pending = ledger.unsettled_creations().unwrap();
            ledger.settle_creation(pending[0].id, false).unwrap();
        }
        Err(SmugError::Uncertain("reply lost".into()))
    });
    let opts = json!({"action":"Add to gallery","gallery":"New","create-gallery":true});
    h.begin(1, opts.clone()).unwrap_err();
    h.begin(1, opts).unwrap_err();
    assert_eq!(
        h.smug.create_calls.load(Ordering::SeqCst),
        1,
        "{:?}",
        sends(&h)
    );
}

#[test]
fn only_the_image_that_is_behind_is_replaced() {
    let (h, app) = synced();
    let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    db.execute("INSERT INTO published_copies(image,photo_uuid,album,exported) VALUES ('/api/v2/image/K9','u1',?1,2000000000)",[TRIP]).unwrap();
    app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
    let outcome = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 1, "{:?} {outcome:?}", sends(&h));
}

#[test]
fn a_gallery_the_person_found_isnt_created_again() {
    let (h, app) = synced();
    collection(&app, "collection", "Lisbon", "SmugMug");
    put(&app, "Lisbon", 3);
    h.ledger
        .begin_creation(TOP, "Lisbon", false, "New", "nicky", None)
        .unwrap();
    let id = h.ledger.unsettled_creations().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, &format!("created-{id}")).unwrap();
    let outcome = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {outcome:?}", sends(&h));
}

#[test]
fn an_edited_photo_taken_out_during_the_export_isnt_replaced() {
    let (h, app) = synced();
    app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    take(&app, "Trip", 1);
    h.file(0, "1.jpg", Some("u1")).unwrap();
    h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn nothing_is_added_to_another_members_gallery() {
    let (h, _app) = synced();
    h.ledger.claim_owner("other").unwrap();
    for action in ["Add to gallery", "Update published", "Sync galleries"] {
        let err = h.begin(1, json!({"action": action, "gallery": "Trip"}));
        assert!(err.unwrap_err().message.contains("belong to other"));
    }
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn an_export_without_an_action_is_a_sync() {
    let (h, _app) = synced();
    h.begin(1, json!({})).unwrap();
    h.file(0, "1.jpg", Some("u1")).unwrap();
    h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
}

#[test]
fn a_refresh_follows_an_export_that_sent_only_part_of_a_photo() {
    let (h, app) = synced();
    collection(&app, "collection", "Ann", "SmugMug");
    for name in ["Trip", "Ann"] {
        put(&app, name, 3);
    }
    refresh(&*app, &*h.ledger).unwrap();
    h.smug
        .on_create_album(|_, _| Err(SmugError::Refused("no more galleries".into())));
    let results = sync(&h, &[3]);
    assert_eq!(results[0].0, Sent::Failed, "{results:?}");
    assert_eq!(h.ledger.copies_of("u3").unwrap().len(), 1);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    h.host.finish().unwrap();
}
