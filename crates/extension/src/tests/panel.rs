//! Manifest, Preferences panel, sign-in races, import UI, unconfirmed sends/creations UI,
//! panel account ownership checks, and panel secret redaction.
use super::collections::TRIP;
use super::sync::{collection, put, synced, take};
use super::*;
use crate::collections::{Refreshed, Unlinked, find_unlinked, refresh};
use std::sync::mpsc;

fn click_send(h: &Harness, verb: &str, id: i64, suffix: &str) -> Vec<Control> {
    h.click_and_wait(&format!("{verb}-send-{id}{suffix}"))
}

#[test]
fn manifest_parses_and_matches_program() {
    let manifest = Manifest::parse(include_str!("../../../../rawmakase-extension.toml")).unwrap();
    assert_eq!(manifest.extension.id, "dev.nickysemenza.smugmug");
    assert_eq!(manifest.extension.name, "SmugMug");
    assert_eq!(manifest.extension.api, 6);
    assert!(manifest.access.network);
    assert_eq!(manifest.access.files, Files::Any);

    let program = manifest.program.as_ref().unwrap();
    assert_eq!(program.path, "rawmakase-smugmug");
    assert_eq!(program.start, Start::OnDemand);

    assert_eq!(manifest.settings.len(), 2);
    assert_eq!(manifest.settings[0].id, "api-key");
    assert_eq!(manifest.settings[0].control, SettingControl::Text);
    assert_eq!(manifest.settings[1].id, "api-secret");
    assert_eq!(manifest.settings[1].control, SettingControl::Secret);

    assert_eq!(manifest.export_destinations.len(), 1);
    let dest = &manifest.export_destinations[0];
    assert_eq!(dest.id, DESTINATION_ID);
    assert_eq!(dest.options.len(), 4);
    assert_eq!(dest.options[0].id, "action");
    assert_eq!(
        dest.options[0].control,
        SettingControl::Segmented(vec![
            "Sync galleries".into(),
            "Update published".into(),
            "Add to gallery".into()
        ])
    );
    assert_eq!(dest.options[0].default, json!("Sync galleries"));
    assert_eq!(dest.options[1].id, "gallery");
    assert_eq!(dest.options[1].control, SettingControl::Text);
    assert_eq!(
        dest.options[1].visible_when.as_ref().unwrap().equals,
        json!("Add to gallery")
    );
    assert_eq!(dest.options[2].id, "create-gallery");
    assert_eq!(dest.options[2].control, SettingControl::Toggle);
    assert_eq!(dest.options[2].default, json!(false));
    assert_eq!(
        dest.options[2].visible_when.as_ref().unwrap().equals,
        json!("Add to gallery")
    );
    assert_eq!(dest.options[3].id, "delete-local");
    assert_eq!(dest.options[3].control, SettingControl::Toggle);
    assert_eq!(dest.options[3].default, json!(false));
    assert!(dest.options[3].visible_when.is_none());

    assert_eq!(manifest.panels.len(), 1);
    assert_eq!(manifest.panels[0].id, PANEL_ID);
    assert_eq!(manifest.panels[0].place, PanelPlace::Preferences);

    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log);
    let sign_in = FakeSignIn::new(None);
    let ext = crate::extension(
        move |_, _| Ok(smug.clone() as Arc<dyn SmugMug>),
        move |_| Ok(ledger.clone() as Arc<dyn Ledger>),
        sign_in,
    );
    let host = MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
    let mut got = host.hello().unwrap().implements;
    got.sort();
    let mut want = manifest.contributions();
    want.sort();
    assert_eq!(got, want);
    host.finish().unwrap();
}

