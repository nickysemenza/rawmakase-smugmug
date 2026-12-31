//! More ways a sync could send something nobody asked for, or lose track of what
//! it did, found by a second review.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, sync, synced, take};
use super::*;
use crate::collections::refresh;
use crate::redact::Redactor;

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
fn an_empty_collection_isnt_linked_by_its_name_at_first() {
    let (h, app) = start();
    let done = refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

#[test]
fn a_held_photo_doesnt_go_to_another_gallery_until_released() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    let first = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(first.aside, 1);
    collection(&app, "collection", "Friends", "SmugMug");
    put(&app, "Friends", 3);
    let two = refresh(&*app, &*h.ledger).unwrap();
    let tree = app.tree();
    let held_result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {two:?} {tree:?} {held_result:?}",
        sends(&h),
    );
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    let uploaded = sends(&h);
    assert!(
        uploaded.iter().any(|s| s.contains(TRIP))
            && uploaded
                .iter()
                .any(|s| s.contains("smug.create_gallery") && s.contains("Friends"))
            && uploaded
                .iter()
                .filter(|s| s.starts_with("smug.upload:"))
                .count()
                == 2,
        "{uploaded:?} {two:?} {tree:?} {result:?}",
    );
}

#[test]
fn a_gallery_without_a_link_gets_no_replacements() {
    let (h, app) = synced();
    app.sql("DELETE FROM collection_photos; DELETE FROM collections WHERE name='Trip'; INSERT INTO collections VALUES (100,'Trip',1,'collection'); UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
    h.smug.add_child(
        TOP,
        "Trip",
        ChildKind::Gallery {
            album: album_at(TRIP),
            privacy: Privacy::Public,
        },
    );
    let mut done = refresh(&*app, &*h.ledger).unwrap();
    crate::collections::find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    assert_eq!(done.unlinked.len(), 1);
    let result = sync(&h, &[1]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

#[test]
fn a_photo_can_be_marked_again_right_after_it_was_sent() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    sync(&h, &[1]);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(app.tree()[EDITED].len(), 0);
    put(&app, "Needs republishing", 1);
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 2, "{:?} {result:?}", sends(&h));
}

#[test]
fn a_collection_moved_away_during_the_export_gets_no_gallery() {
    let (h, app) = synced();
    collection(&app, "collection", "New", "SmugMug");
    put(&app, "New", 3);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    app.sql("UPDATE collections SET parent=NULL, name='Private' WHERE name='New'");
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
fn the_never_published_list_is_there_from_the_start() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    let one = refresh(&*app, &*h.ledger).unwrap();
    assert!(app.tree().contains_key(NEVER), "{one:?} {:?}", app.tree());
}

#[test]
fn an_export_that_never_started_claims_no_account() {
    let h = Harness::new();
    assert!(h.begin(1, json!({"action":"Sync galleries"})).is_err());
    assert_eq!(h.ledger.claim_owner("intended").unwrap(), "intended");
}

#[test]
fn two_galleries_of_one_name_get_no_collection() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    let other = "/api/v2/album/Other";
    h.smug.set_albums(vec![album_at(TRIP), album_at(other)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    upload(&h.ledger, "u2", other, "K2");
    let done = refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {done:?} {result:?}", sends(&h));
}

#[test]
fn a_photo_set_aside_by_a_new_start_isnt_sent() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high','900')");
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    app.sql("UPDATE meta SET value='500'");
    let now = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(now.ignored, 1);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {now:?} {result:?}", sends(&h));
}

#[test]
fn never_published_counts_until_right_before_the_send() {
    let (h, app) = start();
    put(&app, "Trip", 4);
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Trip", 3);
    h.begin(1, json!({"action":"Sync galleries"})).unwrap();
    put(&app, "Never published", 3);
    let now = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(now.aside, 2);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {now:?} {result:?}", sends(&h));
}

#[test]
fn bytes_just_uploaded_arent_put_in_another_photos_place() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    app.sql("UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
    h.begin(2, json!({"action":"Sync galleries"})).unwrap();
    let f = h.write_export("3.jpg");
    h.host.request(file_req("1", 0, &f, Some("u3"))).unwrap();
    let start = Instant::now();
    while h.ledger.copies_of("u3").unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::yield_now();
    }
    let f = h.write_export("1.jpg");
    std::fs::write(&f, b"3.jpg").unwrap();
    h.host.request(file_req("1", 1, &f, Some("u1"))).unwrap();
    let result = h.end(2, false).unwrap();
    assert_eq!(sends(&h).len(), 1, "{:?} {result:?}", sends(&h));
}

