//! The failures three reviews reproduced, each as a test, and what the person
//! can do about an unconfirmed send.
use super::*;
use rawmakase_extension::protocol::method::FileResult;
use std::sync::mpsc;

const TRIP: &str = "/api/v2/album/TRIP";

fn add_to(gallery: &str) -> Value {
    json!({"action": "Add to gallery", "gallery": gallery})
}

fn update() -> Value {
    json!({"action": "Update published"})
}

fn harness() -> Harness {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: TRIP.into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h
}

fn begin(h: &Harness, delivery: &str, options: Value) {
    let req = begin_req(delivery, h.export_dir.path(), 9, options);
    h.host.request(req).unwrap();
}

fn file(h: &Harness, delivery: &str, index: u32, name: &str, bytes: &[u8], uuid: &str) {
    let path = h.export_dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    h.host
        .request(file_req(delivery, index, &path, Some(uuid)))
        .unwrap();
}

fn end(h: &Harness, delivery: &str, files: u32) -> Vec<FileResult> {
    let ended = h.host.request(end_req(delivery, files, false)).unwrap();
    let ended: ExportEnded = serde_json::from_value(ended).unwrap();
    ended.files
}

/// Exports one file as a delivery of its own.
fn export(h: &Harness, options: Value, name: &str, bytes: &[u8], uuid: &str) -> FileResult {
    begin(h, "solo", options);
    file(h, "solo", 0, name, bytes, uuid);
    end(h, "solo", 1).remove(0)
}

fn message(result: &FileResult) -> &str {
    result.message.as_deref().unwrap_or("")
}

fn assert_unconfirmed(result: &FileResult) {
    assert_eq!(result.result, Sent::Failed, "{result:?}");
    assert!(message(result).starts_with("unconfirmed"), "{result:?}");
    assert!(message(result).contains("Preferences"), "{result:?}");
}

fn uploads(h: &Harness) -> usize {
    h.smug.upload_calls.load(Ordering::SeqCst)
}

fn replaces(h: &Harness) -> usize {
    h.smug.replace_calls.load(Ordering::SeqCst)
}

fn image(key: &str) -> RemoteImage {
    RemoteImage {
        uri: format!("/api/v2/image/{key}"),
        url: Some(format!("https://nicky.smugmug.com/Trip/i-{key}")),
    }
}

fn copy(uuid: &str, album: &str, key: &str) -> PublishedCopy {
    PublishedCopy {
        photo_uuid: uuid.into(),
        album: album.into(),
        image: image(key).uri,
        url: image(key).url,
    }
}

fn found(key: &str, bytes: &[u8]) -> FoundImage {
    FoundImage {
        image: image(key),
        md5: md5_bytes(bytes),
        processing: false,
        name: format!("{key}.jpg"),
    }
}

fn lose_replies(h: &Harness) {
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("reply lost".into())));
    h.smug
        .on_replace(|_, _, _| Err(SmugError::Uncertain("reply lost".into())));
}

/// Clicks a button of a pending send and waits for what the panel shows next.
fn click(h: &Harness, verb: &str, id: i64, key: &str) -> Vec<Control> {
    let seen = count_panel_updates(&h.host.wait_for(|_| true));
    let button = format!("{verb}-send-{id}{key}");
    h.host.click(PANEL_ID, &button).unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) > seen);
    let controls = latest_panel_update(&recorded).unwrap();
    validate_controls(&controls).unwrap();
    controls
}

fn texts(controls: &[Control]) -> String {
    let mut texts = Vec::new();
    collect_texts(controls, &mut texts);
    texts.join("\n")
}

