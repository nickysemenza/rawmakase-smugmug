//! Delivery lifecycle: upload/replace claims, retries, packing, concurrency, cancel,
//! locking, format filter, gallery lookup, export timestamps, ordering, and redaction.
use super::collections::{EDITED, TRIP};
use super::sync::{collection, put, sends, sync, synced};
use super::*;
use crate::collections::refresh;
use contract::safe_url;
use std::sync::mpsc;

fn uploads(h: &Harness) -> usize {
    h.smug.upload_calls.load(Ordering::SeqCst)
}

fn replaces(h: &Harness) -> usize {
    h.smug.replace_calls.load(Ordering::SeqCst)
}

/// Whether the ledger has noted an export of photo `u1` in every gallery.
fn export_noted(h: &Harness) -> bool {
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
    db.execute_batch(&format!(
        "INSERT INTO photos VALUES (1, 'a.NEF', '', NULL, '', {edited})"
    ))
    .unwrap();
    assert!(!h.ledger.copies_of("u1").unwrap().is_empty());
    h.ledger
        .view(&catalog)
        .unwrap()
        .galleries
        .iter()
        .any(|g| !g.edited.is_empty())
}

#[test]
fn point1_replace_order_md5_and_already_up_to_date() {
    // 1. Happy path: exact order held -> begin_replacement (with real file MD5) -> replace -> finish_replacement.
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG1".into(),
        url: Some("https://nicky.smugmug.com/A/i-IMG1".into()),
    });
    h.begin(1, update()).unwrap();
    h.file(0, "sunset.jpg", Some("uuid-1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Sent);
    assert!(!h.data_dir.path().join("originals").exists());
    assert_eq!(
        *h.ledger.seen_md5s.lock().unwrap(),
        vec![md5_bytes(b"sunset.jpg")]
    );
    assert_eq!(
        h.log.snapshot(),
        vec![
            "smug.held:/api/v2/image/IMG1",
            "ledger.begin_replacement:/api/v2/image/IMG1",
            "smug.replace:/api/v2/image/IMG1",
            "ledger.finish_replacement:2",
        ]
    );
    h.host.finish().unwrap();

    // 2. When SmugMug already holds the same file: send nothing, report Sent ("already up to date").
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-same".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/SAME".into(),
        url: None,
    });
    let same_md5 = md5_bytes(b"same.jpg");
    h2.smug.on_held(move |_, _| {
        Ok(Held {
            md5: same_md5.clone(),
            processing: false,
        })
    });
    h2.begin(1, update()).unwrap();
    h2.file(0, "same.jpg", Some("uuid-same")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(replaces(&h2), 0);
    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Sent);
    assert_eq!(
        ended.files[0].message.as_deref(),
        Some("already up to date")
    );
    assert_eq!(h2.log.snapshot(), vec!["smug.held:/api/v2/image/SAME"]);
    h2.host.finish().unwrap();
}

#[test]
fn point1_abandon_on_definite_failure_leave_unsettled_on_uncertain_panic_and_claim_changed() {
    // Definite errors after claim -> abandon.
    for err in [
        SmugError::Refused("bad".into()),
        SmugError::NotFound("gone".into()),
        SmugError::Auth("expired".into()),
        SmugError::Unreachable("offline".into()),
        SmugError::Cancelled,
    ] {
        let h = Harness::with_trip();
        let err_clone = err.clone();
        h.smug.on_upload(move |_, _, _| Err(err_clone.clone()));
        h.begin(1, add_to("Trip")).unwrap();
        h.file(0, "a.jpg", Some("u1")).unwrap();
        h.end(1, false).unwrap();
        assert!(
            h.ledger.unsettled_list().is_empty(),
            "expected abandon for {err:?}"
        );
        assert_eq!(*h.ledger.abandoned_ids.lock().unwrap(), vec![1], "{err:?}");
        h.host.finish().unwrap();
    }

    // Uncertain -> leave unsettled (no abandon).
    let h = Harness::with_trip();
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("lost reply".into())));
    let res = h.export_one(add_to("Trip"), "u.jpg", b"u.jpg", "u1");
    assert_eq!(uploads(&h), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.abandoned_ids.lock().unwrap().is_empty());
    assert!(file_msg(&res).starts_with("unconfirmed, see Preferences"));
    h.host.finish().unwrap();

    // Panic after claim -> leave unsettled.
    let h = Harness::with_trip();
    h.smug.on_upload(|_, _, _| panic!("boom during upload"));
    let res = h.export_one(add_to("Trip"), "p.jpg", b"p.jpg", "u1");
    assert_eq!(res.result, Sent::Failed);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert!(h.ledger.abandoned_ids.lock().unwrap().is_empty());
    h.host.finish().unwrap();

    // Claim::Changed -> fail with "the record changed, export again" and send nothing.
    let h = Harness::with_trip();
    h.ledger.force_claim_changed.store(true, Ordering::SeqCst);
    let res = h.export_one(add_to("Trip"), "c.jpg", b"c.jpg", "u1");
    assert_eq!(uploads(&h), 0);
    assert_eq!(res.result, Sent::Failed);
    assert_eq!(
        res.message.as_deref(),
        Some("the record changed, export again")
    );
    h.host.finish().unwrap();
}

#[test]
fn finish_upload_retries_briefly_and_never_abandons() {
    // 1. Transient finish_upload failure (2 fails then Ok) recovers via retry.
    let h = Harness::with_trip();
    h.ledger.finish_upload_fail_times.store(2, Ordering::SeqCst);
    let res = h.export_one(add_to("Trip"), "retry.jpg", b"retry", "u1");
    assert_eq!(res.result, Sent::Sent, "transient: {res:?}");
    assert_eq!(h.ledger.finish_upload_attempts.load(Ordering::SeqCst), 3);
    assert_eq!(h.ledger.copies_of("u1").unwrap().len(), 1);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();

    // 2. Permanent failure (normal URL & 260-char URL) retries briefly, stays unsettled,
    // never auto-abandons, and keeps warning before a long URL.
    let long_url = format!("https://nicky.smugmug.com/{}/i-ABC", "x".repeat(260));
    for (case, url, expect_url) in [
        (
            "normal_url",
            "https://nicky.smugmug.com/Trip/i-ORPHAN",
            true,
        ),
        ("long_url_warning_first", long_url.as_str(), false),
    ] {
        let h = Harness::with_trip();
        let url_owned = url.to_string();
        h.smug.on_upload(move |_, _, _| {
            Ok(RemoteImage {
                uri: "/api/v2/image/ORPHAN".into(),
                url: Some(url_owned.clone()),
            })
        });
        *h.ledger.finish_upload_err.lock().unwrap() = Some("sqlite readonly".into());
        let res = h.export_one(add_to("Trip"), "f.jpg", b"f", "u2");
        assert_eq!(res.result, Sent::Failed, "case {case}");
        assert!(
            h.ledger.finish_upload_attempts.load(Ordering::SeqCst) > 1,
            "case {case}"
        );
        assert_eq!(h.ledger.unsettled_list().len(), 1, "case {case}");
        assert!(
            h.ledger.abandoned_ids.lock().unwrap().is_empty(),
            "case {case}"
        );
        let msg = file_msg(&res);
        assert!(
            msg.to_ascii_lowercase().starts_with("unconfirmed")
                && msg.to_ascii_lowercase().contains("not recorded"),
            "case {case}: {msg}"
        );
        if expect_url {
            assert!(msg.contains(url), "case {case}: {msg}");
        }
        h.host.finish().unwrap();
    }
}

