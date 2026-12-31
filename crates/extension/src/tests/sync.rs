//! Publishing by collection: what a refresh lists, what a sync sends, gallery creation &
//! linking, marks, mid-export & creation gates, and concurrent revision interleaving.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::*;
use crate::collections::{find_unlinked, refresh};
use std::sync::mpsc;

pub(super) const NEW: &str = "SmugMug/Needs publishing";
pub(super) const NEVER: &str = "SmugMug/Never published";

/// A harness whose app has photos 1 and 2 published in Trip, refreshed once.
pub(super) fn synced() -> (Harness, Arc<FakeApp>) {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    upload(&h.ledger, "u2", TRIP, "K2");
    refresh(&*app, &*h.ledger).unwrap();
    (h, app)
}

/// A harness whose app has photo 1 published in Trip and a pre-existing SmugMug/Trip collection
/// (not yet refreshed).
pub(super) fn start_with_trip() -> (Harness, Arc<FakeApp>) {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    upload(&h.ledger, "u1", TRIP, "K1");
    app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection')");
    (h, app)
}

pub(super) fn put(app: &FakeApp, name: &str, photo: i64) {
    app.sql(&format!(
        "INSERT INTO collection_photos SELECT id, {photo} FROM collections WHERE name = '{name}'"
    ));
}

pub(super) fn take(app: &FakeApp, name: &str, photo: i64) {
    app.sql(&format!(
        "DELETE FROM collection_photos WHERE photo = {photo}
         AND collection = (SELECT id FROM collections WHERE name = '{name}')"
    ));
}

/// A new collection in the SmugMug set, or in the set `parent`.
pub(super) fn collection(app: &FakeApp, kind: &str, name: &str, parent: &str) {
    app.sql(&format!(
        "INSERT INTO collections (name, parent, kind)
         SELECT '{name}', id, '{kind}' FROM collections WHERE name = '{parent}'"
    ));
}

/// Syncs photos by number, as files of their own.
pub(super) fn sync(h: &Harness, photos: &[i64]) -> Vec<(Sent, String)> {
    let count = photos.len() as u32;
    h.begin(count, json!({"action": "Sync galleries"})).unwrap();
    for (index, photo) in photos.iter().enumerate() {
        let (name, uuid) = (format!("{photo}.jpg"), format!("u{photo}"));
        h.file(index as u32, &name, Some(&uuid)).unwrap();
    }
    let ended = h.end(count, false).unwrap();
    let mut results = vec![(Sent::Sent, String::new()); photos.len()];
    for file in ended.files {
        results[file.index as usize] = (file.result, file.message.unwrap_or_default());
    }
    results
}

pub(super) fn sends(h: &Harness) -> Vec<String> {
    let mut sends = h.log.snapshot();
    sends.retain(|e| {
        ["smug.upload", "smug.replace", "smug.create"]
            .iter()
            .any(|s| e.starts_with(s))
    });
    sends
}

#[test]
fn nothing_is_synced_before_a_refresh_has_finished() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NeedsSetup, "{err:?}");
    assert!(err.message.contains("refresh first"), "{err:?}");
    h.host.finish().unwrap();
}

#[test]
fn a_sync_publishes_new_photos_and_replaces_edited_ones() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    app.sql("UPDATE photos SET edited_at = '2030-01-01 00:00:00' WHERE id = 1");
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(
        (&app.tree()[NEW], &app.tree()[EDITED]),
        (&vec![3], &vec![1])
    );

    let results = sync(&h, &[1, 2, 3, 4]);
    let said = |n: usize| (results[n].0, results[n].1.as_str());
    assert_eq!(said(0).0, Sent::Sent);
    assert_eq!(said(1), (Sent::Skipped, "already up to date"));
    assert_eq!(said(2).0, Sent::Sent);
    assert_eq!(said(3), (Sent::Skipped, "not in a SmugMug collection"));
    let mut sent = sends(&h);
    sent.sort();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].starts_with("smug.replace:/api/v2/image/K1"));
    assert!(sent[1].starts_with(&format!("smug.upload:{TRIP}")));
    assert_eq!(h.ledger.copies_of("u3").unwrap()[0].album, TRIP);
    h.host.finish().unwrap();
}

