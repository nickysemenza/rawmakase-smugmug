//! Tests for the redesigned decision record, revision checks, pre-claim gate,
//! undo behavior, and panel account checks.
use super::collections::{EDITED, FakeApp, TRIP, serve, upload};
use super::sync::{NEVER, NEW, collection, put, sends, sync, synced, take};
use super::*;
use crate::collections::refresh;
use contract::{StaleRevision, safe_url};
use std::sync::mpsc;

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
fn undo_putting_a_photo_back_in_needs_publishing_counts_as_adding_it() {
    let (h, app) = start();
    put(&app, "Trip", 1);
    put(&app, "Trip", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], Vec::<i64>::new());
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());

    // Release, then set aside again so refresh takes 3 off Needs publishing.
    put(&app, "Needs publishing", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], vec![3]);
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    assert_eq!(app.tree()[NEVER], vec![3]);

    // Undo puts 3 back in Needs publishing; that can't be told from adding it by hand.
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Sent, "{result:?}");
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
}

#[test]
fn undo_putting_a_photo_back_in_needs_republishing_counts_as_adding_it() {
    let (h, app) = synced();
    put(&app, "Needs republishing", 1);
    let first = sync(&h, &[1]);
    assert_eq!(first[0].0, Sent::Sent, "{first:?}");
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(app.tree()[EDITED], Vec::<i64>::new());

    // Undo puts 1 back in Needs republishing; that can't be told from adding it by hand.
    put(&app, "Needs republishing", 1);
    let second = sync(&h, &[1]);
    assert_eq!(second[0].0, Sent::Sent, "{second:?}");
    assert_eq!(sends(&h).len(), 2, "{:?}", sends(&h));
}

#[test]
fn a_photo_newly_in_both_lists_stays_in_never_published() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Needs publishing", 3);
    put(&app, "Never published", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.aside, done.publish.len()), (1, 0), "{done:?}");
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn an_explicitly_signed_out_person_can_settle_a_creation() {
    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    smug.offline.store(true, Ordering::SeqCst);
    let ledger = FakeLedger::new(log.clone());
    let h = Harness::from_parts(default_settings(), log, smug, ledger, FakeSignIn::new(None));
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
    assert!(h.ledger.unsettled_creations().unwrap().is_empty());
}