#[test]
fn point3_add_to_gallery_refuses_file_without_photo_uuid() {
    let h = Harness::with_trip();
    h.begin(1, add_to("Trip")).unwrap();
    h.file(0, "external.jpg", None).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(uploads(&h), 0);
    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert!(!file_msg(&ended.files[0]).is_empty());
    h.host.finish().unwrap();
}

#[test]
fn point4_cancelled_export_begin_passes_cancel_flag_and_never_creates_gallery() {
    let wait_entered = |entered: &(Mutex<bool>, Condvar)| {
        let mut ready = entered.0.lock().unwrap();
        while !*ready {
            ready = entered
                .1
                .wait_timeout(ready, Duration::from_secs(5))
                .unwrap()
                .0;
        }
    };

    // 1. Cancel during albums(): passes cancel_flag and never calls create_gallery.
    let h = Harness::new();
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let entered_c = entered.clone();
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_c = saw_stop.clone();
    h.smug.on_albums(move |stop| {
        *entered_c.0.lock().unwrap() = true;
        entered_c.1.notify_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if stop.load(Ordering::SeqCst) {
            saw_stop_c.store(true, Ordering::SeqCst);
        }
        Ok(vec![])
    });

    let opts = json!({"action": "Add to gallery", "gallery": "BrandNew", "create-gallery": true});
    let id = h
        .host
        .send_request(begin_req("1", h.export_dir.path(), 1, opts.clone()));
    wait_entered(&entered);
    h.host.cancel(id);
    assert_eq!(h.host.wait(id).unwrap_err().code, ErrorCode::Cancelled);
    assert!(saw_stop.load(Ordering::SeqCst));
    assert_eq!(h.smug.create_calls.load(Ordering::SeqCst), 0);
    h.host.finish().unwrap();

    // 2. Cancel during create_gallery(): passes cancel_flag.
    let h2 = Harness::new();
    let entered2 = Arc::new((Mutex::new(false), Condvar::new()));
    let entered2_c = entered2.clone();
    let saw_stop2 = Arc::new(AtomicBool::new(false));
    let saw_stop2_c = saw_stop2.clone();
    h2.smug.on_create_album(move |_, stop| {
        *entered2_c.0.lock().unwrap() = true;
        entered2_c.1.notify_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if stop.load(Ordering::SeqCst) {
            saw_stop2_c.store(true, Ordering::SeqCst);
            Err(SmugError::Cancelled)
        } else {
            Ok(album_at("/api/v2/album/X"))
        }
    });
    let id = h2
        .host
        .send_request(begin_req("1", h2.export_dir.path(), 1, opts));
    wait_entered(&entered2);
    h2.host.cancel(id);
    assert_eq!(h2.host.wait(id).unwrap_err().code, ErrorCode::Cancelled);
    assert!(saw_stop2.load(Ordering::SeqCst));
    h2.host.finish().unwrap();
}

#[test]
fn point5_multi_gallery_unconfirmed_wins_over_ordinary_error_with_counts() {
    // 1. Uncertain on Gallery C wins over Refused on Gallery A, with 1 of 3 count.
    let h = Harness::new();
    for (alb, img) in [("A", "IMGA"), ("B", "IMGB"), ("C", "IMGC")] {
        h.ledger.add_copy(PublishedCopy {
            photo_uuid: "uuid-multi".into(),
            album: format!("/api/v2/album/{alb}"),
            image: format!("/api/v2/image/{img}"),
            url: None,
        });
    }
    h.smug.on_replace(|img, _, _| match img {
        "/api/v2/image/IMGA" => Err(SmugError::Refused("ordinary refusal".into())),
        "/api/v2/image/IMGC" => Err(SmugError::Uncertain("dropped reply".into())),
        _ => Ok(RemoteImage {
            uri: img.into(),
            url: None,
        }),
    });
    let res = h.export_one(update(), "multi.jpg", b"multi", "uuid-multi");
    assert_eq!(res.result, Sent::Failed);
    let msg = file_msg(&res);
    assert!(msg.contains("1 of 3"), "{msg}");
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("dropped reply"),
        "{msg}"
    );
    assert!(!msg.contains("ordinary refusal"), "{msg}");
    h.host.finish().unwrap();

    // 2. "Sent but not recorded" (failed finish_replacement) also wins over ordinary refusal.
    let h2 = Harness::new();
    for (alb, img) in [("A", "IMGA"), ("B", "IMGB")] {
        h2.ledger.add_copy(PublishedCopy {
            photo_uuid: "uuid-multi2".into(),
            album: format!("/api/v2/album/{alb}"),
            image: format!("/api/v2/image/{img}"),
            url: Some(format!("https://nicky.smugmug.com/{alb}/i-{img}")),
        });
    }
    h2.smug.on_replace(|img, _, _| match img {
        "/api/v2/image/IMGA" => Err(SmugError::Refused("ordinary refusal".into())),
        _ => Ok(RemoteImage {
            uri: img.into(),
            url: Some("https://nicky.smugmug.com/B/i-IMGB".into()),
        }),
    });
    *h2.ledger.finish_repl_err.lock().unwrap() = Some("sqlite busy".into());
    let res = h2.export_one(update(), "multi2.jpg", b"multi2", "uuid-multi2");
    assert_eq!(res.result, Sent::Failed);
    let msg = file_msg(&res);
    assert!(msg.contains("0 of 2"), "{msg}");
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("not recorded"),
        "{msg}"
    );
    assert!(!msg.contains("ordinary refusal"), "{msg}");
    h2.host.finish().unwrap();
}

#[test]
fn point5_large_export_keeps_short_warning_for_11500_unconfirmed_and_fails_loudly_when_too_large() {
    let mut all = BTreeMap::new();
    for i in 0..11_500u32 {
        all.insert(
            i,
            FileOutcome::unconfirmed("connection reset after sending the full body"),
        );
    }
    for i in 11_500..12_000u32 {
        all.insert(i, FileOutcome::failed("ordinary error message"));
    }
    let packed = pack_results(&all, MAX_LINE - 4096, &Redactor::default())
        .expect("11,500 unconfirmed files must fit with short warnings");
    assert_eq!(packed.len(), 12_000);
    for file in &packed[..11_500] {
        let msg = file.message.as_deref().expect("must keep short warning");
        assert!(
            msg.starts_with("unconfirmed, see Preferences"),
            "file {}: {msg}",
            file.index
        );
    }
    let answer = ExportEnded {
        files: packed,
        ..Default::default()
    };
    answer.validate().unwrap();
    assert!(serde_json::to_string(&answer).unwrap().len() < MAX_LINE - 48);

    let mut too_many = BTreeMap::new();
    for i in 0..18_000u32 {
        too_many.insert(i, FileOutcome::unconfirmed("timeout"));
    }
    assert!(pack_results(&too_many, MAX_LINE - 4096, &Redactor::default()).is_none());
}