#[test]
fn point6_stale_sign_in_never_saves_after_cancel_sign_out_or_newer_sign_in() {
    let wait_flag = |flag: &(Mutex<bool>, Condvar)| {
        let mut ready = flag.0.lock().unwrap();
        while !*ready {
            ready = flag
                .1
                .wait_timeout(ready, Duration::from_secs(5))
                .unwrap()
                .0;
        }
    };
    let set_flag = |flag: &(Mutex<bool>, Condvar)| {
        *flag.0.lock().unwrap() = true;
        flag.1.notify_all();
    };

    // Case 1: Cancel + newer sign-in supersedes in-flight sign-in.
    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log.clone());
    let sign_in = FakeSignIn::new(None);
    let saved = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempt = Arc::new(AtomicUsize::new(0));
    let gate1 = Arc::new((Mutex::new(false), Condvar::new()));
    let started1 = Arc::new((Mutex::new(false), Condvar::new()));

    let (saved_c, attempt_c, gate1_c, started1_c) = (
        saved.clone(),
        attempt.clone(),
        gate1.clone(),
        started1.clone(),
    );
    sign_in.on_start(move |_, _| {
        let n = attempt_c.fetch_add(1, Ordering::SeqCst) + 1;
        let saved_inner = saved_c.clone();
        if n == 1 {
            let (g, s) = (gate1_c.clone(), started1_c.clone());
            Ok(PendingSignIn::new(
                "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=old",
                move |_stop| {
                    *s.0.lock().unwrap() = true;
                    s.1.notify_all();
                    let mut go = g.0.lock().unwrap();
                    while !*go {
                        go = g.1.wait_timeout(go, Duration::from_secs(5)).unwrap().0;
                    }
                    Ok(CompletedSignIn::new("old-user", move || {
                        saved_inner.lock().unwrap().push("old-user".into());
                        Ok(())
                    }))
                },
            ))
        } else {
            Ok(PendingSignIn::new(
                "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=new",
                move |_stop| {
                    Ok(CompletedSignIn::new("new-user", move || {
                        saved_inner.lock().unwrap().push("new-user".into());
                        Ok(())
                    }))
                },
            ))
        }
    });

    let h = Harness::from_parts(default_settings(), log, smug, ledger, sign_in);
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "sign-in").unwrap();
    wait_flag(&started1);
    h.host.click(PANEL_ID, "cancel-sign-in").unwrap();
    h.host.click(PANEL_ID, "sign-in").unwrap();
    h.host.wait_for(|r| count_panel_updates(r) >= 1);
    set_flag(&gate1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        *saved.lock().unwrap(),
        vec!["new-user"],
        "cancelled/superseded sign-in must NEVER invoke keep()"
    );
    assert_eq!(
        *h.opened_urls.lock().unwrap(),
        vec![
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=old",
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=new",
        ]
    );
    h.host.finish().unwrap();

    // Case 2: Sign-out prevents an in-flight sign-in from saving.
    let log2 = Arc::new(CallLog::default());
    let smug2 = FakeSmug::new(log2.clone());
    let ledger2 = FakeLedger::new(log2.clone());
    let sign_in2 = FakeSignIn::new(None);
    let saved2 = Arc::new(AtomicBool::new(false));
    let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
    let started2 = Arc::new((Mutex::new(false), Condvar::new()));
    let (saved2_c, gate2_c, started2_c) = (saved2.clone(), gate2.clone(), started2.clone());
    sign_in2.on_start(move |_, _| {
        let (s_flag, g, st) = (saved2_c.clone(), gate2_c.clone(), started2_c.clone());
        Ok(PendingSignIn::new(
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=race",
            move |_stop| {
                *st.0.lock().unwrap() = true;
                st.1.notify_all();
                let mut go = g.0.lock().unwrap();
                while !*go {
                    go = g.1.wait_timeout(go, Duration::from_secs(5)).unwrap().0;
                }
                Ok(CompletedSignIn::new("racer", move || {
                    s_flag.store(true, Ordering::SeqCst);
                    Ok(())
                }))
            },
        ))
    });
    let h2 = Harness::from_parts(default_settings(), log2, smug2, ledger2, sign_in2);
    h2.host.open_panel(PANEL_ID).unwrap();
    h2.host.click(PANEL_ID, "sign-in").unwrap();
    wait_flag(&started2);
    h2.host.click(PANEL_ID, "sign-out").unwrap();
    set_flag(&gate2);
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !saved2.load(Ordering::SeqCst),
        "sign-out must prevent an in-flight sign-in from calling keep()"
    );
    assert_eq!(h2.sign_in.sign_out_calls.load(Ordering::SeqCst), 1);
    h2.host.finish().unwrap();
}

#[test]
fn point7_panel_import_plan_missing_plan_changed_and_unconfirmed_sends() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/I1".into(),
        url: None,
    });
    let id = h
        .ledger
        .pending_replacement("u1", "/api/v2/image/I1", b"old", "newmd5")
        .id;
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: "newmd5".into(),
            processing: false,
        })
    });

    let plan_changed = Arc::new(AtomicBool::new(true));
    let plan_changed_c = plan_changed.clone();
    h.ledger.on_import(move |_lr, _rm, approved| {
        if let Some(plan) = approved {
            assert_eq!(plan, "plan-hash-abc");
            if plan_changed_c.load(Ordering::SeqCst) {
                return Err("import plan changed since preview (expected plan-hash-abc, got other); run preview again before applying".into());
            }
        }
        Ok(MatchReport {
            published: 12,
            matched: 10,
            photos: 8,
            galleries: 2,
            other_services: 1,
            already_known: 2,
            missing: 3,
            problems: vec!["IMG_0099.CR3: not found".into()],
            plan: "plan-hash-abc".into(),
        })
    });

    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(has_section(&controls, "Unconfirmed sends"));

    h.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/one.lrcat"))
        .unwrap();
    h.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/one.rawmakase"))
        .unwrap();
    let updated = h.click_and_wait("check");
    assert!(
        find_control(&updated, "import").unwrap().disabled,
        "Import must be blocked by unconfirmed sends"
    );
    let shown = texts(&updated);
    assert!(shown.contains("10"), "matched: {shown}");
    assert!(
        shown.contains('3') && shown.to_ascii_lowercase().contains("missing"),
        "missing count: {shown}"
    );
    assert!(shown.contains("IMG_0099.CR3"), "problems: {shown}");
    assert!(
        shown.to_ascii_lowercase().contains("unconfirmed"),
        "blocked reason: {shown}"
    );

    click_send(&h, "look", id, "");
    let updated = click_send(&h, "replaced", id, "");
    assert!(!has_section(&updated, "Unconfirmed sends"));
    assert!(!find_control(&updated, "import").unwrap().disabled);

    // Import when plan changed -> says so and disables Import until re-checked.
    let updated = h.click_and_wait("import");
    assert!(find_control(&updated, "import").unwrap().disabled);
    let shown = texts(&updated);
    assert!(
        shown.to_ascii_lowercase().contains("changed") && shown.contains("Check"),
        "{shown}"
    );

    // Re-check and Import cleanly -> passes exact plan string.
    plan_changed.store(false, Ordering::SeqCst);
    h.click_and_wait("check");
    h.click_and_wait("import");
    let calls = h.ledger.import_calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().2.as_deref(), Some("plan-hash-abc"));
    h.host.finish().unwrap();
}

