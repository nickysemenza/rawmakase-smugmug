//! Publishing by collection: what a refresh lists, and what a sync then sends.
use super::collections::{EDITED, FakeApp, TRIP, serve, setup, upload};
use super::*;
use crate::collections::refresh;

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

/// The id of a collection by its name.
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
fn photos_that_were_never_published_stay_out_until_the_person_says_so() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
             (51, 'Trip', 50, 'collection'), (52, 'Old', 50, 'collection');
         INSERT INTO collection_photos VALUES (51, 1), (51, 3), (52, 4);",
    );
    let first = refresh(&app, &*ledger).unwrap();
    // Trip has a gallery that lacks 3. Old has none, so 4 is set aside.
    assert_eq!((first.ignored, first.aside, first.publish.len()), (1, 1, 0));
    assert_eq!(app.tree()[NEVER], [4]);

    // Taking one out may be Undo, so only adding it to the other list counts.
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

    // And back.
    put(&app, "Never published", 3);
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!((done.aside, done.publish.len()), (2, 0));
    assert_eq!(
        (&app.tree()[NEW], &app.tree()[NEVER]),
        (&vec![], &vec![3, 4])
    );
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

    // It is linked now, whatever either side is called later.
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
    let what = ChildKind::Gallery {
        album: wedding,
        privacy: Privacy::Public,
    };
    h.smug.add_child(TOP, "Wedding", what);
    collection(&app, "collection", "Wedding", "SmugMug");
    put(&app, "Wedding", 3);
    refresh(&*app, &*h.ledger).unwrap();
    let results = sync(&h, &[3]);
    assert_eq!(results[0].0, Sent::Failed);
    assert!(results[0].1.contains("which is public"), "{results:?}");
    assert_eq!(sends(&h), [""; 0]);

    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "refresh").unwrap();
    let links = |r: &[Recorded]| {
        let shown = serde_json::to_string(&latest_panel_update(r)).unwrap();
        shown.contains("Link to this gallery")
    };
    let recorded = h.host.wait_for(links);
    let panel = latest_panel_update(&recorded).unwrap();
    validate_controls(&panel).unwrap();
    let button = panel.iter().filter_map(|c| c.id.as_deref());
    let button = button.into_iter().find(|id| id.starts_with("link-"));
    h.host.click(PANEL_ID, button.unwrap()).unwrap();
    let linked = || h.ledger.view(&app.catalog).unwrap().remembered.links.len() == 2;
    while !linked() {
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
    let button = format!("not-created-{}", pending[0].id);
    let before = count_panel_updates(&h.host.recorded());
    h.host.click(PANEL_ID, &button).unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) > before);
    let panel = latest_panel_update(&recorded).unwrap();
    assert!(!has_section(&panel, "Unconfirmed galleries"));
    *h.smug.create_album_fn.lock().unwrap() = None;
    assert_eq!(sync(&h, &[3])[0].0, Sent::Sent);
    h.host.finish().unwrap();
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

    // Taken back before it was sent.
    put(&app, "Needs republishing", 2);
    refresh(&*app, &*h.ledger).unwrap();
    take(&app, "Needs republishing", 2);
    assert_eq!(refresh(&*app, &*h.ledger).unwrap().edited.len(), 0);
    h.host.finish().unwrap();
}

#[test]
fn only_the_copies_that_are_behind_are_replaced() {
    let (h, app) = synced();
    let best = Album {
        name: "Best".into(),
        ..album_at("/api/v2/album/Best")
    };
    let mark = h.ledger.store.mark().unwrap();
    let sent = h
        .ledger
        .store
        .begin_upload("u1", &best, "1.jpg", "k9", mark, "nicky", None);
    let image = RemoteImage {
        uri: "/api/v2/image/K9".into(),
        url: None,
    };
    let store = &h.ledger.store;
    store.finish_upload(went(sent).id, &image).unwrap();
    app.sql("UPDATE photos SET edited_at = '2026-12-31 02:00:01' WHERE id = 1");
    let at = 1_798_682_400 + 5;
    h.ledger
        .store
        .note_exported("u1", "/api/v2/image/K1", at)
        .unwrap();
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(sync(&h, &[1])[0].0, Sent::Sent);
    let sent = sends(&h);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("K9"), "{sent:?}");
    h.host.finish().unwrap();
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
    // The second gallery holds the very file of photo 4.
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
        let albums = smug.albums.lock().unwrap();
        let bob = albums.iter().any(|a| a.uri == album && a.name == "Bob");
        Ok(match bob {
            true => vec![there],
            false => Vec::new(),
        })
    });
    let results = sync(&h, &[3, 4]);
    assert_eq!(results[0].0, Sent::Sent, "{results:?}");
    assert_eq!(results[1].0, Sent::Failed, "{results:?}");
    assert!(results[1].1.starts_with("updated 1 of 2 galleries"));
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 3);
    h.host.finish().unwrap();
}

#[test]
fn a_photo_taken_out_after_the_export_began_is_not_published() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    h.begin(1, json!({"action": "Sync galleries"})).unwrap();
    take(&app, "Trip", 3);
    h.file(0, "3.jpg", Some("u3")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(sends(&h), [""; 0]);
    h.host.finish().unwrap();
}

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
fn another_members_galleries_are_not_synced() {
    let (h, _app) = synced();
    h.ledger.claim_owner("someone-else").unwrap();
    let err = h.begin(1, json!({"action": "Sync galleries"})).unwrap_err();
    assert!(err.message.contains("someone-else"), "{err:?}");
    h.host.finish().unwrap();
}