#[test]
fn point8_redacts_api_key_secret_and_tokens_everywhere() {
    let h = Harness::with_settings(json!({
        "api-key": "PUB_API_KEY_555",
        "api-secret": "API_SECRET_777",
    }));
    std::fs::write(
        h.data_dir.path().join("account.json"),
        r#"{"name":"nicky","token":"ACCESS_TOK_999","secret":"TOK_SECRET_888"}"#,
    )
    .unwrap();
    h.smug.set_albums(vec![album_at(TRIP)]);
    h.smug.on_upload(|_, _, _| {
        Err(SmugError::Refused(
            "leak PUB_API_KEY_555 API_SECRET_777 ACCESS_TOK_999 TOK_SECRET_888".into(),
        ))
    });

    let res = h.export_one(add_to("Trip"), "a.jpg", b"a", "u1");
    let msg = file_msg(&res);
    let secrets = [
        "PUB_API_KEY_555",
        "API_SECRET_777",
        "ACCESS_TOK_999",
        "TOK_SECRET_888",
    ];
    for secret in secrets {
        assert!(!msg.contains(secret), "leaked {secret} in delivery: {msg}");
    }

    // Panel sign-out error and account name also redact all secrets even after account.json is gone.
    *h.sign_in.signed_in.lock().unwrap() = Some("me API_SECRET_777".into());
    h.host.open_panel(PANEL_ID).unwrap();
    std::fs::remove_file(h.data_dir.path().join("account.json")).unwrap();
    *h.sign_in.sign_out_err.lock().unwrap() = Some(SmugError::Auth(
        "err PUB_API_KEY_555 API_SECRET_777 ACCESS_TOK_999 TOK_SECRET_888".into(),
    ));
    let joined = texts(&h.host.click(PANEL_ID, "sign-out").unwrap());
    for secret in secrets {
        assert!(
            !joined.contains(secret),
            "leaked {secret} in panel: {joined}"
        );
    }
    h.host.finish().unwrap();
}

#[test]
fn f_a_gallery_named_like_the_api_secret_is_redacted() {
    let h = Harness::new();
    let secret = "super-secret-value-xyz";
    h.smug.set_albums(vec![Album {
        uri: TRIP.into(),
        name: format!("Trip {secret}"),
        url: "https://nicky.smugmug.com/Trip-Super-Secret-Value-xyz".into(),
    }]);
    let options = add_to(&format!("Trip {secret}"));
    h.begin_as("1", options.clone());
    h.file_bytes("1", 0, "ok.jpg", b"ok", "u0");
    let ended = h.host.request(end_req("1", 1, false)).unwrap().to_string();
    assert!(ended.contains("Uploaded to Trip"), "{ended}");

    lose_replies(&h);
    let failed = h.export_one(options, &format!("{secret}.jpg"), b"x", "u1");
    h.host.open_panel(PANEL_ID).unwrap();
    let id = h.ledger.unsettled_list()[0].id;
    let panel = serde_json::to_string(&h.click_and_wait(&format!("look-send-{id}"))).unwrap();
    assert!(panel.contains("Trip"), "{panel}");
    for shown in [ended, file_msg(&failed).to_string(), panel] {
        assert!(!shown.to_lowercase().contains(secret), "{shown}");
    }
    h.host.finish().unwrap();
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
fn a_replacement_that_cant_be_written_down_isnt_sent() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-2".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG2".into(),
        url: None,
    });
    *h.ledger.begin_repl_err.lock().unwrap() = Some("disk full".into());

    let res = h.export_one(update(), "b.jpg", b"b", "uuid-2");
    assert_eq!(res.result, Sent::Failed);
    assert_eq!(replaces(&h), 0);
    h.host.finish().unwrap();
}

#[test]
fn update_published_skips_unpublished_and_missing_photo_uuid() {
    let h = Harness::new();
    h.begin(2, update()).unwrap();
    h.file(0, "new.jpg", Some("uuid-unknown")).unwrap();
    h.file(1, "external.jpg", None).unwrap();
    let ended = h.end(2, false).unwrap();

    assert_eq!(ended.files.len(), 2);
    assert_eq!(ended.files[0].result, Sent::Skipped);
    assert_eq!(ended.files[0].message.as_deref(), Some("not published yet"));
    assert_eq!(ended.files[1].result, Sent::Skipped);
    assert_eq!(ended.message, None);
    h.host.finish().unwrap();
}

#[test]
fn add_to_gallery_lookup_ambiguity_trimmed_names_and_creation() {
    let h = Harness::new();
    h.smug.set_albums(vec![
        Album {
            uri: "/api/v2/album/A1".into(),
            name: "Japan".into(),
            url: "https://nicky.smugmug.com/2024/Japan".into(),
        },
        Album {
            uri: "/api/v2/album/A2".into(),
            name: "Japan".into(),
            url: "https://nicky.smugmug.com/2025/Japan".into(),
        },
        Album {
            uri: TRIP.into(),
            name: " Trip ".into(),
            url: "https://nicky.smugmug.com/Trip".into(),
        },
    ]);

    // Ambiguous name is refused even with create-gallery=true.
    let err = h
        .begin(
            1,
            json!({"action": "Add to gallery", "gallery": "Japan", "create-gallery": true}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("2024/Japan") && err.message.contains("2025/Japan"));

    // URL disambiguates.
    h.begin(1, add_to("http://nicky.smugmug.com/2025/Japan/"))
        .unwrap();
    h.file(0, "kyoto.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(
        ended.location.as_deref(),
        Some("https://nicky.smugmug.com/2025/Japan")
    );
    assert_eq!(
        h.ledger.copies_of("u1").unwrap()[0].album,
        "/api/v2/album/A2"
    );

    // Trimmed name matches without creating a duplicate gallery.
    h.begin(
        1,
        json!({"action": "Add to gallery", "gallery": "Trip", "create-gallery": true}),
    )
    .unwrap();
    assert_eq!(h.smug.create_calls.load(Ordering::SeqCst), 0);
    h.host.finish().unwrap();
}

#[test]
fn format_filter_and_duplicate_photo_uuid() {
    for good in ["a.jpg", "b.JPEG", "c.png", "d.HEIC", "e.gif"] {
        assert!(check_format(good).is_ok(), "{good}");
    }
    for bad in ["a.tif", "b.TIFF", "c.webp", "d.dng", "noext"] {
        assert!(check_format(bad).is_err(), "{bad}");
    }

    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Mix".into(),
        url: "https://nicky.smugmug.com/Mix".into(),
    }]);
    h.begin(3, add_to("Mix")).unwrap();
    h.file(0, "ok.jpg", Some("same")).unwrap();
    h.file(1, "dup.jpg", Some("same")).unwrap();
    h.file(2, "bad.tif", Some("u2")).unwrap();
    let ended = h.end(3, false).unwrap();

    assert_eq!(uploads(&h), 1);
    let by_idx: BTreeMap<u32, Sent> = ended.files.iter().map(|f| (f.index, f.result)).collect();
    assert_eq!(
        (by_idx[&0], by_idx[&1], by_idx[&2]),
        (Sent::Sent, Sent::Skipped, Sent::Failed)
    );
    h.host.finish().unwrap();
}