#[test]
fn a_an_older_image_is_never_recorded_for_a_lost_upload() {
    let h = harness();
    lose_replies(&h);
    let ready = Arc::new(AtomicBool::new(false));
    let (r1, r2) = (ready.clone(), ready.clone());
    h.smug.on_album_images(move |_, _| {
        Ok(match r1.load(Ordering::SeqCst) {
            true => vec![found("OLD", b"same bytes")],
            false => vec![],
        })
    });
    h.smug.on_find(move |_, _, _| {
        Ok(match r2.load(Ordering::SeqCst) {
            true => vec![found("OLD", b"same bytes")],
            false => vec![],
        })
    });

    assert_unconfirmed(&export(&h, add_to("Trip"), "a.jpg", b"same bytes", "u1"));
    ready.store(true, Ordering::SeqCst);
    for options in [add_to("Trip"), update()] {
        assert_unconfirmed(&export(&h, options, "a.jpg", b"same bytes", "u1"));
    }
    assert!(h.ledger.copies_of("u1").unwrap().is_empty());
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert_eq!(uploads(&h), 1);
    h.host.finish().unwrap();
}

#[test]
fn b_a_restored_original_is_not_replaced_again() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    lose_replies(&h);
    assert_unconfirmed(&export(&h, update(), "a.jpg", b"edit", "u1"));
    assert_eq!(replaces(&h), 1);

    // The replacement had arrived, and the owner put the original back: SmugMug
    // holds the MD5 from before again, as the fake's held() always says.
    for options in [update(), add_to("Trip")] {
        assert_unconfirmed(&export(&h, options, "a.jpg", b"edit", "u1"));
    }
    assert_eq!(replaces(&h), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn c_the_same_bytes_under_another_uuid_are_refused() {
    let h = harness();
    lose_replies(&h);
    let there = Arc::new(AtomicBool::new(false));
    let t = there.clone();
    h.smug.on_album_images(move |_, _| {
        Ok(match t.load(Ordering::SeqCst) {
            true => vec![found("NEW", b"bytes")],
            false => vec![],
        })
    });
    begin(&h, "long", add_to("Trip"));
    file(&h, "long", 0, "a.jpg", b"bytes", "A");
    let deadline = Instant::now() + Duration::from_secs(5);
    while uploads(&h) == 0 || h.ledger.unsettled_list().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    // The person finds it on SmugMug and records it.
    let id = h.ledger.unsettled_list()[0].id;
    h.ledger.finish_upload(id, &image("NEW")).unwrap();
    there.store(true, Ordering::SeqCst);

    // The delivery that is still open listed the gallery before that.
    file(&h, "long", 1, "b.jpg", b"bytes", "B");
    let late = end(&h, "long", 2).remove(1);
    let fresh = export(&h, add_to("Trip"), "b.jpg", b"bytes", "B");
    for refused in [late, fresh] {
        assert_eq!(refused.result, Sent::Failed, "{refused:?}");
        assert!(message(&refused).contains("another photo"), "{refused:?}");
        assert!(message(&refused).contains("i-NEW"), "{refused:?}");
    }
    assert_eq!(uploads(&h), 1);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn e_only_the_copy_that_was_hashed_is_sent() {
    let h = harness();
    h.ledger.add_copy(copy("u2", TRIP, "IMG2"));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (s1, s2) = (sent.clone(), sent.clone());
    let read = |path: &Path| {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        (name, md5_bytes(&std::fs::read(path).unwrap()))
    };
    h.smug.on_upload(move |_, path, _| {
        s1.lock().unwrap().push(read(path));
        Ok(image("NEW"))
    });
    h.smug.on_replace(move |uri, path, _| {
        s2.lock().unwrap().push(read(path));
        Ok(RemoteImage {
            uri: uri.into(),
            url: None,
        })
    });
    // Both run after the file was hashed and before it is sent.
    let (first, second) = (
        h.export_dir.path().join("a.jpg"),
        h.export_dir.path().join("b.jpg"),
    );
    h.smug.on_album_images(move |_, _| {
        std::fs::write(&first, b"overwritten").unwrap();
        Ok(vec![])
    });
    h.smug.on_held(move |_, _| {
        std::fs::write(&second, b"overwritten").unwrap();
        Ok(Held {
            md5: md5_bytes(b"original-on-smugmug"),
            processing: false,
        })
    });

    for (name, uuid) in [("a.jpg", "u1"), ("b.jpg", "u2")] {
        let result = export(&h, add_to("Trip"), name, name.as_bytes(), uuid);
        assert_eq!(result.result, Sent::Sent, "{result:?}");
    }
    let expected = ["a.jpg", "b.jpg"].map(|n| (n.to_string(), md5_bytes(n.as_bytes())));
    assert_eq!(*sent.lock().unwrap(), expected);
    let claimed = h.ledger.seen_md5s.lock().unwrap().clone();
    assert_eq!(claimed, expected.map(|(_, md5)| md5));
    h.host.finish().unwrap();
}

#[test]
fn f_a_gallery_named_like_the_api_secret_is_redacted() {
    let h = harness();
    let secret = "super-secret-value-xyz";
    h.smug.set_albums(vec![Album {
        uri: TRIP.into(),
        name: format!("Trip {secret}"),
        url: "https://nicky.smugmug.com/Trip-Super-Secret-Value-xyz".into(),
    }]);
    let options = add_to(&format!("Trip {secret}"));
    begin(&h, "1", options.clone());
    file(&h, "1", 0, "ok.jpg", b"ok", "u0");
    let ended = h.host.request(end_req("1", 1, false)).unwrap().to_string();
    assert!(ended.contains("Uploaded to Trip"), "{ended}");

    lose_replies(&h);
    let failed = export(&h, options, &format!("{secret}.jpg"), b"x", "u1");
    h.host.open_panel(PANEL_ID).unwrap();
    let id = h.ledger.unsettled_list()[0].id;
    let panel = serde_json::to_string(&click(&h, "look", id, "")).unwrap();
    assert!(panel.contains("Trip"), "{panel}");
    for shown in [ended, message(&failed).to_string(), panel] {
        assert!(!shown.to_lowercase().contains(secret), "{shown}");
    }
    h.host.finish().unwrap();
}

#[test]
fn g_an_update_never_reports_success_beside_a_lost_upload_of_the_same_photo() {
    let h = harness();
    h.ledger.add_copy(copy("u1", "/api/v2/album/B", "IMGB"));
    let (entered_tx, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    h.smug.on_replace(move |uri, _, _| {
        entered_tx.send(()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        Ok(RemoteImage {
            uri: uri.into(),
            url: None,
        })
    });
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("reply lost".into())));

    begin(&h, "update", update());
    file(&h, "update", 0, "a.jpg", b"edit", "u1");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    begin(&h, "add", add_to("Trip"));
    file(&h, "add", 0, "b.jpg", b"edit", "u1");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(uploads(&h), 0, "one photo is sent to one place at a time");
    release.send(()).unwrap();
    assert_eq!(end(&h, "update", 1)[0].result, Sent::Sent);
    assert_unconfirmed(&end(&h, "add", 1)[0]);
    assert_eq!(uploads(&h), 1);
    h.host.finish().unwrap();
}

#[test]
fn h_a_later_ledger_failure_does_not_hide_the_pending_send() {
    let h = harness();
    lose_replies(&h);
    assert_unconfirmed(&export(&h, add_to("Trip"), "a.jpg", b"x", "u1"));
    *h.ledger.copies_err.lock().unwrap() = Some("disk I/O error".into());
    for options in [add_to("Trip"), update()] {
        assert_unconfirmed(&export(&h, options, "a.jpg", b"x", "u1"));
    }
    h.host.finish().unwrap();
}

#[test]
fn a_photo_goes_to_one_gallery_at_a_time() {
    let h = harness();
    let mut other = album_at("/api/v2/album/OTHER");
    other.name = "Other".into();
    h.smug.set_albums(vec![album_at(TRIP), other]);
    lose_replies(&h);
    for (delivery, gallery) in [("1", "Trip"), ("2", "Other")] {
        begin(&h, delivery, add_to(gallery));
    }
    for delivery in ["1", "2"] {
        file(&h, delivery, 0, "a.jpg", b"x", "u1");
    }
    for delivery in ["1", "2"] {
        assert_unconfirmed(&end(&h, delivery, 1)[0]);
    }
    assert_eq!(uploads(&h), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn a_look_changes_nothing_and_the_person_picks_the_image() {
    let h = harness();
    lose_replies(&h);
    h.ledger.add_copy(copy("u9", TRIP, "OWNED"));
    export(&h, add_to("Trip"), "a.jpg", b"x", "u1");
    h.smug.on_find(|_, _, _| {
        let mut listed = ["OWNED", "NEW", "NEW"].map(|k| found(k, b"x")).to_vec();
        listed[2].image.url = None;
        Ok(listed)
    });
    let id = h.ledger.unsettled_list()[0].id;

    h.host.open_panel(PANEL_ID).unwrap();
    let looked = click(&h, "look", id, "");
    let shown = texts(&looked);
    for link in [image("OWNED").url.unwrap(), image("NEW").url.unwrap()] {
        assert!(shown.contains(&link), "{shown}");
    }
    let title = |verb: &str| match find_control(&looked, &format!("{verb}-send-{id}")) {
        Some(control) => match &control.kind {
            ControlKind::Button { title } => title.clone(),
            other => panic!("{other:?}"),
        },
        None => "none".into(),
    };
    assert_eq!(title("abandon"), "It isn't there, allow sending again");
    assert_eq!(title("replaced"), "none");
    let owned = format!("record-send-{id}-OWNED");
    assert!(find_control(&looked, &owned).is_none());
    h.host.click(PANEL_ID, &owned).unwrap();
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.copies_of("u1").unwrap().is_empty());

    let recorded = click(&h, "record", id, "-NEW");
    assert!(!has_section(&recorded, "Unconfirmed sends"));
    assert_eq!(h.ledger.copies_of("u1").unwrap(), [copy("u1", TRIP, "NEW")]);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn a_look_at_a_replacement_says_what_smugmug_holds() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    let holds = Arc::new(Mutex::new(b"original-on-smugmug".to_vec()));
    let held = holds.clone();
    h.smug.on_held(move |_, _| {
        Ok(Held {
            md5: md5_bytes(&held.lock().unwrap()),
            processing: false,
        })
    });
    lose_replies(&h);
    export(&h, update(), "a.jpg", b"edit", "u1");
    let id = h.ledger.unsettled_list()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    for (bytes, says) in [
        (&b"edit"[..], "holds the new file"),
        (b"someone else's", "holds something else"),
        (b"original-on-smugmug", "holds the file that was backed up"),
    ] {
        *holds.lock().unwrap() = bytes.to_vec();
        let shown = texts(&click(&h, "look", id, ""));
        for text in [
            says,
            "The new version is there",
            "It wasn't replaced, allow sending again",
        ] {
            assert!(shown.contains(text), "{shown}");
        }
    }
    h.smug
        .on_held(|_, _| Err(SmugError::Unreachable("offline".into())));
    let shown = texts(&click(&h, "look", id, ""));
    assert!(shown.contains("offline"), "{shown}");
    assert_eq!(h.ledger.unsettled_list().len(), 1);

    // It may be sent again only after the person said so.
    click(&h, "abandon", id, "");
    assert_eq!(*h.ledger.abandoned_ids.lock().unwrap(), [id]);
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"original-on-smugmug"),
            processing: false,
        })
    });
    export(&h, update(), "a.jpg", b"edit", "u1");
    assert_eq!(replaces(&h), 2);
    let id = h.ledger.unsettled_list()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    click(&h, "look", id, "");
    click(&h, "replaced", id, "");
    assert_eq!(*h.ledger.finished_ids.lock().unwrap(), [id]);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn an_update_reads_pending_sends_again_before_it_reports_success() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    let ledger = h.ledger.clone();
    h.smug.on_held(move |_, _| {
        ledger.pending_upload("u1", "/api/v2/album/B", "b.jpg", "0123");
        Ok(Held {
            md5: md5_bytes(b"same"),
            processing: false,
        })
    });
    assert_unconfirmed(&export(&h, update(), "a.jpg", b"same", "u1"));
    h.host.finish().unwrap();
}