#[test]
fn a_new_collection_becomes_an_unlisted_gallery_in_its_folders_once() {
    let (h, app) = synced();
    collection(&app, "set", "Travel", "SmugMug");
    collection(&app, "collection", "Lisbon", "Travel");
    put(&app, "Lisbon", 3);
    put(&app, "Lisbon", 4);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.create, ["Travel › Lisbon"]);

    let results = sync(&h, &[3, 4]);
    assert!(results.iter().all(|r| r.0 == Sent::Sent), "{results:?}");
    let sent = sends(&h);
    assert_eq!(
        sent[..2],
        [
            "smug.create_folder:/api/v2/node/top:Travel",
            "smug.create_gallery:/api/v2/node/Travel:Lisbon",
        ]
    );
    assert_eq!(sent.len(), 4, "{sent:?}");

    app.sql("UPDATE collections SET name = 'Lisboa' WHERE name = 'Lisbon'");
    put(&app, "Lisboa", 1);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(
        (done.create.len(), done.publish["Travel › Lisboa"].len()),
        (0, 1)
    );
    sync(&h, &[1]);
    assert_eq!(h.smug.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.ledger.copies_of("u1").unwrap().len(), 2);
    h.host.finish().unwrap();
}

#[test]
fn a_gallery_of_the_same_name_is_used_only_once_it_is_linked() {
    let (h, app) = synced();
    let wedding = Album {
        uri: "/api/v2/album/WED".into(),
        name: "Wedding".into(),
        url: "https://nicky.smugmug.com/Wedding".into(),
    };
    h.smug.set_albums(vec![album_at(TRIP), wedding.clone()]);
    h.smug.add_child(
        TOP,
        "Wedding",
        ChildKind::Gallery {
            album: wedding,
            privacy: Privacy::Public,
        },
    );
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let results = sync(&h, &[3]);
    assert_eq!(results[0].0, Sent::Failed);
    assert!(results[0].1.contains("which is public"), "{results:?}");
    assert_eq!(sends(&h), [""; 0]);

    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "refresh").unwrap();
    let recorded = h.host.wait_for(|r| {
        serde_json::to_string(&latest_panel_update(r))
            .unwrap()
            .contains("Link to this gallery")
    });
    let panel = latest_panel_update(&recorded).unwrap();
    validate_controls(&panel).unwrap();
    let button = panel
        .iter()
        .filter_map(|c| c.id.as_deref())
        .find(|id| id.starts_with("link-"))
        .unwrap();
    h.host.click(PANEL_ID, button).unwrap();
    while h.ledger.view(&app.catalog).unwrap().remembered.links.len() != 2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
    assert_eq!(
        h.ledger.copies_of("u3").unwrap()[0].album,
        "/api/v2/album/WED"
    );
    h.host.finish().unwrap();
}