#[test]
fn background_uploads_cap_at_three_and_same_photo_never_overlaps() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Fast".into(),
        url: "https://nicky.smugmug.com/Fast".into(),
    }]);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_clone = gate.clone();
    let started = Arc::new(AtomicUsize::new(0));
    let started_clone = started.clone();
    h.smug.on_upload(move |_, path, _| {
        started_clone.fetch_add(1, Ordering::SeqCst);
        let mut open = gate_clone.0.lock().unwrap();
        while !*open {
            open = gate_clone
                .1
                .wait_timeout(open, Duration::from_secs(5))
                .unwrap()
                .0;
        }
        Ok(RemoteImage {
            uri: format!(
                "/api/v2/image/X{}",
                path.file_stem().unwrap().to_string_lossy()
            ),
            url: None,
        })
    });

    h.begin(6, add_to("Fast")).unwrap();
    let t0 = Instant::now();
    for i in 0..6 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    let deadline = Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(h.smug.peak_total.load(Ordering::SeqCst), 3);
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    h.end(6, false).unwrap();
    h.host.finish().unwrap();

    // Two deliveries never work on the same photo at once.
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "u1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/SHARED".into(),
        url: None,
    });
    h2.smug.on_replace(|img, _, _| {
        std::thread::sleep(Duration::from_millis(30));
        Ok(RemoteImage {
            uri: img.into(),
            url: None,
        })
    });
    for delivery in ["1", "2", "3"] {
        let path = h2.write_export(&format!("{delivery}.jpg"));
        h2.host
            .request(begin_req(delivery, h2.export_dir.path(), 1, update()))
            .unwrap();
        h2.host
            .request(file_req(delivery, 0, &path, Some("u1")))
            .unwrap();
    }
    let mut sent = 0;
    for delivery in ["1", "2", "3"] {
        let file = &h2.end_as(delivery, 1)[0];
        match file.result {
            Sent::Sent => sent += 1,
            _ => assert!(file_msg(file).contains("later export")),
        }
        assert!(delivery != "3" || file.result == Sent::Sent, "{file:?}");
    }
    assert_eq!(replaces(&h2), sent);
    assert_eq!(h2.smug.peak_for_image("/api/v2/image/SHARED"), 1);
    h2.host.finish().unwrap();
}

#[test]
fn cancelled_export_and_stop_work() {
    let h = Harness::with_trip();
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_c = saw_stop.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let entered_c = entered.clone();
    h.smug.on_upload(move |_, _, stop| {
        entered_c.fetch_add(1, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if stop.load(Ordering::Relaxed) {
            saw_stop_c.store(true, Ordering::SeqCst);
            Err(SmugError::Cancelled)
        } else {
            Ok(RemoteImage {
                uri: "/api/v2/image/LATE".into(),
                url: None,
            })
        }
    });

    h.begin(5, add_to("Trip")).unwrap();
    for i in 0..5 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let end_id = h.host.send_request(end_req("1", 5, false));
    h.host
        .wait_for(|r| r.iter().any(|e| matches!(e, Recorded::Progress { .. })));
    h.host.cancel(end_id);
    let stopped = h.host.wait(end_id).unwrap_err();
    assert_eq!(stopped.code, ErrorCode::Cancelled);
    assert!(stopped.message.starts_with("unconfirmed"), "{stopped:?}");
    h.host.event(AppEvent::ExportStopped(ExportStopped {
        delivery: "1".into(),
        destination: DESTINATION_ID.into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !saw_stop.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    h.host.finish().unwrap();
}

#[test]
fn r2_point2_lists_the_gallery_once_and_refuses_bytes_already_there() {
    let h = Harness::with_trip();
    h.smug.on_album_images(|_, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/UNREC1".into(),
                url: Some("https://nicky.smugmug.com/Trip/i-UNREC1".into()),
            },
            md5: md5_bytes(b"already-there.jpg"),
            processing: false,
            name: "already-there.jpg".into(),
        }])
    });

    h.begin(4, add_to("Trip")).unwrap();
    h.file(0, "already-there.jpg", Some("u-dup")).unwrap();
    h.file(1, "fresh1.jpg", Some("u-f1")).unwrap();
    h.file(2, "fresh2.jpg", Some("u-f2")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.ledger.copies_of("u-f1").unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    h.file_bytes("1", 3, "fresh1-copy.jpg", b"fresh1.jpg", "u-f1-copy");
    let ended = h.end(4, false).unwrap();

    assert_eq!(h.smug.album_images_calls.load(Ordering::SeqCst), 1);
    assert_eq!(uploads(&h), 2);
    for (index, owner) in [(0, "not recorded for any photo"), (3, "another photo")] {
        let file = ended.files.iter().find(|f| f.index == index).unwrap();
        assert_eq!(file.result, Sent::Failed);
        let msg = file_msg(file);
        assert!(msg.contains("already in the gallery"), "{msg}");
        assert!(msg.contains(owner) && msg.contains("Trip"), "{msg}");
    }
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn r2_point6_cross_uuid_unsettled_upload_blocks_new_upload_with_clear_message() {
    let h = Harness::with_trip();
    let same_md5 = md5_bytes(b"same-photo.jpg");
    h.ledger
        .pending_upload("uuid-old", TRIP, "first.jpg", &same_md5);

    let res = h.export_one(
        add_to("Trip"),
        "same-photo.jpg",
        b"same-photo.jpg",
        "uuid-new",
    );
    assert_eq!(uploads(&h), 0);
    assert_eq!(res.result, Sent::Failed);
    let msg = file_msg(&res).to_ascii_lowercase();
    assert!(
        msg.starts_with("unconfirmed") && msg.contains("first.jpg for another photo"),
        "{msg}"
    );
    h.host.finish().unwrap();
}

#[test]
fn r2_point10_update_published_is_unconfirmed_when_photo_has_unsettled_upload_in_any_gallery() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u-both".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMGA".into(),
        url: None,
    });
    h.ledger.pending_upload(
        "u-both",
        "/api/v2/album/B",
        "earlier.jpg",
        &md5_bytes(b"earlier"),
    );

    let res = h.export_one(update(), "edit.jpg", b"edit", "u-both");
    assert_eq!(replaces(&h), 0);
    assert_eq!(res.result, Sent::Failed);
    assert!(file_msg(&res).to_ascii_lowercase().contains("unconfirmed"));
    h.host.finish().unwrap();
}

#[test]
fn a_an_older_image_is_never_recorded_for_a_lost_upload() {
    let h = Harness::with_trip();
    lose_replies(&h);
    let ready = Arc::new(AtomicBool::new(false));
    let (r1, r2) = (ready.clone(), ready.clone());
    h.smug.on_album_images(move |_, _| {
        Ok(if r1.load(Ordering::SeqCst) {
            vec![found("OLD", b"same bytes")]
        } else {
            vec![]
        })
    });
    h.smug.on_find(move |_, _, _| {
        Ok(if r2.load(Ordering::SeqCst) {
            vec![found("OLD", b"same bytes")]
        } else {
            vec![]
        })
    });

    assert_unconfirmed(&h.export_one(add_to("Trip"), "a.jpg", b"same bytes", "u1"));
    ready.store(true, Ordering::SeqCst);
    for options in [add_to("Trip"), update()] {
        assert_unconfirmed(&h.export_one(options, "a.jpg", b"same bytes", "u1"));
    }
    assert!(h.ledger.copies_of("u1").unwrap().is_empty());
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    assert_eq!(uploads(&h), 1);
    h.host.finish().unwrap();
}