#[test]
fn unreadable_pending_sends_show_unknown_and_block_import() {
    let h = Harness::new();
    *h.ledger.unsettled_err.lock().unwrap() = Some("database is locked".into());
    h.ledger.on_import(|_, _, _| {
        Ok(MatchReport {
            published: 5,
            matched: 5,
            photos: 5,
            galleries: 1,
            plan: "p1".into(),
            ..Default::default()
        })
    });

    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(has_section(&controls, "Unconfirmed sends"));
    let joined = texts(&controls).to_ascii_lowercase();
    assert!(
        joined.contains("unknown") || joined.contains("couldn't read"),
        "{joined}"
    );

    h.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/a.lrcat"))
        .unwrap();
    h.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/a.rawmakase"))
        .unwrap();
    let updated = h.click_and_wait("check");
    assert!(
        find_control(&updated, "import").unwrap().disabled,
        "unreadable pending count MUST block Import"
    );
    h.host.finish().unwrap();
}

#[test]
fn r2_point1_other_process_and_sends_in_flight_hold_up_the_panel() {
    let h = Harness::with_trip();
    let lock_path = h.data_dir.path().join("smugmug.lock");
    let other_proc = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    other_proc.try_lock().unwrap();

    // Delivery file fails clearly without calling SmugMug.
    h.begin(1, add_to("Trip")).unwrap();
    h.file(0, "locked.jpg", Some("u-locked")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = file_msg(&ended.files[0]).to_ascii_lowercase();
    assert!(
        msg.contains("another") || msg.contains("in use") || msg.contains("lock"),
        "{msg}"
    );

    // Panel look fails clearly without calling smug.find.
    let id = h
        .ledger
        .pending_upload("u-50", TRIP, "x.jpg", &md5_bytes(b"x"))
        .id;
    h.host.open_panel(PANEL_ID).unwrap();
    let updated = click_send(&h, "look", id, "");
    let joined = texts(&updated).to_ascii_lowercase();
    assert!(
        joined.contains("another") || joined.contains("in use") || joined.contains("lock"),
        "{joined}"
    );
    assert!(find_control(&updated, &format!("abandon-send-{id}")).is_none());
    assert!(h.log.snapshot().iter().all(|e| !e.starts_with("smug.find")));

    // Panel Check also fails clearly while another process holds the lock.
    h.host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/a.lrcat"))
        .unwrap();
    h.host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/a.rawmakase"))
        .unwrap();
    let updated = h.click_and_wait("check");
    let joined = texts(&updated).to_ascii_lowercase();
    assert!(
        joined.contains("another") || joined.contains("in use") || joined.contains("lock"),
        "{joined}"
    );

    other_proc.unlock().unwrap();
    drop(other_proc);
    h.host.finish().unwrap();

    // A look at a send still in flight waits for its reply, then finds it settled.
    let h2 = Harness::with_trip();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    h2.smug.on_upload(move |_, _, _| {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        Ok(RemoteImage {
            uri: "/api/v2/image/SENT".into(),
            url: None,
        })
    });
    h2.begin(1, add_to("Trip")).unwrap();
    h2.file(0, "race.jpg", Some("u-race")).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let id = h2.ledger.unsettled_list()[0].id;
    h2.host.open_panel(PANEL_ID).unwrap();
    h2.host.click(PANEL_ID, &format!("look-send-{id}")).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    release_tx.send(()).unwrap();
    assert_eq!(h2.end(1, false).unwrap().files[0].result, Sent::Sent);
    let rec = h2.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert!(!has_section(
        &latest_panel_update(&rec).unwrap(),
        "Unconfirmed sends"
    ));
    assert!(
        h2.log
            .snapshot()
            .iter()
            .all(|e| !e.starts_with("smug.find"))
    );
    h2.host.finish().unwrap();
}

#[test]
fn the_panel_drops_a_send_that_was_settled_after_it_opened() {
    let h = Harness::with_trip();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    h.smug.on_upload(move |_, _, _| {
        entered_tx.send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
        Ok(RemoteImage {
            uri: "/api/v2/image/SENT".into(),
            url: None,
        })
    });
    h.begin(1, add_to("Trip")).unwrap();
    h.file(0, "open.jpg", Some("u-open")).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let shown = h.host.open_panel(PANEL_ID).unwrap();
    assert!(has_section(&shown, "Unconfirmed sends"));
    release_tx.send(()).unwrap();
    assert_eq!(h.end(1, false).unwrap().files[0].result, Sent::Sent);
    let rec = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert!(!has_section(
        &latest_panel_update(&rec).unwrap(),
        "Unconfirmed sends"
    ));
    h.host.finish().unwrap();
}

#[test]
fn r2_point4_panel_lists_unconfirmed_sends_up_to_a_cap() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u0".into(),
        album: "/api/v2/album/ALB0".into(),
        image: "/api/v2/image/IMG0".into(),
        url: Some("https://nicky.smugmug.com/i-IMG0".into()),
    });
    let mut sends =
        vec![
            h.ledger
                .pending_replacement("u0", "/api/v2/image/IMG0", b"old", "newmd5"),
        ];
    for n in 1..12 {
        let (uuid, name) = (format!("u{n}"), format!("photo{n}.jpg"));
        let md5 = md5_bytes(name.as_bytes());
        sends.push(
            h.ledger
                .pending_upload(&uuid, "/api/v2/album/ALB1", &name, &md5),
        );
    }
    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    for (n, sending) in sends.iter().enumerate() {
        assert_eq!(
            find_control(&controls, &format!("look-send-{}", sending.id)).is_some(),
            n < 10,
            "{n}"
        );
        let abandon = format!("abandon-send-{}", sending.id);
        assert!(find_control(&controls, &abandon).is_none());
        h.host.click(PANEL_ID, &abandon).unwrap();
    }
    let joined = texts(&controls);
    for shown in [
        "12 unconfirmed sends",
        "and 2 more",
        "/api/v2/album/ALB0",
        "edit.jpg",
        "https://nicky.smugmug.com/i-IMG0",
        "Trip",
        "photo1.jpg",
        "https://nicky.smugmug.com/Trip",
        &format_time(sends[1].started),
    ] {
        assert!(joined.contains(shown), "{shown} is not in {joined}");
    }
    assert_eq!(h.ledger.unsettled_list().len(), 12);
    h.host.finish().unwrap();
}