/// Wraps a ledger to pause the first `observe` call on a channel so another
/// thread can bump the remembered revision in between reading and committing.
struct PausingObserve {
    inner: Arc<FakeLedger>,
    armed: AtomicBool,
    stale_hits: AtomicUsize,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Ledger for PausingObserve {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        self.inner.copies_of(photo_uuid)
    }
    fn copy_of_image(&self, image: &str) -> Result<Option<PublishedCopy>, LedgerError> {
        self.inner.copy_of_image(image)
    }
    fn published_photos(&self) -> Result<usize, LedgerError> {
        self.inner.published_photos()
    }
    fn mark(&self) -> Result<i64, LedgerError> {
        self.inner.mark()
    }
    fn begin_upload(
        &self,
        photo_uuid: &str,
        album: &Album,
        file_name: &str,
        file_md5: &str,
        listed: i64,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        self.inner
            .begin_upload(photo_uuid, album, file_name, file_md5, listed, owner, gate)
    }
    fn begin_replacement(
        &self,
        photo_uuid: &str,
        image: &str,
        gallery: Option<&str>,
        before: &str,
        file_name: &str,
        file_md5: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<Claim, LedgerError> {
        self.inner.begin_replacement(
            photo_uuid, image, gallery, before, file_name, file_md5, owner, gate,
        )
    }
    fn finish_upload(&self, id: i64, image: &RemoteImage) -> Result<(), LedgerError> {
        self.inner.finish_upload(id, image)
    }
    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        self.inner.finish_replacement(id)
    }
    fn abandon(&self, id: i64) -> Result<(), LedgerError> {
        self.inner.abandon(id)
    }
    fn unsettled(&self) -> Result<Vec<Sending>, LedgerError> {
        self.inner.unsettled()
    }
    fn note_exported(&self, photo_uuid: &str, image: &str, at: i64) -> Result<(), LedgerError> {
        self.inner.note_exported(photo_uuid, image, at)
    }
    fn view(&self, rawmakase: &Path) -> Result<CatalogView, LedgerError> {
        self.inner.view(rawmakase)
    }
    fn seed(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        links: &BTreeMap<i64, String>,
        link_names: &BTreeMap<i64, String>,
        held: &BTreeSet<i64>,
        gaps: &contract::Gaps,
        lists: &BTreeMap<i64, contract::OwnList>,
        list_known: &BTreeMap<i64, BTreeMap<i64, bool>>,
    ) -> Result<i64, LedgerError> {
        self.inner.seed(
            catalog,
            revision,
            fingerprint,
            links,
            link_names,
            held,
            gaps,
            lists,
            list_known,
        )
    }
    fn observe(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        observed: &Observed,
    ) -> Result<i64, LedgerError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
        }
        let res = self.inner.observe(catalog, revision, fingerprint, observed);
        if let Err(e) = &res
            && e.is::<StaleRevision>()
        {
            self.stale_hits.fetch_add(1, Ordering::SeqCst);
        }
        res
    }
    fn ready(
        &self,
        catalog: &CatalogId,
        revision: i64,
        finished: Option<&Placed>,
    ) -> Result<i64, LedgerError> {
        self.inner.ready(catalog, revision, finished)
    }
    fn placing(
        &self,
        catalog: &CatalogId,
        revision: i64,
        list: i64,
        photos: &BTreeMap<i64, bool>,
    ) -> Result<i64, LedgerError> {
        self.inner.placing(catalog, revision, list, photos)
    }
    fn own(
        &self,
        catalog: &CatalogId,
        revision: i64,
        name: &str,
        collection: i64,
    ) -> Result<i64, LedgerError> {
        self.inner.own(catalog, revision, name, collection)
    }
    fn link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        album: &str,
        path: &[String],
        creation: Option<i64>,
        owner: Option<&str>,
    ) -> Result<i64, LedgerError> {
        self.inner.link(
            catalog,
            revision,
            fingerprint,
            collection,
            album,
            path,
            creation,
            owner,
        )
    }
    fn resolve_list(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
    ) -> Result<i64, LedgerError> {
        self.inner
            .resolve_list(catalog, revision, fingerprint, collection, new_name)
    }
    fn resolve_link(
        &self,
        catalog: &CatalogId,
        revision: i64,
        fingerprint: Option<&str>,
        collection: i64,
        new_name: Option<&str>,
        hold: &BTreeSet<i64>,
    ) -> Result<i64, LedgerError> {
        self.inner
            .resolve_link(catalog, revision, fingerprint, collection, new_name, hold)
    }
    fn unmark(&self, photo_uuid: &str) -> Result<(), LedgerError> {
        self.inner.unmark(photo_uuid)
    }
    fn owner(&self) -> Result<Option<String>, LedgerError> {
        self.inner.owner()
    }
    fn claim_owner(&self, member: &str) -> Result<String, LedgerError> {
        self.inner.claim_owner(member)
    }
    fn begin_creation(
        &self,
        parent: &str,
        name: &str,
        folder: bool,
        shown: &str,
        owner: &str,
        gate: Option<&Gate>,
    ) -> Result<CreationClaim, LedgerError> {
        self.inner
            .begin_creation(parent, name, folder, shown, owner, gate)
    }
    fn settle_creation(&self, id: i64, created: bool) -> Result<(), LedgerError> {
        self.inner.settle_creation(id, created)
    }
    fn unsettled_creations(&self) -> Result<Vec<Creation>, LedgerError> {
        self.inner.unsettled_creations()
    }
    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        approved: Option<&str>,
    ) -> Result<MatchReport, LedgerError> {
        self.inner.import(lightroom, rawmakase, approved)
    }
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
    let wrapped = Arc::new(PausingObserve {
        inner: h.ledger.clone(),
        armed: AtomicBool::new(true),
        stale_hits: AtomicUsize::new(0),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(release_rx),
    });

    let app_t = app.clone();
    let led_t = wrapped.clone();
    let handle = std::thread::spawn(move || refresh(&*app_t, &*led_t));

    // Wait until Thread A has read the catalog at revision R and paused before committing.
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Without touching the catalog file (so fingerprint stays identical!), commit a
    // concurrent decision at revision R -> R+1 that holds photo 3.
    let concurrent = Observed {
        hold: BTreeSet::from([3]),
        list_known: before.remembered.list_known.clone(),
        ..Default::default()
    };
    h.ledger
        .observe(&before.id, before.remembered.revision, None, &concurrent)
        .unwrap();

    // Release Thread A: its stale observe must be refused with StaleRevision,
    // and refresh must reread R+1 and move 3 into Never published instead of clobbering.
    release_tx.send(()).unwrap();
    let done = handle.join().unwrap().unwrap();
    assert_eq!(wrapped.stale_hits.load(Ordering::SeqCst), 1);
    assert_eq!((done.aside, done.publish.len()), (1, 0), "{done:?}");
    assert_eq!(app.tree()[NEVER], vec![3]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
            // Photo 3 is removed right after the first folder is created, before
            // the second folder and gallery are claimed.
            take(&app_cb, "Lisbon", 3);
        }
        Ok(node)
    });

    let result = sync(&h, &[3]);
    assert_eq!(result[0].0, Sent::Failed, "{result:?}");
    assert_eq!(
        sends(&h),
        vec!["smug.create_folder:/api/v2/node/top:Travel"],
        "gate must stop before creating Europe or Lisbon: {:?}",
        sends(&h)
    );
    assert_eq!(
        h.ledger.view(&app.catalog).unwrap().remembered.links.len(),
        1
    );
}