#[test]
fn b_a_restored_original_is_not_replaced_again() {
    let h = Harness::with_trip();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    lose_replies(&h);
    assert_unconfirmed(&h.export_one(update(), "a.jpg", b"edit", "u1"));
    assert_eq!(replaces(&h), 1);
    for options in [update(), add_to("Trip")] {
        assert_unconfirmed(&h.export_one(options, "a.jpg", b"edit", "u1"));
    }
    assert_eq!(replaces(&h), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn c_the_same_bytes_under_another_uuid_are_refused() {
    let h = Harness::with_trip();
    lose_replies(&h);
    let there = Arc::new(AtomicBool::new(false));
    let t = there.clone();
    h.smug.on_album_images(move |_, _| {
        Ok(if t.load(Ordering::SeqCst) {
            vec![found("NEW", b"bytes")]
        } else {
            vec![]
        })
    });
    h.begin_as("long", add_to("Trip"));
    h.file_bytes("long", 0, "a.jpg", b"bytes", "A");
    let deadline = Instant::now() + Duration::from_secs(5);
    while uploads(&h) == 0 || h.ledger.unsettled_list().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }

    let id = h.ledger.unsettled_list()[0].id;
    h.ledger.finish_upload(id, &image("NEW")).unwrap();
    there.store(true, Ordering::SeqCst);

    h.file_bytes("long", 1, "b.jpg", b"bytes", "B");
    let late = h.end_as("long", 2).remove(1);
    let fresh = h.export_one(add_to("Trip"), "b.jpg", b"bytes", "B");
    for refused in [late, fresh] {
        assert_eq!(refused.result, Sent::Failed, "{refused:?}");
        assert!(file_msg(&refused).contains("another photo"), "{refused:?}");
        assert!(file_msg(&refused).contains("i-NEW"), "{refused:?}");
    }
    assert_eq!(uploads(&h), 1);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn e_only_the_copy_that_was_hashed_is_sent() {
    let h = Harness::with_trip();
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
        let result = h.export_one(add_to("Trip"), name, name.as_bytes(), uuid);
        assert_eq!(result.result, Sent::Sent, "{result:?}");
    }
    let expected = ["a.jpg", "b.jpg"].map(|n| (n.to_string(), md5_bytes(n.as_bytes())));
    assert_eq!(*sent.lock().unwrap(), expected);
    assert_eq!(
        *h.ledger.seen_md5s.lock().unwrap(),
        expected.map(|(_, md5)| md5)
    );
    h.host.finish().unwrap();
}

#[test]
fn g_an_update_never_reports_success_beside_a_lost_upload_of_the_same_photo() {
    let h = Harness::with_trip();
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

    h.begin_as("update", update());
    h.file_bytes("update", 0, "a.jpg", b"edit", "u1");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    h.begin_as("add", add_to("Trip"));
    h.file_bytes("add", 0, "b.jpg", b"edit", "u1");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(uploads(&h), 0, "one photo is sent to one place at a time");
    release.send(()).unwrap();
    assert_eq!(h.end_as("update", 1)[0].result, Sent::Sent);
    assert_unconfirmed(&h.end_as("add", 1)[0]);
    assert_eq!(uploads(&h), 1);
    h.host.finish().unwrap();
}

#[test]
fn h_a_later_ledger_failure_does_not_hide_the_pending_send() {
    let h = Harness::with_trip();
    lose_replies(&h);
    assert_unconfirmed(&h.export_one(add_to("Trip"), "a.jpg", b"x", "u1"));
    *h.ledger.copies_err.lock().unwrap() = Some("disk I/O error".into());
    for options in [add_to("Trip"), update()] {
        assert_unconfirmed(&h.export_one(options, "a.jpg", b"x", "u1"));
    }
    h.host.finish().unwrap();
}

#[test]
fn a_photo_goes_to_one_gallery_at_a_time() {
    let h = Harness::with_trip();
    let mut other = album_at("/api/v2/album/OTHER");
    other.name = "Other".into();
    h.smug.set_albums(vec![album_at(TRIP), other]);
    lose_replies(&h);
    for (delivery, gallery) in [("1", "Trip"), ("2", "Other")] {
        h.begin_as(delivery, add_to(gallery));
    }
    for delivery in ["1", "2"] {
        h.file_bytes(delivery, 0, "a.jpg", b"x", "u1");
    }
    for delivery in ["1", "2"] {
        assert_unconfirmed(&h.end_as(delivery, 1)[0]);
    }
    assert_eq!(uploads(&h), 1);
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn an_update_reads_pending_sends_again_before_it_reports_success() {
    let h = Harness::with_trip();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    let ledger = h.ledger.clone();
    h.smug.on_held(move |_, _| {
        ledger.pending_upload("u1", "/api/v2/album/B", "b.jpg", "0123");
        Ok(Held {
            md5: md5_bytes(b"same"),
            processing: false,
        })
    });
    assert_unconfirmed(&h.export_one(update(), "a.jpg", b"same", "u1"));
    h.host.finish().unwrap();
}

#[test]
fn a_declined_send_that_cannot_be_abandoned_is_unconfirmed() {
    let h = Harness::with_trip();
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Refused("too big".into())));
    *h.ledger.abandon_err.lock().unwrap() = Some("disk full".into());
    assert_unconfirmed(&h.export_one(add_to("Trip"), "a.jpg", b"x", "u1"));
    assert_eq!(h.ledger.unsettled_list().len(), 1);
    h.host.finish().unwrap();
}

#[test]
fn leftover_copies_go_only_when_nobody_uses_them() {
    let h = Harness::with_trip();
    let folder = h.data_dir.path().join("sending");
    let stale = folder.join("stale");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("old.jpg"), b"old").unwrap();

    let (entered_tx, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    h.smug.on_upload(move |_, path, _| {
        entered_tx.send(path.to_path_buf()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"x");
        Ok(image("NEW"))
    });

    // Another process holds lock -> stale dir stays.
    let lock = std::fs::File::create(h.data_dir.path().join("smugmug.lock")).unwrap();
    lock.try_lock().unwrap();
    h.begin_as("1", add_to("Trip"));
    assert!(stale.exists());
    lock.unlock().unwrap();
    h.begin_as("2", add_to("Trip"));
    assert!(!stale.exists());

    // Another delivery in flight -> active copy stays.
    h.file_bytes("2", 0, "a.jpg", b"x", "u1");
    let sent = entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(sent.starts_with(&folder), "{sent:?}");
    h.begin_as("3", add_to("Trip"));
    assert!(sent.exists());
    release.send(()).unwrap();
    assert_eq!(h.end_as("2", 1)[0].result, Sent::Sent);
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
    h.host.finish().unwrap();
}