#[test]
fn a_look_changes_nothing_and_the_person_picks_the_image() {
    let h = Harness::with_trip();
    lose_replies(&h);
    h.ledger.add_copy(copy("u9", TRIP, "OWNED"));
    h.export_one(add_to("Trip"), "a.jpg", b"x", "u1");
    h.smug.on_find(|_, _, _| {
        let mut listed = ["OWNED", "NEW", "NEW"].map(|k| found(k, b"x")).to_vec();
        listed[2].image.url = None;
        Ok(listed)
    });
    let id = h.ledger.unsettled_list()[0].id;

    h.host.open_panel(PANEL_ID).unwrap();
    let looked = click_send(&h, "look", id, "");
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

    let recorded = click_send(&h, "record", id, "-NEW");
    assert!(!has_section(&recorded, "Unconfirmed sends"));
    assert_eq!(h.ledger.copies_of("u1").unwrap(), [copy("u1", TRIP, "NEW")]);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn a_look_at_a_replacement_says_what_smugmug_holds() {
    let h = Harness::with_trip();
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
    h.export_one(update(), "a.jpg", b"edit", "u1");
    let id = h.ledger.unsettled_list()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    for (bytes, says) in [
        (&b"edit"[..], "holds the new file"),
        (b"someone else's", "holds something else"),
        (b"original-on-smugmug", "holds the file from before"),
    ] {
        *holds.lock().unwrap() = bytes.to_vec();
        let shown = texts(&click_send(&h, "look", id, ""));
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
    let shown = texts(&click_send(&h, "look", id, ""));
    assert!(shown.contains("offline"), "{shown}");
    assert_eq!(h.ledger.unsettled_list().len(), 1);

    click_send(&h, "abandon", id, "");
    assert_eq!(*h.ledger.abandoned_ids.lock().unwrap(), [id]);
    h.smug.on_held(|_, _| {
        Ok(Held {
            md5: md5_bytes(b"original-on-smugmug"),
            processing: false,
        })
    });
    h.export_one(update(), "a.jpg", b"edit", "u1");
    assert_eq!(h.smug.replace_calls.load(Ordering::SeqCst), 2);
    let id = h.ledger.unsettled_list()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    click_send(&h, "look", id, "");
    click_send(&h, "replaced", id, "");
    assert_eq!(*h.ledger.finished_ids.lock().unwrap(), [id]);
    assert!(h.ledger.unsettled_list().is_empty());
    h.host.finish().unwrap();
}

#[test]
fn a_pending_replacement_without_a_page_names_its_image() {
    let h = Harness::with_trip();
    let mut there = copy("u1", TRIP, "IMG1");
    there.url = None;
    h.ledger.add_copy(there);
    lose_replies(&h);
    h.export_one(update(), "a.jpg", b"edit", "u1");
    let shown = texts(&h.host.open_panel(PANEL_ID).unwrap());
    assert!(shown.contains("/api/v2/image/IMG1"), "{shown}");
    h.host.finish().unwrap();
}

#[test]
fn nothing_is_imported_while_a_photo_is_being_replaced() {
    let h = Harness::with_trip();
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
    h.host.open_panel(PANEL_ID).unwrap();
    for (control, path) in [
        ("lightroom-catalog", "/tmp/a.lrcat"),
        ("rawmakase-catalog", "/tmp/a.rawmakase"),
    ] {
        h.host.change(PANEL_ID, control, json!(path)).unwrap();
    }
    h.click_and_wait("check");

    h.begin_as("1", update());
    h.file_bytes("1", 0, "a.jpg", b"edit", "u1");
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let shown = texts(&h.click_and_wait("import"));
    assert!(shown.contains("photos are being sent"), "{shown}");
    assert_eq!(h.ledger.import_calls.lock().unwrap().len(), 1);
    release.send(()).unwrap();
    assert_eq!(h.end_as("1", 1)[0].result, Sent::Sent);

    h.click_and_wait("import");
    assert_eq!(h.ledger.import_calls.lock().unwrap().len(), 2);
    h.host.finish().unwrap();
}

#[test]
fn the_panels_button_says_how_it_went_in_the_app_and_the_panel() {
    let h = Harness::new();
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "refresh").unwrap();
    let said = |r: &[Recorded]| {
        r.iter().any(|r| {
            matches!(r, Recorded::Request { method, params, .. }
                if method == "notify" && params.to_string().contains("external control"))
        })
    };
    let recorded = h
        .host
        .wait_for(|r| said(r) && latest_panel_update(r).is_some());
    assert!(texts(&latest_panel_update(&recorded).unwrap()).contains("external control"));
    h.host.finish().unwrap();
}

#[test]
fn the_import_starts_out_with_the_open_catalog() {
    let h = Harness::new();
    let open_in_app = |catalog: &str| {
        let session = json!({"last_path": catalog}).to_string();
        std::fs::write(h.data_dir.path().join("session.json"), session).unwrap();
    };
    let shown =
        |controls: &[Control]| match &find_control(controls, "rawmakase-catalog").unwrap().kind {
            ControlKind::File { value, .. } => value.clone(),
            other => panic!("{other:?}"),
        };
    let reopened = || shown(&h.host.open_panel(PANEL_ID).unwrap());
    let choose = |path: Value| h.host.change(PANEL_ID, "rawmakase-catalog", path).unwrap();

    assert_eq!(reopened(), None);
    open_in_app("/a.rawmakase");
    assert_eq!(reopened().as_deref(), Some("/a.rawmakase"));
    open_in_app("/b.rawmakase");
    assert_eq!(reopened().as_deref(), Some("/b.rawmakase"));
    choose(json!("/mine.rawmakase"));
    assert_eq!(reopened().as_deref(), Some("/mine.rawmakase"));
    choose(Value::Null);
    assert_eq!(reopened().as_deref(), Some("/b.rawmakase"));
    h.host.finish().unwrap();
}

#[test]
fn the_panel_breaks_the_last_refresh_down_even_after_a_restart() {
    let h = Harness::new();
    let many = (0..60).map(|n| (format!("P{n}.NEF"), vec!["Travel › Rome".into()]));
    let photos = (0..12).map(|n| format!("A{n}.NEF")).collect();
    let done = Refreshed {
        edited: many.collect(),
        added: BTreeMap::from([("Best".into(), photos)]),
        blocked: vec!["Taken".into()],
        aside: 3,
        publish: BTreeMap::from([("Lisbon".into(), vec!["L1.NEF".into()])]),
        create: vec!["Lisbon".into()],
        ..Default::default()
    };
    done.save(h.data_dir.path(), &Redactor::default());
    let panel = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&panel).unwrap();
    let shown = serde_json::to_string(&panel).unwrap();
    for text in [
        r"1 photo\nLisbon (new, unlisted): L1.NEF",
        r"60 photos\nP0.NEF: Travel › Rome\n",
        "and 10 more",
        "A9.NEF and 2 more",
        r"1 gallery skipped: something else has the name\nTaken",
        "3 photos",
    ] {
        assert!(shown.contains(text), "{text}: {shown}");
    }
    assert!(!shown.contains("P50.NEF"));
    h.host.finish().unwrap();
}