#[test]
fn a_declined_send_that_cannot_be_abandoned_is_unconfirmed() {
    let h = harness();
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Refused("too big".into())));
    *h.ledger.abandon_err.lock().unwrap() = Some("disk full".into());
    assert_unconfirmed(&export(&h, add_to("Trip"), "a.jpg", b"x", "u1"));
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn leftover_copies_go_only_when_nobody_uses_them() {
    let h = harness();
    let folder = h.data_dir.path().join("sending");
    let stale = folder.join("stale");
    let leave = || {
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("old.jpg"), b"old").unwrap();
    };
    let (entered_tx, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    h.smug.on_upload(move |_, path, _| {
        entered_tx.send(path.to_path_buf()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"x");
        Ok(image("NEW"))
    });

    // Another process.
    leave();
    let lock = std::fs::File::create(h.data_dir.path().join("smugmug.lock")).unwrap();
    lock.try_lock().unwrap();
    begin(&h, "1", add_to("Trip"));
    assert!(stale.exists());
    lock.unlock().unwrap();
    begin(&h, "2", add_to("Trip"));
    assert!(!stale.exists());

    // Another delivery.
    file(&h, "2", 0, "a.jpg", b"x", "u1");
    let sent = entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(sent.starts_with(&folder), "{sent:?}");
    begin(&h, "3", add_to("Trip"));
    assert!(sent.exists());
    release.send(()).unwrap();
    assert_eq!(end(&h, "2", 1)[0].result, Sent::Sent);
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
    h.host.finish().unwrap();
}