#[test]
fn nothing_is_uploaded_beside_an_image_that_cannot_be_compared_yet() {
    for processing in [true, false] {
        let h = Harness::with_trip();
        h.smug.on_album_images(move |_, _| {
            let mut other = found("OTHER", b"");
            other.md5.clear();
            other.processing = processing;
            Ok(vec![other])
        });
        let result = h.export_one(add_to("Trip"), "a.jpg", b"x", "u1");
        assert_eq!(result.result, Sent::Failed, "processing={processing}");
        assert!(file_msg(&result).contains("nothing was sent"), "{result:?}");
        assert_eq!(uploads(&h), 0);
        assert!(h.ledger.unsettled_list().is_empty());
        h.host.finish().unwrap();
    }
}

#[test]
fn signing_out_midway_does_not_count_galleries_for_photos_never_tried() {
    let h = Harness::with_trip();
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
    h.begin_as("1", update());
    h.file_bytes("1", 0, "a.jpg", b"a", "u1");
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.ledger.abandoned_ids.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    h.file_bytes("1", 1, "b.jpg", b"b", "u2");
    let files = h.end_as("1", 2);
    assert!(file_msg(&files[0]).starts_with("updated 1 of 2 galleries"));
    assert!(file_msg(&files[1]).contains("expired"), "{files:?}");
    assert!(!file_msg(&files[1]).contains("updated"), "{files:?}");
    h.host.finish().unwrap();
}

#[test]
fn the_export_itself_says_when_a_file_is_unconfirmed() {
    let h = Harness::with_trip();
    h.smug
        .on_upload(|_, path, _| match path.ends_with("a.jpg") {
            true => Err(SmugError::Uncertain("reply lost".into())),
            false => Ok(image("NEW")),
        });
    h.begin_as("1", add_to("Trip"));
    h.file_bytes("1", 0, "a.jpg", b"a", "u1");
    h.file_bytes("1", 1, "b.jpg", b"b", "u2");
    let ended: ExportEnded =
        serde_json::from_value(h.host.request(end_req("1", 2, false)).unwrap()).unwrap();
    let says = ended.message.unwrap();
    assert!(says.starts_with("unconfirmed, see Preferences"), "{says}");
    assert!(says.ends_with("1 of 2 files"), "{says}");
    h.host.finish().unwrap();
}

#[test]
fn each_way_a_photo_reaches_smugmug_notes_the_export() {
    let h = Harness::with_trip();
    h.export_one(add_to("Trip"), "a.jpg", b"new", "u1");
    assert!(export_noted(&h));
    h.host.finish().unwrap();

    for bytes in [b"edited".as_slice(), b"original-on-smugmug"] {
        let h = Harness::with_trip();
        h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
        assert!(!export_noted(&h));
        let result = h.export_one(update(), "a.jpg", bytes, "u1");
        assert_eq!(result.result, Sent::Sent, "{result:?}");
        assert!(export_noted(&h));
        h.host.finish().unwrap();
    }
}

#[test]
fn a_failed_update_leaves_the_photo_listed_as_edited() {
    let h = Harness::with_trip();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    h.smug
        .on_replace(|_, _, _| Err(SmugError::Refused("no".into())));
    let result = h.export_one(update(), "a.jpg", b"edited", "u1");
    assert_eq!(result.result, Sent::Failed);
    assert!(!export_noted(&h));
    h.host.finish().unwrap();
}

#[test]
fn export_queued_behind_slow_export_keeps_earlier_timestamp() {
    const LATELY: &str = "datetime('now', '-3 seconds')";
    for (case, first_succeeds) in [
        ("after_succeeded_export", true),
        ("after_failed_export", false),
    ] {
        let h = Harness::with_trip();
        h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
        let reply = if first_succeeds {
            Ok(vec![album_at(TRIP)])
        } else {
            Err(SmugError::Unreachable("down".into()))
        };
        h.smug.on_albums(move |_| {
            std::thread::sleep(Duration::from_millis(3100));
            reply.clone()
        });
        let req = begin_req("one", h.export_dir.path(), 1, add_to("Trip"));
        if first_succeeds {
            h.host.request(req).unwrap();
            h.file_bytes("one", 0, "other.jpg", b"other", "u2");
            h.end_as("one", 1);
        } else {
            h.host.request(req).unwrap_err();
        }
        h.export_one(update(), "a.jpg", b"edited", "u1");
        assert!(export_noted(&h), "case {case}");
        assert!(listed_as_edited(&h, LATELY), "case {case}");
        h.host.finish().unwrap();
    }
}

#[test]
fn a_file_older_than_its_export_notes_nothing() {
    let h = Harness::with_trip();
    h.ledger.add_copy(copy("u1", TRIP, "IMG1"));
    h.begin_as("one", update());
    let path = h.export_dir.path().join("a.jpg");
    std::fs::write(&path, b"edited").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    h.host
        .request(file_req("one", 0, &path, Some("u1")))
        .unwrap();
    assert_eq!(h.end_as("one", 1)[0].result, Sent::Sent);
    assert!(!export_noted(&h));
    h.host.finish().unwrap();
}

#[test]
fn an_export_is_as_old_as_what_may_have_held_it_back() {
    use crate::delivery::taken_after;
    let ago = Duration::from_secs;
    assert_eq!(taken_after(1000, 0, None), 998);
    assert_eq!(taken_after(1000, 995, None), 993);
    assert_eq!(taken_after(1000, 0, Some((400, ago(4)))), 400);
    assert_eq!(taken_after(1000, 0, Some((400, ago(60)))), 998);
}