#[test]
fn a_collection_renamed_while_its_gallery_is_made_isnt_linked() {
    let (h, app) = synced();
    collection(&app, "collection", "New", "SmugMug");
    put(&app, "New", 3);
    let moved = app.clone();
    h.smug.on_create_album(move |_, _| {
        moved.sql("UPDATE collections SET name='Secret' WHERE name='New'");
        Ok(album_at("/api/v2/album/New"))
    });
    let result = sync(&h, &[3]);
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    assert!(
        h.smug.upload_calls.load(Ordering::SeqCst) == 0
            && !links.values().any(|album| album == "/api/v2/album/New"),
        "{:?} {result:?} {links:?}",
        sends(&h)
    );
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
    let tree = app.tree();
    let result = sync(&h, &[3]);
    assert!(
        sends(&h).is_empty(),
        "{:?} {now:?} {tree:?} {result:?}",
        sends(&h)
    );
}

#[test]
fn a_secret_in_an_address_isnt_kept() {
    let h = Harness::new();
    let mut a = album_at(TRIP);
    a.url = "https://example.org/Trip?token=super-secret-value-xyz".into();
    h.smug.set_albums(vec![a]);
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("lost".into())));
    h.begin(1, json!({"action":"Add to gallery","gallery":"Trip"}))
        .unwrap();
    h.file(0, "3.jpg", Some("u3")).unwrap();
    h.end(1, false).unwrap();
    let other = Harness::from_parts(
        json!({"api-key":"newKey","api-secret":"newSecret"}),
        h.log.clone(),
        h.smug.clone(),
        h.ledger.clone(),
        h.sign_in.clone(),
    );
    let panel = other.host.open_panel(PANEL_ID).unwrap();
    let mut texts = vec![];
    collect_texts(&panel, &mut texts);
    assert!(
        !texts.join("\n").contains("super-secret-value-xyz"),
        "{texts:?}"
    );
}

#[test]
fn another_member_cant_settle_a_send() {
    let h = Harness::new();
    h.ledger.claim_owner("other").unwrap();
    let pending = h
        .ledger
        .pending_upload("u3", TRIP, "3.jpg", &md5_bytes(b"3.jpg"));
    h.host.open_panel(PANEL_ID).unwrap();
    h.host
        .click(PANEL_ID, &format!("look-send-{}", pending.id))
        .unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    h.host
        .click(PANEL_ID, &format!("abandon-send-{}", pending.id))
        .unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 2);
    assert_eq!(
        h.ledger.unsettled().unwrap().len(),
        1,
        "{:?}",
        h.log.snapshot()
    );
}

#[test]
fn the_same_bytes_arent_sent_twice_while_the_listing_is_behind() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Trip", 4);
    for (i, id) in [3, 4].into_iter().enumerate() {
        h.begin(1, json!({"action":"Sync galleries"})).unwrap();
        let f = h.write_export(&format!("{id}.jpg"));
        std::fs::write(&f, b"identical").unwrap();
        h.host
            .request(file_req("1", 0, &f, Some(&format!("u{id}"))))
            .unwrap();
        h.end(1, false).unwrap();
        h.host.wait_for(|r| count_panel_updates(r) > i);
    }
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
}

#[test]
fn a_gallery_is_found_by_its_name_without_spaces() {
    let (h, _app) = synced();
    let mut album = album_at(TRIP);
    album.name = " Trip ".into();
    h.smug.set_albums(vec![album]);
    h.begin(
        1,
        json!({"action":"Add to gallery","gallery":"Trip","create-gallery":true}),
    )
    .unwrap();
    assert_eq!(
        h.smug.create_calls.load(Ordering::SeqCst),
        0,
        "{:?}",
        sends(&h)
    );
}