#[test]
fn nothing_is_uploaded_beside_an_image_that_cannot_be_compared_yet() {
    for processing in [true, false] {
        let h = harness();
        h.smug.on_album_images(move |_, _| {
            let mut other = found("OTHER", b"");
            other.md5.clear();
            other.processing = processing;
            Ok(vec![other])
        });
        let result = export(&h, add_to("Trip"), "a.jpg", b"x", "u1");
        assert_eq!(result.result, Sent::Failed);
        assert!(message(&result).contains("nothing was sent"), "{result:?}");
        assert_eq!(uploads(&h), 0);
        assert!(h.ledger.unsettled_list().is_empty());
        h.host.finish().unwrap();
    }
}

#[test]
fn a_photo_that_is_up_to_date_is_not_sent() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    let result = export(&h, update(), "a.jpg", b"original-on-smugmug", "u1");
    assert_eq!(result.result, Sent::Sent);
    assert_eq!(message(&result), "already up to date");
    assert_eq!(replaces(&h), 0);
    h.host.finish().unwrap();
}

#[test]
fn signing_out_midway_does_not_count_galleries_for_photos_never_tried() {
    let h = harness();
    h.ledger.add_copy(copy("u1", "/api/v2/album/A", "IMGA"));
    h.ledger.add_copy(copy("u1", "/api/v2/album/B", "IMGB"));
    h.ledger.add_copy(copy("u2", TRIP, "IMG2"));
    h.smug.on_replace(|uri, _, _| match uri.ends_with("IMGB") {
        true => Err(SmugError::Auth("expired".into())),
        false => Ok(RemoteImage {
            uri: uri.into(),
            url: None,
        }),
    });
    begin(&h, "1", update());
    file(&h, "1", 0, "a.jpg", b"a", "u1");
    // The second file comes once the first has signed the delivery out.
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.ledger.abandoned_ids.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    file(&h, "1", 1, "b.jpg", b"b", "u2");
    let files = end(&h, "1", 2);
    assert!(message(&files[0]).starts_with("updated 1 of 2 galleries"));
    assert!(message(&files[1]).contains("expired"), "{files:?}");
    assert!(!message(&files[1]).contains("updated"), "{files:?}");
    h.host.finish().unwrap();
}