#[test]
fn gate_stops_replacement_when_photo_is_taken_out_during_held_lookup() {
    let (h, app) = synced();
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

    let result = sync(&h, &[1]);
    assert_eq!(result[0].0, Sent::Failed, "{result:?}");
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
}

#[test]
fn safe_url_strips_query_and_fragment_in_one_place() {
    assert_eq!(
        safe_url("https://example.org/Trip?token=secret#top"),
        Some("https://example.org/Trip")
    );
    assert_eq!(safe_url("?only=query"), None);
    assert_eq!(safe_url(""), None);
}

#[test]
fn never_published_holds_for_a_gallery_the_photo_joins_later() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    sync(&h, &[1]);
    put(&app, "Trip", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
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
    // Rename Never published to Former, delete it, refresh (creating a new
    // Never published), then bring Former back so both exist at once.
    app.sql(
        "UPDATE collections SET name='Former' WHERE name='Never published';
         CREATE TABLE gone AS SELECT * FROM collections WHERE name='Former';
         DELETE FROM collections WHERE name='Former';",
    );
    refresh(&*app, &*h.ledger).unwrap();
    app.sql("INSERT INTO collections SELECT * FROM gone;");
    // Photo 3 added to Former, photo 4 added to current Never published.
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
    // Panel renders the duplicate list warning within control limits.
    done.save(h.data_dir.path(), &crate::redact::Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let mut texts = Vec::new();
    collect_texts(&panel, &mut texts);
    assert!(texts.join("\n").contains("2 Never published"), "{texts:?}");
}

#[test]
fn a_reused_former_list_id_in_a_restored_catalog_is_blocked_and_reported() {
    let (h, app) = synced();
    app.sql("INSERT INTO meta VALUES ('collection_id_high', '900')");
    refresh(&*app, &*h.ledger).unwrap();
    // Simulate restoring an older catalog where the old Never published id was
    // handed out to a real collection named Vacation.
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
            && done.blocked_lists[0].contains("Never published"),
        "{done:?}"
    );
    // Even after releasing 3, nothing is published from Vacation.
    put(&app, "Needs publishing", 3);
    let result = sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
    done.save(h.data_dir.path(), &crate::redact::Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let mut texts = Vec::new();
    collect_texts(&panel, &mut texts);
    assert!(
        texts
            .join("\n")
            .contains("Vacation has the id of an earlier Never published list"),
        "{texts:?}"
    );
}

#[test]
fn releasing_a_held_photo_not_in_any_gallery_ends_the_hold() {
    let (h, app) = synced();
    put(&app, "Never published", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.aside, 1);
    assert_eq!(app.tree()[NEVER], vec![3]);
    put(&app, "Needs publishing", 3);
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(done.aside, 0);
    assert_eq!(app.tree()[NEVER], Vec::<i64>::new());
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    // Joining Trip later publishes it because the hold ended.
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
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![1]);
    assert_eq!(app.tree()[NEW], Vec::<i64>::new());
    assert_eq!(app.tree()[EDITED], vec![1]);
    let result = sync(&h, &[1]);
    let sent = sends(&h);
    assert_eq!(sent.len(), 1, "{sent:?} {done:?} {result:?}");
    assert!(
        sent[0].starts_with("smug.replace:/api/v2/image/K1"),
        "{sent:?}"
    );
}