#[test]
fn many_galleries_to_link_fit_in_the_panel() {
    let h = Harness::new();
    let mut done = crate::collections::Refreshed::default();
    for n in 1..=500 {
        done.unlinked.push(crate::collections::Unlinked {
            catalog: "Test.rawmakase".into(),
            collection: n,
            path: vec![format!("Gallery{n}")],
            album: format!("/api/v2/album/A{n}"),
            url: format!("https://example.org/{n}"),
            privacy: "public".into(),
        });
    }
    done.save(h.data_dir.path(), &Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
}

#[test]
fn a_gallery_made_public_isnt_linked_unseen() {
    let (h, app) = synced();
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    let mut album = album_at("/api/v2/album/Wed");
    album.name = "Wedding".into();
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album: album.clone(),
            privacy: Privacy::Private,
        },
    );
    let mut done = refresh(&*app, &*h.ledger).unwrap();
    crate::collections::find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    let id = done.unlinked[0].collection;
    done.save(h.data_dir.path(), &Redactor::default());
    h.smug.folders.lock().unwrap().clear();
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album,
            privacy: Privacy::Public,
        },
    );
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, &format!("link-{id}")).unwrap();
    let r = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&r).unwrap();
    let mut texts = vec![];
    collect_texts(&updated, &mut texts);
    assert!(texts.join(" ").contains("which is public"));
    assert!(
        !h.ledger
            .view(&app.catalog)
            .unwrap()
            .remembered
            .links
            .contains_key(&id)
    );
}

#[test]
fn a_send_during_a_refresh_brings_another() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    collection(&app, "collection", "Ann", "SmugMug");
    put(&app, "Ann", 4);
    let hold = h.smug.folders.lock().unwrap();
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "refresh").unwrap();
    let start = Instant::now();
    while app.tree()[NEW] != vec![3, 4] || !h.ledger.view(&app.catalog).unwrap().remembered.ready {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::yield_now();
    }
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Sent);
    drop(hold);
    h.host.wait_for(|r| count_panel_updates(r) >= 2);
    h.host.finish().unwrap();
    assert_eq!(
        app.tree()[NEW],
        vec![4],
        "{:?} {result:?}",
        h.log.snapshot()
    );
}

#[test]
fn an_older_export_doesnt_replace_a_newer_one() {
    let (h, app) = synced();
    app.sql("UPDATE photos SET edited_at='2020-01-01 00:00:00' WHERE id=1;");
    h.ledger
        .store
        .note_exported("u1", "/api/v2/image/K1", 1)
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    let last = Arc::new(Mutex::new(b"old".to_vec()));
    let held = last.clone();
    h.smug.on_held(move |_, _| {
        Ok(Held {
            md5: md5_bytes(&held.lock().unwrap()),
            processing: false,
        })
    });
    let dest = last.clone();
    h.smug.on_replace(move |img, file, _| {
        *dest.lock().unwrap() = std::fs::read(file).unwrap();
        Ok(RemoteImage {
            uri: img.into(),
            url: None,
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
        if d == "newer" {
            h.host.wait_for(|r| count_panel_updates(r) >= 1);
            assert_eq!(app.tree()[EDITED], vec![] as Vec<i64>);
        }
    }
    assert_eq!(*last.lock().unwrap(), b"newer.jpg", "{:?}", sends(&h));
}

#[test]
fn another_member_cant_settle_a_creation() {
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

#[test]
fn an_update_keeps_the_collections_an_earlier_build_went_by() {
    let (h, app) = start();
    app.sql("INSERT INTO collection_photos VALUES (51, 3)");
    let record = h.ledger._dir.path().join("published.sqlite");
    let record = rusqlite::Connection::open(record).unwrap();
    record.execute("INSERT INTO legacy VALUES (1)", []).unwrap();
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.ignored, done.blocked.len()), (1, 0), "{done:?}");
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    assert_eq!(links[&51], TRIP);
    // What was there before stays out, and only what is added goes.
    put(&app, "Trip", 4);
    let results = sync(&h, &[3, 4]);
    assert_eq!((results[0].0, results[1].0), (Sent::Skipped, Sent::Sent));
}