#[test]
fn gallery_whose_privacy_changed_is_not_linked_unseen() {
    for (case, initial_privacy, expected_initial_text) in [
        ("unlisted_to_public", Privacy::Unlisted, "which is unlisted"),
        ("private_to_public", Privacy::Private, "which is private"),
    ] {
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
                privacy: initial_privacy,
            },
        );
        h.smug.set_albums(vec![album_at(TRIP), alb.clone()]);
        let mut done = refresh(&*app, &*h.ledger).unwrap();
        find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
        let id = done.unlinked[0].collection;
        done.save(h.data_dir.path(), &redactor());

        // Privacy changes to Public on SmugMug before the user clicks Link.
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
                .contains(expected_initial_text),
            "case {case}"
        );
        let updated = h.click_and_wait(&format!("link-{id}"));
        assert!(texts(&updated).contains("which is public"), "case {case}");
        assert!(
            !h.ledger
                .view(&app.catalog)
                .unwrap()
                .remembered
                .links
                .contains_key(&id),
            "case {case}"
        );
        let outcome = sync(&h, &[3]);
        assert!(
            sends(&h).is_empty(),
            "case {case}: {:?} {outcome:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn an_unconfirmed_gallery_is_not_created_again_by_a_later_export() {
    let (h, app) = synced();
    collection(&app, "collection", "Lisbon", "SmugMug");
    put(&app, "Lisbon", 3);
    put(&app, "Lisbon", 4);
    refresh(&*app, &*h.ledger).unwrap();
    h.smug
        .on_create_album(|_, _| Err(SmugError::Uncertain("reply lost".into())));
    for _ in 0..2 {
        for (result, why) in sync(&h, &[3, 4]) {
            assert_eq!(result, Sent::Failed);
            assert!(why.contains("Lisbon"), "{why}");
        }
    }
    assert_eq!(h.smug.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);

    let pending = h.ledger.unsettled_creations().unwrap();
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    assert!(has_section(&panel, "Unconfirmed galleries"));
    let updated = h.click_and_wait(&format!("not-created-{}", pending[0].id));
    assert!(!has_section(&updated, "Unconfirmed galleries"));
    *h.smug.create_album_fn.lock().unwrap() = None;
    assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
    h.host.finish().unwrap();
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
fn two_galleries_of_one_name_stay_unlinked_and_unpublished() {
    for case in ["preexisting_collection", "fresh_catalog"] {
        let h = Harness::new();
        let app = Arc::new(FakeApp::new(h.data_dir.path()));
        serve(&app, h.data_dir.path());
        let other = "/api/v2/album/Other";
        h.smug.set_albums(vec![album_at(TRIP), album_at(other)]);
        upload(&h.ledger, "u1", TRIP, "K1");
        if case == "preexisting_collection" {
            upload(&h.ledger, "u3", other, "K3");
            app.sql("INSERT INTO collections VALUES (50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'); INSERT INTO collection_photos VALUES (51,1),(51,3);");
            let done = refresh(&*app, &*h.ledger).unwrap();
            assert!(done.publish.is_empty(), "case {case}: {done:?}");
            let outcome = sync(&h, &[1]);
            assert!(
                sends(&h).is_empty(),
                "case {case}: {:?} {outcome:?}",
                sends(&h)
            );
        } else {
            upload(&h.ledger, "u2", other, "K2");
            let done = refresh(&*app, &*h.ledger).unwrap();
            put(&app, "Trip", 3);
            let outcome = sync(&h, &[3]);
            assert!(
                sends(&h).is_empty(),
                "case {case}: {done:?} {:?} {outcome:?}",
                sends(&h)
            );
        }
        h.host.finish().unwrap();
    }
}

#[test]
fn empty_collection_is_not_linked_by_name() {
    for case in ["initial_refresh", "recreated_after_delete"] {
        let (h, app) = match case {
            "initial_refresh" => start_with_trip(),
            "recreated_after_delete" => {
                let (h, app) = synced();
                app.sql("DELETE FROM collection_photos; DELETE FROM collections WHERE name='Trip'; INSERT INTO collections VALUES (100,'Trip',1,'collection');");
                (h, app)
            }
            _ => unreachable!(),
        };
        let done = refresh(&*app, &*h.ledger).unwrap();
        put(&app, "Trip", 3);
        let outcome = sync(&h, &[3]);
        assert!(
            sends(&h).is_empty(),
            "case {case}: {:?} {done:?} {outcome:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn unlinked_recreated_collection_gets_no_replacements() {
    for with_public_gallery in [false, true] {
        let (h, app) = synced();
        app.sql("DELETE FROM collection_photos; DELETE FROM collections WHERE name='Trip'; INSERT INTO collections VALUES (100,'Trip',1,'collection'); UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
        if with_public_gallery {
            h.smug.add_child(
                TOP,
                "Trip",
                ChildKind::Gallery {
                    album: album_at(TRIP),
                    privacy: Privacy::Public,
                },
            );
        }
        let mut done = refresh(&*app, &*h.ledger).unwrap();
        if with_public_gallery {
            find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
            assert_eq!(done.unlinked.len(), 1);
        }
        let result = sync(&h, &[1]);
        assert!(
            sends(&h).is_empty() && result[0].0 == Sent::Failed,
            "with_public={with_public_gallery}: {:?} {result:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn a_marked_photo_is_replaced_once_though_it_wasnt_edited() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 2);
    for _ in 0..2 {
        assert_eq!(refresh(&*app, &*h.ledger).unwrap().edited.len(), 1);
        assert_eq!(app.tree()[EDITED], [2]);
    }
    assert_eq!(sync(&h, &[2])[0].0, Sent::Sent);
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(refresh(&*app, &*h.ledger).unwrap().edited.len(), 0);
    assert_eq!(app.tree()[EDITED], [0; 0]);

    put(&app, "Needs republishing", 2);
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Needs republishing", 2);
    assert_eq!(refresh(&*app, &*h.ledger).unwrap().edited.len(), 0);
    h.host.finish().unwrap();
}

#[test]
fn a_photo_added_to_needs_republishing_needs_no_refresh_first() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    let outcome = sync(&h, &[1]);
    assert!(!sends(&h).is_empty(), "{outcome:?}");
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
fn re_adding_to_needs_republishing_marks_again() {
    for case in ["manual_mark_without_refresh", "edited_photo_after_refresh"] {
        let (h, app) = synced();
        if case == "edited_photo_after_refresh" {
            app.sql("UPDATE photos SET edited_at='2020-01-01 00:00:00' WHERE id=1;");
            h.ledger
                .store
                .note_exported("u1", "/api/v2/image/K1", 1)
                .unwrap();
            refresh(&*app, &*h.ledger).unwrap();
            assert_eq!(app.tree()[EDITED], vec![1], "case {case}");
        } else {
            put(&app, "Needs republishing", 1);
        }
        let first = sync(&h, &[1]);
        assert_eq!(first[0].0, Sent::Sent, "case {case}: {first:?}");
        h.host.wait_for(|r| count_panel_updates(r) >= 1);
        assert_eq!(app.tree()[EDITED], Vec::<i64>::new(), "case {case}");
        if case == "edited_photo_after_refresh" {
            refresh(&*app, &*h.ledger).unwrap();
        }
        // Undo or manual re-add puts 1 back in Needs republishing.
        put(&app, "Needs republishing", 1);
        let second = sync(&h, &[1]);
        assert_eq!(second[0].0, Sent::Sent, "case {case}: {second:?}");
        assert_eq!(sends(&h).len(), 2, "case {case}: {:?}", sends(&h));
        h.host.finish().unwrap();
    }
}

#[test]
fn only_the_copies_that_are_behind_are_replaced() {
    for case in ["across_galleries", "same_gallery"] {
        let (h, app) = synced();
        match case {
            "across_galleries" => {
                let best = Album {
                    name: "Best".into(),
                    ..album_at("/api/v2/album/Best")
                };
                let mark = h.ledger.store.mark().unwrap();
                let sent = went(
                    h.ledger
                        .store
                        .begin_upload("u1", &best, "1.jpg", "k9", mark, "nicky", None),
                );
                h.ledger
                    .store
                    .finish_upload(
                        sent.id,
                        &RemoteImage {
                            uri: "/api/v2/image/K9".into(),
                            url: None,
                        },
                    )
                    .unwrap();
                app.sql("UPDATE photos SET edited_at = '2026-12-31 02:00:01' WHERE id = 1");
                h.ledger
                    .store
                    .note_exported("u1", "/api/v2/image/K1", 1_798_682_400 + 5)
                    .unwrap();
                refresh(&*app, &*h.ledger).unwrap();
                assert_eq!(sync(&h, &[1])[0].0, Sent::Sent, "case {case}");
                let sent = sends(&h);
                assert_eq!(sent.len(), 1, "case {case}: {sent:?}");
                assert!(sent[0].contains("K9"), "case {case}: {sent:?}");
            }
            "same_gallery" => {
                let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite"))
                    .unwrap();
                db.execute(
                    "INSERT INTO published_copies(image,photo_uuid,album,exported) VALUES ('/api/v2/image/K9','u1',?1,2000000000)",
                    [TRIP],
                )
                .unwrap();
                app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
                let outcome = sync(&h, &[1]);
                assert_eq!(
                    sends(&h).len(),
                    1,
                    "case {case}: {:?} {outcome:?}",
                    sends(&h)
                );
            }
            _ => unreachable!(),
        }
        h.host.finish().unwrap();
    }
}

#[test]
fn both_copies_of_a_photo_in_a_gallery_are_replaced() {
    let (h, app) = synced();
    let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    db.execute(
        "INSERT INTO published_copies(image,photo_uuid,album,exported) VALUES ('/api/v2/image/K9','u1',?1,2000000000)",
        [TRIP],
    )
    .unwrap();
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
        .note_exported("u1", "/api/v2/image/K9", 2_000_000_000)
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[EDITED], Vec::<i64>::new());
    app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
    put(&app, "Needs republishing", 1);
    let result = sync(&h, &[1]);
    assert_eq!(sends(&h).len(), 2, "{:?} {result:?}", sends(&h));
}

#[test]
fn a_photo_the_gallery_seems_to_have_already_is_not_sent() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    h.smug.on_album_images(|_, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/OLD".into(),
                url: None,
            },
            md5: md5_bytes(b"from Lightroom"),
            processing: false,
            name: "3.JPG".into(),
        }])
    });
    let results = sync(&h, &[3]);
    assert_eq!(results[0].0, Sent::Failed);
    assert!(results[0].1.contains("already has a 3.JPG"), "{results:?}");
    assert_eq!(sends(&h), [""; 0]);
    h.host.finish().unwrap();
}