#[test]
fn older_export_leaves_newer_file_alone() {
    for case in [
        "add_to_gallery_upload",
        "update_published_already_there",
        "sync_future_edit_already_there",
        "sync_fresh_edit_already_there",
        "sync_replaced_by_newer",
    ] {
        let (h, app) = synced();
        let (options, uuid, expected_sends) = match case {
            "add_to_gallery_upload" => {
                h.smug.on_held(|_, _| {
                    Ok(Held {
                        md5: md5_bytes(b"newer.jpg"),
                        processing: false,
                    })
                });
                (add_to("Trip"), "u3", 1)
            }
            "update_published_already_there" => {
                h.smug.on_held(|_, _| {
                    Ok(Held {
                        md5: md5_bytes(b"newer.jpg"),
                        processing: false,
                    })
                });
                (update(), "u1", 0)
            }
            "sync_future_edit_already_there" => {
                app.sql("UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
                h.smug.on_held(|_, _| {
                    Ok(Held {
                        md5: md5_bytes(b"newer.jpg"),
                        processing: false,
                    })
                });
                (json!({"action": "Sync galleries"}), "u1", 0)
            }
            "sync_fresh_edit_already_there" => {
                app.sql("UPDATE photos SET edited_at=datetime('now') WHERE id=1;");
                h.ledger
                    .store
                    .note_exported("u1", "/api/v2/image/K1", 1)
                    .unwrap();
                h.smug.on_held(|_, _| {
                    Ok(Held {
                        md5: md5_bytes(b"newer.jpg"),
                        processing: false,
                    })
                });
                (json!({"action": "Sync galleries"}), "u1", 0)
            }
            "sync_replaced_by_newer" => {
                app.sql("UPDATE photos SET edited_at='2020-01-01 00:00:00' WHERE id=1;");
                h.ledger
                    .store
                    .note_exported("u1", "/api/v2/image/K1", 1)
                    .unwrap();
                refresh(&*app, &*h.ledger).unwrap();
                (json!({"action": "Sync galleries"}), "u1", 1)
            }
            _ => unreachable!(),
        };

        let last = Arc::new(Mutex::new(b"old".to_vec()));
        if case == "sync_replaced_by_newer" {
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
        }

        for d in ["older", "newer"] {
            h.host
                .request(begin_req(d, h.export_dir.path(), 1, options.clone()))
                .unwrap();
        }
        for d in ["newer", "older"] {
            let f = h.write_export(&format!("{d}.jpg"));
            h.host.request(file_req(d, 0, &f, Some(uuid))).unwrap();
            h.host.request(end_req(d, 1, false)).unwrap();
            if case == "sync_replaced_by_newer" && d == "newer" {
                h.host.wait_for(|r| count_panel_updates(r) >= 1);
                assert_eq!(app.tree()[EDITED], Vec::<i64>::new(), "case {case}");
            }
        }
        assert_eq!(
            sends(&h).len(),
            expected_sends,
            "case {case}: {:?}",
            sends(&h)
        );
        if case == "sync_replaced_by_newer" {
            assert_eq!(*last.lock().unwrap(), b"newer.jpg", "case {case}");
        }
        h.host.finish().unwrap();
    }
}

#[test]
fn an_older_export_leaves_an_upload_the_person_confirmed_alone() {
    let (h, _app) = synced();
    for d in ["older", "newer"] {
        h.host
            .request(begin_req(d, h.export_dir.path(), 1, add_to("Trip")))
            .unwrap();
    }
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("lost".into())));
    h.smug.on_find(|_, _, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/ARRIVED".into(),
                url: None,
            },
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
            name: "newer.jpg".into(),
        }])
    });
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"newer.jpg"),
            processing: false,
        })
    });

    let f = h.write_export("newer.jpg");
    h.host
        .request(file_req("newer", 0, &f, Some("u3")))
        .unwrap();
    h.host.request(end_req("newer", 1, false)).unwrap();
    let id = h.ledger.unsettled().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.click_and_wait(&format!("look-send-{id}"));
    h.click_and_wait(&format!("record-send-{id}-ARRIVED"));
    assert_eq!(
        h.ledger.copies_of("u3").unwrap()[0].image,
        "/api/v2/image/ARRIVED"
    );

    let f = h.write_export("older.jpg");
    h.host
        .request(file_req("older", 0, &f, Some("u3")))
        .unwrap();
    h.host.request(end_req("older", 1, false)).unwrap();
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
    h.host.finish().unwrap();
}

#[test]
fn a_replacement_isnt_sent_if_another_image_has_the_file() {
    let (h, _app) = synced();
    h.smug.on_album_images(|_, _| {
        Ok(vec![FoundImage {
            image: RemoteImage {
                uri: "/api/v2/image/Other".into(),
                url: None,
            },
            md5: md5_bytes(b"1.jpg"),
            processing: false,
            name: "other.jpg".into(),
        }])
    });
    h.begin(1, add_to("Trip")).unwrap();
    h.file(0, "1.jpg", Some("u1")).unwrap();
    let result = h.end(1, false).unwrap();
    assert!(
        sends(&h).is_empty(),
        "{:?} {result:?} {:?}",
        sends(&h),
        h.log.snapshot()
    );
    h.host.finish().unwrap();
}

#[test]
fn a_send_settled_late_still_counts_as_there() {
    let (h, app) = synced();
    let pending = h
        .ledger
        .pending_upload("u3", TRIP, "3.jpg", &md5_bytes(b"4.jpg"));
    let db = rusqlite::Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    db.execute(
        "UPDATE sends SET started=started-3601 WHERE id=?1",
        [pending.id],
    )
    .unwrap();
    h.ledger
        .store
        .finish_upload(
            pending.id,
            &RemoteImage {
                uri: "/api/v2/image/K3".into(),
                url: None,
            },
        )
        .unwrap();
    put(&app, "Trip", 4);
    let result = sync(&h, &[4]);
    assert!(sends(&h).is_empty(), "{:?} {result:?}", sends(&h));
    h.host.finish().unwrap();
}

#[test]
fn bytes_just_uploaded_arent_put_in_another_photos_place() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    app.sql("UPDATE photos SET edited_at='2030-01-01 00:00:00' WHERE id=1;");
    h.begin(2, json!({"action": "Sync galleries"})).unwrap();
    let f = h.write_export("3.jpg");
    h.host.request(file_req("1", 0, &f, Some("u3"))).unwrap();
    let start = Instant::now();
    while h.ledger.copies_of("u3").unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::yield_now();
    }
    h.file_bytes("1", 1, "1.jpg", b"3.jpg", "u1");
    let result = h.end(2, false).unwrap();
    assert_eq!(sends(&h).len(), 1, "{:?} {result:?}", sends(&h));
    h.host.finish().unwrap();
}