#[test]
fn refresh_after_restoring_catalog_never_links_reused_former_list_id() {
    // Regression found by the model test (seed 2): after restoring an older
    // catalog whose collection ids are lower than a former own list's id,
    // creating a gallery collection during refresh can be handed that former
    // list id by SQLite. Refresh must never link it to a gallery.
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
    app.sql(
        "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
                                        (51, 'Trip', 50, 'collection');
         INSERT INTO collection_photos VALUES (51, 1), (51, 3);",
    );
    refresh(&*app, &*h.ledger).unwrap();
    put(&app, "Never published", 3);
    refresh(&*app, &*h.ledger).unwrap();
    // Delete Never published (54) and refresh so SQLite creates a new Never
    // published at id 56 (after Best at 55).
    app.sql("DELETE FROM collection_photos WHERE collection = 54; DELETE FROM collections WHERE id = 54;");
    refresh(&*app, &*h.ledger).unwrap();
    let before = h.ledger.view(&app.catalog).unwrap();
    assert!(
        before.remembered.lists.contains_key(&56),
        "{:?}",
        before.remembered.lists
    );

    // Restore an older catalog with only SmugMug (50) and a collection at 52,
    // so refresh creates lists at 53, 54, 55 and then Best at id 56.
    app.sql(
        "DELETE FROM collection_photos;
         DELETE FROM collections;
         DELETE FROM meta;
         INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
                                        (52, 'Friends', 50, 'collection');
         INSERT INTO collection_photos VALUES (52, 4);",
    );
    let err = refresh(&*app, &*h.ledger).unwrap_err();
    assert!(
        err.contains("Needs republishing is now called Friends"),
        "{err}"
    );
    answer_doubt(&h, "retire-list-", "It's my own collection");
    let done = refresh(&*app, &*h.ledger).unwrap();
    let after = h.ledger.view(&app.catalog).unwrap();
    assert!(
        !after.remembered.links.contains_key(&56),
        "former list id 56 must never be linked to a gallery: {:?}",
        after.remembered.links
    );
    assert!(
        done.blocked_lists
            .iter()
            .any(|msg| msg.contains("Best") && msg.contains("Never published")),
        "{done:?}"
    );
    // A following refresh changes nothing.
    app.take_changes();
    refresh(&*app, &*h.ledger).unwrap();
    assert!(app.take_changes().is_empty());
}