#[test]
fn each_gallery_is_compared_with_its_own_images() {
    let (h, app) = synced();
    for name in ["Ann", "Bob"] {
        collection(&app, "collection", name, "SmugMug");
        put(&app, name, 3);
        put(&app, name, 4);
    }
    refresh(&*app, &*h.ledger).unwrap();
    let smug = h.smug.clone();
    h.smug.on_album_images(move |album, _| {
        let there = FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/OLD".into(),
                url: None,
            },
            md5: md5_bytes(b"4.jpg"),
            processing: false,
            name: "other.jpg".into(),
        };
        let bob = smug
            .albums
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.uri == album && a.name == "Bob");
        Ok(if bob { vec![there] } else { Vec::new() })
    });
    let results = sync(&h, &[3, 4]);
    assert_eq!(results[0].0, Sent::Sent, "{results:?}");
    assert_eq!(results[1].0, Sent::Failed, "{results:?}");
    assert!(results[1].1.starts_with("updated 1 of 2 galleries"));
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 3);
    h.host.finish().unwrap();
}

#[test]
fn photo_taken_out_mid_export_is_not_sent() {
    for case in [
        "upload_after_begin",
        "replace_after_begin",
        "upload_during_album_images",
        "replace_during_held",
    ] {
        let (h, app) = synced();
        let (photo_id, expect_failed) = match case {
            "upload_after_begin" => {
                put(&app, "Trip", 3);
                refresh(&*app, &*h.ledger).unwrap();
                h.begin(1, json!({"action": "Sync galleries"})).unwrap();
                take(&app, "Trip", 3);
                (3, true)
            }
            "replace_after_begin" => {
                app.sql("UPDATE photos SET edited_at='2027-01-01 00:00:00' WHERE id=1");
                h.begin(1, json!({"action": "Sync galleries"})).unwrap();
                take(&app, "Trip", 1);
                (1, false)
            }
            "upload_during_album_images" => {
                put(&app, "Trip", 3);
                let app_cb = app.clone();
                h.smug.on_album_images(move |_, _| {
                    take(&app_cb, "Trip", 3);
                    Ok(vec![])
                });
                h.begin(1, json!({"action": "Sync galleries"})).unwrap();
                (3, false)
            }
            "replace_during_held" => {
                app.sql("UPDATE photos SET edited_at = '2030-01-01 00:00:00' WHERE id = 1");
                refresh(&*app, &*h.ledger).unwrap();
                let app_cb = app.clone();
                h.smug.on_held(move |_, _| {
                    take(&app_cb, "Trip", 1);
                    Ok(Held {
                        md5: md5_bytes(b"original-on-smugmug"),
                        processing: false,
                    })
                });
                h.begin(1, json!({"action": "Sync galleries"})).unwrap();
                (1, true)
            }
            _ => unreachable!(),
        };
        h.file(0, &format!("{photo_id}.jpg"), Some(&format!("u{photo_id}")))
            .unwrap();
        let ended = h.end(1, false).unwrap();
        if expect_failed {
            assert_eq!(
                ended.files[0].result,
                Sent::Failed,
                "case {case}: {ended:?}"
            );
        }
        assert!(
            sends(&h).is_empty(),
            "case {case}: {:?} {ended:?}",
            sends(&h)
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn a_photo_taken_back_during_the_lookup_creates_nothing() {
    let (h, app) = synced();
    collection(&app, "set", "Travel", "SmugMug");
    collection(&app, "collection", "New", "Travel");
    put(&app, "New", 3);
    let hold = h.smug.folders.lock().unwrap();
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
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
fn a_collection_moved_away_during_the_export_gets_no_gallery() {
    let (h, app) = synced();
    collection(&app, "collection", "New", "SmugMug");
    put(&app, "New", 3);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
    app.sql("UPDATE collections SET parent=NULL, name='Private' WHERE name='New'");
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
fn gate_stops_multi_folder_chain_when_photo_is_taken_out_mid_chain() {
    let (h, app) = synced();
    collection(&app, "set", "Travel", "SmugMug");
    collection(&app, "set", "Europe", "Travel");
    collection(&app, "collection", "Lisbon", "Europe");
    put(&app, "Lisbon", 3);
    refresh(&*app, &*h.ledger).unwrap();

    let smug = h.smug.clone();
    let app_cb = app.clone();
    h.smug.on_create_folder(move |parent, name, _| {
        let node = smug.add_child(parent, name, ChildKind::Folder);
        if name == "Travel" {
            take(&app_cb, "Lisbon", 3);
        }
        Ok(node)
    });

    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Failed, "{result:?}");
    assert_eq!(
        sends(&h),
        vec!["smug.create_folder:/api/v2/node/top:Travel"],
        "{:?}",
        sends(&h)
    );
    assert_eq!(
        h.ledger.view(&app.catalog).unwrap().remembered.links.len(),
        1
    );
}

#[test]
fn a_refresh_that_failed_lets_nothing_be_sent() {
    let (h, app) = start_with_trip();
    app.sql("INSERT INTO collection_photos VALUES (51,3);");
    refresh(&*app, &*h.ledger).unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Never published", 3);
    app.sql("UPDATE collections SET kind='set' WHERE name='Needs publishing'");
    assert!(refresh(&*app, &*h.ledger).is_err());
    put(&app, "Never published", 3);
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(
        err.message
            .contains("Needs publishing is no longer a collection"),
        "{err:?}"
    );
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
fn clicking_refresh_during_an_auto_refresh_notifies_with_the_later_change() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    collection(&app, "collection", "Meadow", "SmugMug");
    put(&app, "Meadow", 4);
    refresh(&*app, &*h.ledger).unwrap();
    h.host.open_panel(PANEL_ID).unwrap();

    // Hold `folders` so the post-export automatic refresh pauses in `find_unlinked`
    // after it has already read the catalog and updated collections.
    let hold = h.smug.folders.lock().unwrap();
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Sent);
    let start = Instant::now();
    while app.tree()[NEW] != vec![4] || !h.ledger.view(&app.catalog).unwrap().remembered.ready {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::yield_now();
    }

    // While the automatic refresh is still running, edit photo 1 and click Refresh.
    app.sql("UPDATE photos SET edited_at = '2027-01-01 00:00:00' WHERE id = 1");
    h.host.click(PANEL_ID, "refresh").unwrap();
    drop(hold);

    let done = h.host.wait_for(|r| {
        latest_panel_update(r)
            .and_then(|c| find_control(&c, "refresh").map(|b| !b.disabled))
            .unwrap_or(false)
    });
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut recorded = done;
    let notify_texts = |r: &[Recorded]| -> Vec<String> {
        r.iter()
            .filter_map(|e| match e {
                Recorded::Request { method, params, .. } if method == "notify" => {
                    Some(params.to_string())
                }
                _ => None,
            })
            .collect()
    };
    while notify_texts(&recorded).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        recorded = h.host.recorded();
    }
    let notes = notify_texts(&recorded);
    assert_eq!(notes.len(), 1, "expected one notify, got {notes:?}");
    assert!(
        notes[0].contains("1 photo to publish") && notes[0].contains("1 photo to republish"),
        "notification did not reflect the refresh from the click: {}",
        notes[0]
    );
    assert_eq!(app.tree()[EDITED], vec![1]);
    h.host.finish().unwrap();
}

#[test]
fn revision_interleaving_refuses_stale_observe_and_retries_without_clobbering() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], vec![3]);

    let before = h.ledger.view(&app.catalog).unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let armed = AtomicBool::new(true);
    let entered = Mutex::new(Some(entered_tx));
    let release = Mutex::new(release_rx);
    h.ledger.on_before_observe(move || {
        if armed.swap(false, Ordering::SeqCst) {
            if let Some(tx) = entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release.lock().unwrap().recv();
        }
    });

    let app_t = app.clone();
    let led_t = h.ledger.clone();
    let handle = std::thread::spawn(move || refresh(&*app_t, &*led_t));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Commit a concurrent decision at revision R -> R+1 without touching the catalog file.
    let concurrent = Observed {
        hold: BTreeSet::from([3]),
        list_known: before.remembered.list_known.clone(),
        ..Default::default()
    };
    h.ledger
        .store
        .observe(&before.id, before.remembered.revision, None, &concurrent)
        .unwrap();

    release_tx.send(()).unwrap();
    let done = handle.join().unwrap().unwrap();
    assert_eq!(h.ledger.stale_observe_hits.load(Ordering::SeqCst), 1);
    assert_eq!((done.aside, done.publish.len()), (1, 0), "{done:?}");
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn a_claim_that_waited_is_checked_again() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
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
        assert!(
            sends(&h).is_empty(),
            "replace={replace}: {:?} {result:?}",
            sends(&h)
        );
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
fn an_export_that_read_too_early_leaves_the_history_alone() {
    let (h, app) = start_with_trip();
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