#[test]
fn the_same_bytes_arent_sent_twice_while_the_listing_is_behind() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Trip", 4);
    for (i, id) in [3, 4].into_iter().enumerate() {
        h.begin(1, json!({"action": "Sync galleries"})).unwrap();
        h.file_bytes(
            "1",
            0,
            &format!("{id}.jpg"),
            b"identical",
            &format!("u{id}"),
        );
        h.end(1, false).unwrap();
        h.host.wait_for(|r| count_panel_updates(r) > i);
    }
    assert_eq!(sends(&h).len(), 1, "{:?}", sends(&h));
    h.host.finish().unwrap();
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
    let add = json!({"action": "Add to gallery", "gallery": "New", "create-gallery": true});
    for (id, created) in [("a", true), ("b", false)] {
        let begun = h
            .host
            .request(begin_req(id, h.export_dir.path(), 1, add.clone()));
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
    let opts = json!({"action": "Add to gallery", "gallery": "New", "create-gallery": true});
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
fn nothing_is_added_to_another_members_gallery() {
    let (h, _app) = synced();
    h.ledger.claim_owner("other").unwrap();
    for action in ["Add to gallery", "Update published", "Sync galleries"] {
        let err = h.begin(1, json!({"action": action, "gallery": "Trip"}));
        assert!(
            err.unwrap_err().message.contains("belong to other"),
            "action={action}"
        );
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
fn an_export_that_never_started_claims_no_account() {
    let h = Harness::new();
    assert!(h.begin(1, json!({"action": "Sync galleries"})).is_err());
    assert_eq!(h.ledger.claim_owner("intended").unwrap(), "intended");
}

#[test]
fn transient_record_read_error_fails_only_that_file_not_as_sign_in() {
    // 1. Transient owner() read error during Add to gallery fails only file 0,
    // writes no claim, uploads nothing for file 0, and lets file 1 succeed.
    let h = Harness::with_trip();
    let calls = Arc::new(AtomicUsize::new(0));
    let (failed_tx, failed_rx) = mpsc::channel();
    let failed_tx = Mutex::new(Some(failed_tx));
    let calls_c = calls.clone();
    h.ledger.on_owner(move || {
        let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 2 {
            if let Some(tx) = failed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            return Err("sqlite busy".into());
        }
        Ok(Some("nicky".into()))
    });

    h.begin(2, add_to("Trip")).unwrap();
    h.file(0, "one.jpg", Some("u1")).unwrap();
    failed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Wait briefly so worker finishes recording file 0 before file 1 enters the queue.
    std::thread::sleep(Duration::from_millis(30));
    h.file(1, "two.jpg", Some("u2")).unwrap();
    let ended = h.end(2, false).unwrap();

    assert_eq!(uploads(&h), 1, "only file 1 should upload");
    assert!(h.ledger.unsettled_list().is_empty());
    assert!(h.ledger.copies_of("u1").unwrap().is_empty());
    assert_eq!(h.ledger.copies_of("u2").unwrap().len(), 1);
    let r0 = ended.files.iter().find(|f| f.index == 0).unwrap();
    assert_eq!(r0.result, Sent::Failed);
    let msg0 = file_msg(r0).to_ascii_lowercase();
    assert!(
        msg0.contains("record") && msg0.contains("sqlite busy"),
        "expected record read error, got: {msg0}"
    );
    assert!(
        !msg0.contains("sign in") && !msg0.contains("sign-in"),
        "must not report record read error as sign-in: {msg0}"
    );
    assert!(
        ended
            .files
            .iter()
            .find(|f| f.index == 1)
            .is_none_or(|f| f.result == Sent::Sent),
        "file 1 should succeed: {:?}",
        ended.files
    );
    h.host.finish().unwrap();

    // 2. Transient owner() read error during Sync gallery creation fails only that photo,
    // does not report a sign-in error, and lets the next photo create and upload.
    let (h2, app2) = synced();
    collection(&app2, "collection", "Meadow", "SmugMug");
    put(&app2, "Meadow", 3);
    put(&app2, "Meadow", 4);
    refresh(&*app2, &*h2.ledger).unwrap();
    let calls2 = Arc::new(AtomicUsize::new(0));
    let (failed_tx2, failed_rx2) = mpsc::channel();
    let failed_tx2 = Mutex::new(Some(failed_tx2));
    let calls2_c = calls2.clone();
    h2.ledger.on_owner(move || {
        let n = calls2_c.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 2 {
            if let Some(tx) = failed_tx2.lock().unwrap().take() {
                let _ = tx.send(());
            }
            return Err("sqlite busy".into());
        }
        Ok(Some("nicky".into()))
    });

    h2.begin(2, json!({"action": "Sync galleries"})).unwrap();
    h2.file(0, "3.jpg", Some("u3")).unwrap();
    failed_rx2.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    h2.file(1, "4.jpg", Some("u4")).unwrap();
    let ended2 = h2.end(2, false).unwrap();

    let r0 = ended2.files.iter().find(|f| f.index == 0).unwrap();
    assert_eq!(r0.result, Sent::Failed);
    let msg0 = file_msg(r0).to_ascii_lowercase();
    assert!(
        msg0.contains("record") && msg0.contains("sqlite busy"),
        "expected record read error in gallery_of, got: {msg0}"
    );
    assert!(
        !msg0.contains("sign in") && !msg0.contains("sign-in"),
        "must not report gallery_of record read error as sign-in: {msg0}"
    );
    assert!(
        ended2
            .files
            .iter()
            .find(|f| f.index == 1)
            .is_none_or(|f| f.result == Sent::Sent),
        "photo 4 should still succeed: {:?}",
        ended2.files
    );
    assert_eq!(h2.smug.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(uploads(&h2), 1);
    assert!(h2.ledger.unsettled_list().is_empty());
    h2.host.finish().unwrap();

    // 3. Record read error during Add to gallery's create_top_gallery reports Unavailable,
    // not NeedsSetup / sign-in.
    let h3 = Harness::new();
    let calls3 = Arc::new(AtomicUsize::new(0));
    let calls3_c = calls3.clone();
    h3.ledger.on_owner(move || {
        let n = calls3_c.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 2 {
            return Err("sqlite busy".into());
        }
        Ok(Some("nicky".into()))
    });
    let err = h3
        .begin(
            1,
            json!({"action": "Add to gallery", "gallery": "Canyon", "create-gallery": true}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unavailable, "{err:?}");
    let msg = err.message.to_ascii_lowercase();
    assert!(
        msg.contains("record") && msg.contains("sqlite busy"),
        "{msg}"
    );
    assert!(
        !msg.contains("sign in") && !msg.contains("sign-in"),
        "{msg}"
    );
    assert_eq!(h3.smug.create_calls.load(Ordering::SeqCst), 0);
    h3.host.finish().unwrap();

    // 4. An actual wrong-owner mismatch during a send still halts the whole export.
    let h4 = Harness::with_trip();
    let calls4 = Arc::new(AtomicUsize::new(0));
    let (mismatch_tx, mismatch_rx) = mpsc::channel();
    let mismatch_tx = Mutex::new(Some(mismatch_tx));
    let calls4_c = calls4.clone();
    h4.ledger.on_owner(move || {
        let n = calls4_c.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            Ok(None)
        } else {
            if let Some(tx) = mismatch_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Ok(Some("other".into()))
        }
    });
    h4.begin(2, add_to("Trip")).unwrap();
    h4.file(0, "one.jpg", Some("u1")).unwrap();
    mismatch_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    h4.file(1, "two.jpg", Some("u2")).unwrap();
    let ended4 = h4.end(2, false).unwrap();
    assert_eq!(uploads(&h4), 0);
    assert_eq!(ended4.files.len(), 2);
    for f in &ended4.files {
        assert_eq!(f.result, Sent::Failed);
        assert!(file_msg(f).contains("belong to other"), "{f:?}");
    }
    // Because export halted on file 0, file 1 didn't even call owner() a 3rd time.
    assert_eq!(calls4.load(Ordering::SeqCst), 2);
    h4.host.finish().unwrap();
}

#[test]
fn add_to_gallery_matches_urls_with_any_scheme_case() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/M1".into(),
        name: "Meadow".into(),
        url: "https://example.smugmug.com/2025/Meadow".into(),
    }]);

    for (i, pasted) in [
        "Https://example.smugmug.com/2025/Meadow",
        "hTtPs://EXAMPLE.smugmug.com/2025/Meadow/",
        "Http://example.smugmug.com/2025/Meadow",
        "HTTP://example.smugmug.com/2025/Meadow",
    ]
    .into_iter()
    .enumerate()
    {
        let delivery = format!("case-{i}");
        h.host
            .request(begin_req(&delivery, h.export_dir.path(), 0, add_to(pasted)))
            .unwrap_or_else(|e| panic!("failed to match {pasted}: {e:?}"));
        let ended = h.host.request(end_req(&delivery, 0, false)).unwrap();
        let ended: ExportEnded = serde_json::from_value(ended).unwrap();
        assert!(ended.files.is_empty());
    }

    // Path case still matters, and non-HTTP schemes are not matched.
    let err = h
        .begin(1, add_to("Https://example.smugmug.com/2025/meadow"))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("no gallery found at"), "{err:?}");
    assert_eq!(h.smug.create_calls.load(Ordering::SeqCst), 0);
    h.host.finish().unwrap();
}