#[test]
fn the_export_itself_says_when_a_file_is_unconfirmed() {
    let h = harness();
    h.smug
        .on_upload(|_, path, _| match path.ends_with("a.jpg") {
            true => Err(SmugError::Uncertain("reply lost".into())),
            false => Ok(image("NEW")),
        });
    begin(&h, "1", add_to("Trip"));
    file(&h, "1", 0, "a.jpg", b"a", "u1");
    file(&h, "1", 1, "b.jpg", b"b", "u2");
    let ended = h.host.request(end_req("1", 2, false)).unwrap();
    let ended: ExportEnded = serde_json::from_value(ended).unwrap();
    let says = ended.message.unwrap();
    assert!(says.starts_with("unconfirmed, see Preferences"), "{says}");
    assert!(says.ends_with("1 of 2 files"), "{says}");
    h.host.finish().unwrap();
}

#[test]
fn a_pending_replacement_without_a_page_names_its_image() {
    let h = harness();
    let mut there = copy("u1", TRIP, "IMG1");
    there.url = None;
    h.ledger.add_copy(there);
    lose_replies(&h);
    export(&h, update(), "a.jpg", b"edit", "u1");
    let shown = texts(&h.host.open_panel(PANEL_ID).unwrap());
    assert!(shown.contains("/api/v2/image/IMG1"), "{shown}");
    h.host.finish().unwrap();
}