#[test]
fn many_galleries_to_link_fit_in_the_panel() {
    let h = Harness::new();
    let mut done = Refreshed::default();
    for n in 1..=500 {
        done.unlinked.push(Unlinked {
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
    find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    done.save(h.data_dir.path(), &redactor());
    let cached = std::fs::read_to_string(h.data_dir.path().join("last-refresh.json")).unwrap();
    assert!(!cached.contains("super-secret-value-xyz"));
}

#[test]
fn stored_links_strip_query_secrets_in_panel() {
    for case in ["new_upload", "upgraded_v4_record", "rotated_settings"] {
        let (h, secret) = match case {
            "new_upload" => {
                let h = Harness::new();
                let mut album = album_at(TRIP);
                album.url = "https://example.org/Trip?token=old-fake-secret".into();
                h.ledger
                    .store
                    .begin_upload("u1", &album, "1.jpg", "bytes", 0, "nicky", None)
                    .unwrap();
                (h, "old-fake-secret")
            }
            "upgraded_v4_record" => {
                let h = Harness::with_legacy_ledger(
                    4,
                    "INSERT INTO sends(photo_uuid,kind,album,file_name,file_md5,link,started)
                     VALUES ('u1','upload','/api/v2/album/Trip','1.jpg','bytes','https://example.org/Trip?token=old-fake-secret',123);",
                );
                (h, "old-fake-secret")
            }
            "rotated_settings" => {
                let h = Harness::new();
                let mut a = album_at(TRIP);
                a.url = "https://example.org/Trip?token=super-secret-value-xyz".into();
                h.smug.set_albums(vec![a]);
                h.smug
                    .on_upload(|_, _, _| Err(SmugError::Uncertain("lost".into())));
                h.begin(1, add_to("Trip")).unwrap();
                h.file(0, "3.jpg", Some("u3")).unwrap();
                h.end(1, false).unwrap();
                let other = Harness::from_parts(
                    json!({"api-key": "newKey", "api-secret": "newSecret"}),
                    h.log.clone(),
                    h.smug.clone(),
                    h.ledger.clone(),
                    h.sign_in.clone(),
                );
                (other, "super-secret-value-xyz")
            }
            _ => unreachable!(),
        };
        let shown = texts(&h.host.open_panel(PANEL_ID).unwrap());
        assert!(
            !shown.contains(secret),
            "case {case}: leaked {secret} in {shown}"
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn panel_settling_a_creation_checks_the_signed_in_account() {
    for (case, signed_in, offline, expected_remaining) in [
        ("offline_signed_in_blocks", Some("nicky"), true, 1usize),
        ("wrong_member_blocks", Some("nicky"), false, 1usize),
        ("signed_out_allows", None, true, 0usize),
    ] {
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log.clone());
        smug.offline.store(offline, Ordering::SeqCst);
        let ledger = FakeLedger::new(log.clone());
        let h = Harness::from_parts(
            default_settings(),
            log,
            smug,
            ledger,
            FakeSignIn::new(signed_in),
        );
        h.ledger.claim_owner("other").unwrap();
        h.ledger
            .begin_creation(TOP, "Trip", false, "Trip", "other", None)
            .unwrap();
        let id = h.ledger.unsettled_creations().unwrap()[0].id;
        h.host.open_panel(PANEL_ID).unwrap();
        h.click_and_wait(&format!("not-created-{id}"));
        assert_eq!(
            h.ledger.unsettled_creations().unwrap().len(),
            expected_remaining,
            "case {case}"
        );
        h.host.finish().unwrap();
    }
}

#[test]
fn panel_settling_a_send_checks_the_signed_in_account() {
    for case in ["wrong_member_blocks", "offline_without_known_owner_blocks"] {
        let (h, id) = match case {
            "wrong_member_blocks" => {
                let h = Harness::new();
                h.ledger.claim_owner("other").unwrap();
                let id = h
                    .ledger
                    .pending_upload("u3", TRIP, "3.jpg", &md5_bytes(b"3.jpg"))
                    .id;
                (h, id)
            }
            "offline_without_known_owner_blocks" => {
                let h = Harness::with_legacy_ledger(
                    4,
                    "INSERT INTO sends(photo_uuid,kind,album,file_name,file_md5,started)
                     VALUES ('u1','upload','/api/v2/album/Trip','1.jpg','bytes',123);",
                );
                (h, 1)
            }
            _ => unreachable!(),
        };
        h.host.open_panel(PANEL_ID).unwrap();
        click_send(&h, "look", id, "");
        if case == "offline_without_known_owner_blocks" {
            h.smug.offline.store(true, Ordering::SeqCst);
        }
        click_send(&h, "abandon", id, "");
        assert_eq!(
            h.ledger.unsettled().unwrap().len(),
            1,
            "case {case}: {:?}",
            h.log.snapshot()
        );
        h.host.finish().unwrap();
    }
}

fn section_controls<'a>(controls: &'a [Control], title: &str) -> Option<&'a [Control]> {
    controls.iter().find_map(|c| match &c.kind {
        ControlKind::Section {
            title: t, controls, ..
        } if t == title => Some(controls.as_slice()),
        _ => None,
    })
}

fn has_direct_progress(controls: &[Control]) -> bool {
    controls
        .iter()
        .any(|c| matches!(c.kind, ControlKind::Progress { .. }))
}

fn sync_top_level(controls: &[Control]) -> Vec<Control> {
    controls
        .iter()
        .filter(|c| {
            c.visible_when
                .as_ref()
                .is_some_and(|w| w.control == "page" && w.equals == "sync")
                && !matches!(c.kind, ControlKind::Section { .. })
        })
        .cloned()
        .collect()
}

#[test]
fn sync_page_shows_spinner_and_error_in_the_clicked_section() {
    let (h, app) = synced();
    // Create all Sync page sections at once:
    // 1. An unconfirmed send.
    let send_id = h
        .ledger
        .pending_upload("u3", TRIP, "photo.jpg", &md5_bytes(b"photo.jpg"))
        .id;
    // 2. An unconfirmed gallery creation.
    h.ledger
        .begin_creation(TOP, "Meadow", false, "Meadow", "nicky", None)
        .unwrap();
    let creation_id = h.ledger.unsettled_creations().unwrap()[0].id;
    // 3. A collection doubt (rename Trip and remove its photos so its link is in doubt).
    app.sql("UPDATE collections SET name = 'Renamed' WHERE name = 'Trip'");
    take(&app, "Renamed", 1);
    take(&app, "Renamed", 2);
    // 4. An unlinked gallery with the same name as a SmugMug gallery.
    collection(&app, "collection", "Canyon", "SmugMug");
    put(&app, "Canyon", 4);
    let mut canyon = album_at("/api/v2/album/Canyon");
    canyon.name = "Canyon".into();
    canyon.url = "https://example.smugmug.com/Canyon".into();
    h.smug.add_child(
        TOP,
        "Canyon",
        ChildKind::Gallery {
            album: canyon,
            privacy: Privacy::Public,
        },
    );
    let mut done = refresh(&*app, &*h.ledger).unwrap();
    find_unlinked(&*h.smug, &*h.ledger, &mut done, &AtomicBool::new(false));
    let link_id = done.unlinked[0].collection;
    done.save(h.data_dir.path(), &redactor());

    let initial = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&initial).unwrap();
    assert!(has_section(&initial, "Unconfirmed sends"));
    assert!(has_section(&initial, "Unconfirmed galleries"));
    assert!(has_section(&initial, "Collections to confirm"));
    assert!(find_control(&initial, &format!("link-{link_id}")).is_some());

    // 1. Unconfirmed galleries: spinner and error belong to Unconfirmed galleries, not Unconfirmed sends.
    let guard = h.ledger.pause.lock().unwrap();
    let seen = count_panel_updates(&h.host.recorded());
    let in_flight = h
        .host
        .click(PANEL_ID, &format!("not-created-{creation_id}"))
        .unwrap();
    validate_controls(&in_flight).unwrap();
    assert!(
        has_direct_progress(section_controls(&in_flight, "Unconfirmed galleries").unwrap()),
        "expected spinner in Unconfirmed galleries"
    );
    assert!(
        !has_direct_progress(section_controls(&in_flight, "Unconfirmed sends").unwrap()),
        "Unconfirmed sends must not show spinner for Unconfirmed galleries"
    );
    // Let it fail on account check (offline) and verify error placement.
    drop(guard);
    h.host.wait_for(|r| count_panel_updates(r) > seen);
    // Re-create pending creation so we can also test error placement.
    h.ledger
        .begin_creation(TOP, "Meadow", false, "Meadow", "nicky", None)
        .unwrap();
    let creation_id = h.ledger.unsettled_creations().unwrap()[0].id;
    h.host.open_panel(PANEL_ID).unwrap();
    h.smug.offline.store(true, Ordering::SeqCst);
    let after_err = h.click_and_wait(&format!("not-created-{creation_id}"));
    let gal_text = texts(section_controls(&after_err, "Unconfirmed galleries").unwrap());
    let send_text = texts(section_controls(&after_err, "Unconfirmed sends").unwrap());
    assert!(
        gal_text.contains("offline"),
        "expected creation error in Unconfirmed galleries: {gal_text}"
    );
    assert!(
        !send_text.contains("offline"),
        "creation error leaked into Unconfirmed sends: {send_text}"
    );
    h.smug.offline.store(false, Ordering::SeqCst);

    // 2. Collections to confirm: spinner and error belong to Collections to confirm, not Unconfirmed sends.
    let mut buttons = Vec::new();
    collect_buttons(&after_err, &mut buttons);
    let doubt_btn = buttons
        .iter()
        .find(|(id, _)| id.starts_with("keep-link-"))
        .unwrap()
        .0
        .clone();
    let guard = h.ledger.pause.lock().unwrap();
    let seen = count_panel_updates(&h.host.recorded());
    let in_flight = h.host.click(PANEL_ID, &doubt_btn).unwrap();
    validate_controls(&in_flight).unwrap();
    assert!(
        has_direct_progress(section_controls(&in_flight, "Collections to confirm").unwrap()),
        "expected spinner in Collections to confirm"
    );
    assert!(
        !has_direct_progress(section_controls(&in_flight, "Unconfirmed sends").unwrap()),
        "Unconfirmed sends must not show spinner for Collections to confirm"
    );
    drop(guard);
    h.host.wait_for(|r| count_panel_updates(r) > seen);

    // Trigger a doubt error by holding the process lock while clicking another doubt button.
    app.sql("UPDATE collections SET name = 'RenamedAgain' WHERE name = 'Renamed'");
    let reopened = h.host.open_panel(PANEL_ID).unwrap();
    let mut buttons = Vec::new();
    collect_buttons(&reopened, &mut buttons);
    let doubt_btn = buttons
        .iter()
        .find(|(id, _)| id.starts_with("keep-link-"))
        .unwrap()
        .0
        .clone();
    let lock_path = h.data_dir.path().join("smugmug.lock");
    let other_proc = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    other_proc.try_lock().unwrap();
    let after_err = h.click_and_wait(&doubt_btn);
    let doubt_text = texts(section_controls(&after_err, "Collections to confirm").unwrap());
    let send_text = texts(section_controls(&after_err, "Unconfirmed sends").unwrap());
    assert!(
        doubt_text.to_ascii_lowercase().contains("another")
            || doubt_text.to_ascii_lowercase().contains("in use")
            || doubt_text.to_ascii_lowercase().contains("lock"),
        "expected doubt error in Collections to confirm: {doubt_text}"
    );
    assert!(
        !send_text.to_ascii_lowercase().contains("another")
            && !send_text.to_ascii_lowercase().contains("in use"),
        "doubt error leaked into Unconfirmed sends: {send_text}"
    );
    other_proc.unlock().unwrap();
    drop(other_proc);

    // 3. Link to this gallery: spinner and error belong to the Sync top-level area, not Unconfirmed sends.
    let hold = h.smug.folders.lock().unwrap();
    let seen = count_panel_updates(&h.host.recorded());
    let in_flight = h.host.click(PANEL_ID, &format!("link-{link_id}")).unwrap();
    validate_controls(&in_flight).unwrap();
    assert!(
        has_direct_progress(&sync_top_level(&in_flight)),
        "expected spinner for Link to this gallery"
    );
    assert!(
        !has_direct_progress(section_controls(&in_flight, "Unconfirmed sends").unwrap()),
        "Unconfirmed sends must not show spinner for Link to this gallery"
    );
    drop(hold);
    h.host.wait_for(|r| count_panel_updates(r) > seen);

    // Put Canyon back in unlinked and make linking fail offline.
    done.save(h.data_dir.path(), &redactor());
    // Clear refreshed cache in panel by running a fresh open on a second panel state? Instead, fail link directly:
    // Re-add another unlinked gallery error case by failing offline before link finishes.
    let (h2, app2) = synced();
    h2.ledger
        .pending_upload("u3", TRIP, "photo.jpg", &md5_bytes(b"photo.jpg"));
    collection(&app2, "collection", "Canyon", "SmugMug");
    put(&app2, "Canyon", 4);
    let mut canyon2 = album_at("/api/v2/album/Canyon");
    canyon2.name = "Canyon".into();
    canyon2.url = "https://example.smugmug.com/Canyon".into();
    h2.smug.add_child(
        TOP,
        "Canyon",
        ChildKind::Gallery {
            album: canyon2,
            privacy: Privacy::Public,
        },
    );
    let mut done2 = refresh(&*app2, &*h2.ledger).unwrap();
    find_unlinked(&*h2.smug, &*h2.ledger, &mut done2, &AtomicBool::new(false));
    let link_id2 = done2.unlinked[0].collection;
    done2.save(h2.data_dir.path(), &redactor());
    h2.host.open_panel(PANEL_ID).unwrap();
    h2.smug.offline.store(true, Ordering::SeqCst);
    let after_err = h2.click_and_wait(&format!("link-{link_id2}"));
    let top_text = texts(&sync_top_level(&after_err));
    let send_text = texts(section_controls(&after_err, "Unconfirmed sends").unwrap());
    assert!(
        top_text.contains("offline"),
        "expected link error near Link to this gallery: {top_text}"
    );
    assert!(
        !send_text.contains("offline"),
        "link error leaked into Unconfirmed sends: {send_text}"
    );
    h2.host.finish().unwrap();

    // 4. Refresh: button grays out with a spinner outside Unconfirmed sends.
    let hold = h.smug.folders.lock().unwrap();
    let seen = count_panel_updates(&h.host.recorded());
    let in_flight = h.host.click(PANEL_ID, "refresh").unwrap();
    validate_controls(&in_flight).unwrap();
    assert!(find_control(&in_flight, "refresh").unwrap().disabled);
    assert!(
        has_direct_progress(&sync_top_level(&in_flight)),
        "expected spinner while Refresh is running"
    );
    assert!(
        !has_direct_progress(section_controls(&in_flight, "Unconfirmed sends").unwrap()),
        "Unconfirmed sends must not show spinner for Refresh"
    );
    drop(hold);
    h.host.wait_for(|r| count_panel_updates(r) > seen);

    // 5. Unconfirmed sends: spinner shows inside Unconfirmed sends, not in other sections.
    let gate = Arc::new(Mutex::new(()));
    let gate_c = gate.clone();
    h.smug.on_find(move |_, _, _| {
        drop(gate_c.lock().unwrap());
        Ok(Vec::new())
    });
    let hold_find = gate.lock().unwrap();
    let seen = count_panel_updates(&h.host.recorded());
    let in_flight = h
        .host
        .click(PANEL_ID, &format!("look-send-{send_id}"))
        .unwrap();
    validate_controls(&in_flight).unwrap();
    assert!(
        has_direct_progress(section_controls(&in_flight, "Unconfirmed sends").unwrap()),
        "expected spinner in Unconfirmed sends"
    );
    assert!(
        !has_direct_progress(section_controls(&in_flight, "Unconfirmed galleries").unwrap()),
        "Unconfirmed galleries must not show spinner for Unconfirmed sends"
    );
    assert!(
        !has_direct_progress(&sync_top_level(&in_flight)),
        "top-level Sync must not show spinner for Unconfirmed sends"
    );
    drop(hold_find);
    h.host.wait_for(|r| count_panel_updates(r) > seen);
    h.host.finish().unwrap();
}