#[test]
fn nothing_is_imported_while_a_photo_is_being_replaced() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    h.ledger.on_import(|_, _, _| {
        Ok(MatchReport {
            matched: 1,
            plan: "plan".into(),
            ..MatchReport::default()
        })
    });
    let (entered_tx, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    h.smug.on_held(move |_, _| {
        entered_tx.send(()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        Ok(Held {
            md5: md5_bytes(b"original-on-smugmug"),
            processing: false,
        })
    });
    let press = |button: &str| {
        let seen = count_panel_updates(&h.host.wait_for(|_| true));
        h.host.click(PANEL_ID, button).unwrap();
        let recorded = h.host.wait_for(|r| count_panel_updates(r) > seen);
        texts(&latest_panel_update(&recorded).unwrap())
    };
    h.host.open_panel(PANEL_ID).unwrap();
    for (control, path) in [
        ("lightroom-catalog", "/tmp/a.lrcat"),
        ("rawmakase-catalog", "/tmp/a.rawmakase"),
    ] {
        h.host.change(PANEL_ID, control, json!(path)).unwrap();
    }
    press("check");

    begin(&h, "1", update());
    file(&h, "1", 0, "a.jpg", b"edit", "u1");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let shown = press("import");
    assert!(shown.contains("photos are being sent"), "{shown}");
    assert_eq!(h.ledger.import_calls.lock().unwrap().len(), 1);
    release.send(()).unwrap();
    assert_eq!(end(&h, "1", 1)[0].result, Sent::Sent);

    press("import");
    assert_eq!(h.ledger.import_calls.lock().unwrap().len(), 2);
    h.host.finish().unwrap();
}

/// Whether the ledger has noted an export of photo `u1` in every gallery.
fn export_noted(h: &Harness) -> bool {
    // Edited long ago, so any noted export is later.
    !listed_as_edited(h, "'2020-01-01 00:00:00'")
}

/// Whether photo `u1`, edited at SQL time `edited`, is to be published again.
fn listed_as_edited(h: &Harness, edited: &str) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("Test.rawmakase");
    let db = rusqlite::Connection::open(&catalog).unwrap();
    db.execute_batch(
        "CREATE TABLE photos (id INTEGER PRIMARY KEY, filename TEXT, original_path TEXT,
             master_id INTEGER, copy_name TEXT NOT NULL DEFAULT '', edited_at TEXT);
         CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE photo_uuids (photo INTEGER PRIMARY KEY, uuid TEXT);
         CREATE TABLE collections (id INTEGER PRIMARY KEY, name TEXT, parent INTEGER, kind TEXT);
         CREATE TABLE collection_photos (collection INTEGER, photo INTEGER);
         INSERT INTO photo_uuids VALUES (1, 'u1');",
    )
    .unwrap();
    let photo = format!("INSERT INTO photos VALUES (1, 'a.NEF', '', NULL, '', {edited})");
    db.execute_batch(&photo).unwrap();
    assert!(!h.ledger.copies_of("u1").unwrap().is_empty());
    let view = h.ledger.view(&catalog).unwrap();
    view.galleries.iter().any(|g| !g.edited.is_empty())
}

#[test]
fn each_way_a_photo_reaches_smugmug_notes_the_export() {
    let h = harness();
    export(&h, add_to("Trip"), "a.jpg", b"new", "u1");
    assert!(export_noted(&h));
    h.host.finish().unwrap();

    // Replaced, and already up to date.
    for bytes in [b"edited".as_slice(), b"original-on-smugmug"] {
        let h = harness();
        h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
        assert!(!export_noted(&h));
        let result = export(&h, update(), "a.jpg", bytes, "u1");
        assert_eq!(result.result, Sent::Sent, "{result:?}");
        assert!(export_noted(&h));
        h.host.finish().unwrap();
    }
}

#[test]
fn a_failed_update_leaves_the_photo_listed_as_edited() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    h.smug
        .on_replace(|_, _, _| Err(SmugError::Refused("no".into())));
    let result = export(&h, update(), "a.jpg", b"edited", "u1");
    assert_eq!(result.result, Sent::Failed);
    assert!(!export_noted(&h));
    h.host.finish().unwrap();
}

/// Has the gallery list take over 3 seconds, then answer `albums`.
fn slow_albums(h: &Harness, albums: Result<Vec<Album>, SmugError>) {
    h.smug.on_albums(move |_| {
        std::thread::sleep(Duration::from_millis(3100));
        albums.clone()
    });
}

const LATELY: &str = "datetime('now', '-3 seconds')";

#[test]
fn an_edit_made_once_an_export_began_is_still_listed() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    slow_albums(&h, Ok(vec![album_at(TRIP)]));
    begin(&h, "one", add_to("Trip"));
    // One queued behind it can be as old, however late it is announced.
    file(&h, "one", 0, "other.jpg", b"other", "u2");
    end(&h, "one", 1);
    export(&h, update(), "a.jpg", b"edited", "u1");
    assert!(export_noted(&h));
    assert!(listed_as_edited(&h, LATELY));
    h.host.finish().unwrap();
}

#[test]
fn an_export_queued_behind_one_that_failed_is_as_old() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    slow_albums(&h, Err(SmugError::Unreachable("down".into())));
    let req = begin_req("one", h.export_dir.path(), 1, add_to("Trip"));
    h.host.request(req).unwrap_err();
    export(&h, update(), "a.jpg", b"edited", "u1");
    assert!(export_noted(&h));
    assert!(listed_as_edited(&h, LATELY));
    h.host.finish().unwrap();
}

#[test]
fn a_file_older_than_its_export_notes_nothing() {
    let h = harness();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    begin(&h, "one", update());
    let path = h.export_dir.path().join("a.jpg");
    std::fs::write(&path, b"edited").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    let opened = std::fs::File::options().write(true).open(&path).unwrap();
    opened.set_modified(old).unwrap();
    h.host
        .request(file_req("one", 0, &path, Some("u1")))
        .unwrap();
    assert_eq!(end(&h, "one", 1)[0].result, Sent::Sent);
    assert!(!export_noted(&h));
    h.host.finish().unwrap();
}

#[test]
fn an_export_is_as_old_as_what_may_have_held_it_back() {
    use crate::delivery::taken_after;
    let ago = Duration::from_secs;
    assert_eq!(taken_after(1000, 0, None), 998);
    // This program was started for it.
    assert_eq!(taken_after(1000, 995, None), 993);
    // It waited for one that ended just now, itself held back since 400.
    assert_eq!(taken_after(1000, 0, Some((400, ago(4)))), 400);
    assert_eq!(taken_after(1000, 0, Some((400, ago(60)))), 998);
}
