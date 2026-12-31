//! The SmugMug collections, against an app that keeps a real catalog file.
use super::*;
use crate::collections::{App, Refreshed, refresh, wait_until_ready};
use rusqlite::{Connection, params};
use std::io::{BufRead, BufReader, Write};

/// Answers as RAWmakase does, and writes what it is asked to in its catalog.
pub(super) struct FakeApp {
    pub(super) catalog: PathBuf,
    db: Mutex<Connection>,
    changes: Mutex<Vec<String>>,
}

impl FakeApp {
    pub(super) fn new(dir: &Path) -> Self {
        let catalog = dir.join("Test.rawmakase");
        let db = Connection::open(&catalog).unwrap();
        db.execute_batch(
            "CREATE TABLE photos (id INTEGER PRIMARY KEY, filename TEXT, original_path TEXT,
                 master_id INTEGER, copy_name TEXT NOT NULL DEFAULT '', edited_at TEXT);
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE photo_uuids (photo INTEGER PRIMARY KEY, uuid TEXT);
             CREATE TABLE collections (id INTEGER PRIMARY KEY, name TEXT, parent INTEGER, kind TEXT);
             CREATE TABLE collection_photos (collection INTEGER, photo INTEGER,
                 PRIMARY KEY (collection, photo));",
        )
        .unwrap();
        for id in 1..=4 {
            db.execute(
                "INSERT INTO photos VALUES (?1, ?2, '', NULL, '', NULL)",
                params![id, format!("{id}.NEF")],
            )
            .unwrap();
            db.execute(
                "INSERT INTO photo_uuids VALUES (?1, ?2)",
                params![id, format!("u{id}")],
            )
            .unwrap();
        }
        Self::open(catalog)
    }

    /// The app with a catalog that is there already.
    pub(super) fn open(catalog: PathBuf) -> Self {
        Self {
            db: Mutex::new(Connection::open(&catalog).unwrap()),
            changes: Mutex::default(),
            catalog,
        }
    }

    pub(super) fn sql(&self, sql: &str) {
        self.db.lock().unwrap().execute_batch(sql).unwrap();
    }

    /// Every collection's place and photos.
    pub(super) fn tree(&self) -> BTreeMap<String, Vec<i64>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db
            .prepare(
                "WITH RECURSIVE t(id, path, kind) AS (
                     SELECT id, name, kind FROM collections WHERE parent IS NULL
                     UNION ALL SELECT c.id, t.path || '/' || c.name, c.kind
                     FROM collections c JOIN t ON c.parent = t.id)
                 SELECT path, id FROM t WHERE kind = 'collection'",
            )
            .unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut photos = db
            .prepare("SELECT photo FROM collection_photos WHERE collection = ?1 ORDER BY photo")
            .unwrap();
        rows.into_iter()
            .map(|(path, id)| {
                let ids = photos.query_map([id], |r| r.get(0)).unwrap();
                (path, ids.map(Result::unwrap).collect())
            })
            .collect()
    }

    pub(super) fn take_changes(&self) -> Vec<String> {
        std::mem::take(&mut self.changes.lock().unwrap())
    }
}

impl App for FakeApp {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.catalog.clone())
    }

    fn ask(&self, request: Value) -> Result<Value, String> {
        let db = self.db.lock().unwrap();
        let ids = || request["photo_ids"].as_array().unwrap().iter();
        let cmd = request["cmd"].as_str().unwrap();
        if !matches!(cmd, "photos" | "collections" | "state") {
            self.changes.lock().unwrap().push(cmd.into());
        }
        match cmd {
            "photos" => {
                let query = request["query"].as_str().unwrap_or("");
                let (skip, limit) = (request["offset"].as_u64(), request["limit"].as_u64());
                let mut stmt = db
                    .prepare("SELECT id, filename FROM photos ORDER BY id")
                    .unwrap();
                let photos: Vec<Value> = stmt
                    .query_map([], |r| {
                        Ok(json!({"id": r.get::<_, i64>(0)?, "filename": r.get::<_, String>(1)?}))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .filter(|p| p["filename"].as_str().unwrap().contains(query))
                    .collect();
                let total = photos.len();
                let page: Vec<Value> = photos
                    .into_iter()
                    .skip(skip.unwrap_or(0) as usize)
                    .take(limit.unwrap_or(100).min(500) as usize)
                    .collect();
                Ok(json!({"total": total, "photos": page}))
            }
            "collections" => {
                let mut stmt = db
                    .prepare("SELECT id, name, parent, kind FROM collections")
                    .unwrap();
                let rows = stmt.query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "parent_id": r.get::<_, Option<i64>>(2)?,
                        "kind": r.get::<_, String>(3)?,
                    }))
                });
                let rows: Vec<Value> = rows.unwrap().map(Result::unwrap).collect();
                Ok(json!({"collections": rows}))
            }
            "create_collection" => {
                let name = request["name"].as_str().unwrap().trim();
                let kind = &request["kind"];
                let parent = request["parent_id"].as_i64();
                let max_col: i64 = db
                    .query_row("SELECT COALESCE(MAX(id), 0) FROM collections", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                let meta_high: Option<i64> = db
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'collection_id_high'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .and_then(|v| v.parse().ok());
                let id = max_col.max(meta_high.unwrap_or(0)) + 1;
                db.execute(
                    "INSERT INTO collections (id, name, parent, kind) VALUES (?1, ?2, ?3, ?4)",
                    params![id, name, parent, kind.as_str()],
                )
                .unwrap();
                if meta_high.is_some() {
                    db.execute(
                        "INSERT OR REPLACE INTO meta VALUES ('collection_id_high', ?1)",
                        [id.to_string()],
                    )
                    .unwrap();
                }
                Ok(json!({"created": {"id": id, "name": name, "parent_id": parent, "kind": kind}}))
            }
            "add_to_collection" | "remove_from_collection" => {
                let sql = match cmd {
                    "add_to_collection" => {
                        "INSERT OR IGNORE INTO collection_photos VALUES (?1, ?2)"
                    }
                    _ => "DELETE FROM collection_photos WHERE collection = ?1 AND photo = ?2",
                };
                for id in ids() {
                    let collection = request["collection_id"].as_i64();
                    db.execute(sql, params![collection, id.as_i64()]).unwrap();
                }
                Ok(Value::Null)
            }
            "state" => Ok(json!({"busy": false, "modal": false})),
            other => panic!("unexpected {other}"),
        }
    }
}

pub(super) const TRIP: &str = "/api/v2/album/Trip";
pub(super) const EDITED: &str = "SmugMug/Needs republishing";

pub(super) fn upload(ledger: &FakeLedger, photo: &str, album: &str, image: &str) {
    ledger.add_copy(PublishedCopy {
        photo_uuid: photo.into(),
        album: album.into(),
        image: format!("/api/v2/image/{image}"),
        url: None,
    });
    let image = format!("/api/v2/image/{image}");
    ledger.store.note_exported(photo, &image, AT).unwrap();
}

/// 2026-12-31 02:00:00 UTC.
const AT: i64 = 1_798_682_400;

pub(super) fn setup() -> (tempfile::TempDir, FakeApp, Arc<FakeLedger>) {
    let dir = tempfile::tempdir().unwrap();
    let app = FakeApp::new(dir.path());
    let ledger = FakeLedger::new(Arc::default());
    upload(&ledger, "u1", TRIP, "K1");
    upload(&ledger, "u2", TRIP, "K2");
    (dir, app, ledger)
}

#[test]
fn a_photo_is_listed_from_its_edit_until_it_is_published_again() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "UPDATE photos SET edited_at = '2026-12-31 01:59:59' WHERE id = 1;
         UPDATE photos SET edited_at = '2026-12-31 02:00:00' WHERE id IN (2, 3);",
    );
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!(done.edited, [("2.NEF".into(), vec!["Trip".to_string()])]);
    let added = ["1.NEF", "2.NEF"].map(String::from).to_vec();
    assert_eq!(done.added, BTreeMap::from([("Trip".into(), added)]));
    // Photo 3 was edited too, but isn't published.
    assert_eq!(app.tree()[EDITED], [2]);

    ledger
        .store
        .note_exported("u2", "/api/v2/image/K2", AT + 1)
        .unwrap();
    app.sql("UPDATE photos SET edited_at = '2026-12-31 02:00:01' WHERE id = 1");
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.tree()[EDITED], [1]);

    // Nothing new, nothing touched.
    app.take_changes();
    let again = refresh(&app, &*ledger).unwrap();
    assert_eq!((again.edited.len(), again.added.len()), (1, 0));
    assert_eq!(app.take_changes(), [""; 0]);
}

#[test]
fn a_photo_in_two_galleries_is_listed_until_both_have_the_edit() {
    let (_dir, app, ledger) = setup();
    upload(&ledger, "u1", "/api/v2/album/Best", "K9");
    app.sql("UPDATE photos SET edited_at = '2026-12-31 02:00:01' WHERE id = 1");
    let note = |image: &str| ledger.store.note_exported("u1", image, AT + 5).unwrap();
    note("/api/v2/image/K9");
    let done = refresh(&app, &*ledger).unwrap();
    // Both galleries have the same name, and a collection stands for one only.
    assert_eq!((done.edited.len(), done.blocked.len()), (1, 1));
    note("/api/v2/image/K1");
    assert_eq!(refresh(&app, &*ledger).unwrap().edited.len(), 0);
    assert_eq!(app.tree()[EDITED], [0; 0]);
}

#[test]
fn galleries_only_gain_photos_and_keep_what_the_person_added() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'), (51, 'Trip', 50, 'collection');
         INSERT INTO collection_photos VALUES (51, 1), (51, 4);",
    );
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!(done.added["Trip"], ["2.NEF"]);
    // Photo 4 was there before anything was synced.
    assert_eq!((done.ignored, done.aside, done.publish.len()), (1, 0, 0));
    let tree = app.tree();
    assert_eq!(tree["SmugMug/Trip"], [1, 2, 4]);
    assert_eq!(tree["SmugMug/Never published"], [0; 0]);
    assert_eq!(tree.len(), 4);
}

#[test]
fn another_open_catalog_is_left_alone() {
    let (_dir, app, ledger) = setup();
    // The app has more photos, or this photo under another id, than the file.
    for (cmd, reply) in [
        (
            "photos",
            json!({"total": 5, "photos": [{"id": 1, "filename": "1.NEF"}]}),
        ),
        (
            "photos",
            json!({"total": 4, "photos": [{"id": 7, "filename": "1.NEF"}]}),
        ),
        (
            "collections",
            json!({"collections": [{"id": 9, "name": "x", "parent_id": null, "kind": "set"}]}),
        ),
    ] {
        struct Other<'a>(&'a FakeApp, &'a str, Value);
        impl App for Other<'_> {
            fn catalog(&self) -> Result<PathBuf, String> {
                self.0.catalog()
            }
            fn ask(&self, request: Value) -> Result<Value, String> {
                match request["cmd"] == self.1 {
                    true => Ok(self.2.clone()),
                    false => self.0.ask(request),
                }
            }
        }
        let why = refresh(&Other(&app, cmd, reply), &*ledger).unwrap_err();
        assert!(why.contains("isn't the one"), "{why}");
        assert_eq!(app.take_changes(), [""; 0]);
    }
}

#[test]
fn a_taken_name_is_reported_and_nothing_goes_there() {
    let (_dir, app, ledger) = setup();
    app.sql("INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'collection')");
    let why = refresh(&app, &*ledger).unwrap_err();
    assert!(why.contains("rename it"), "{why}");
    assert_eq!(app.take_changes(), [""; 0]);
}

/// Answers on a control socket, as `app_dir` then says.
pub(super) fn serve(app: &Arc<FakeApp>, app_dir: &Path) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let write = |name: &str, value: Value| {
        std::fs::write(app_dir.join(name), value.to_string()).unwrap();
    };
    write(
        "control.json",
        json!({"protocol": 1, "port": port, "token": "t0k"}),
    );
    write("session.json", json!({"last_path": app.catalog}));
    let served = app.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                (&request["token"], &request["protocol"]),
                (&json!("t0k"), &json!(1))
            );
            let reply = match request["cmd"].as_str().unwrap() {
                "refuse" => json!({"ok": false, "error": "busy"}),
                "state" => {
                    json!({"ok": true, "result": null, "state": served.ask(request).unwrap()})
                }
                _ => json!({"ok": true, "result": served.ask(request).unwrap(), "state": {}}),
            };
            writeln!(stream, "{reply}").unwrap();
        }
    });
}

#[test]
fn the_command_asks_the_app_over_its_control_socket() {
    let (dir, app, ledger) = setup();
    let app = Arc::new(app);
    serve(&app, dir.path());
    let data_dir = dir.path().join("extension-data/dev.nickysemenza.smugmug");
    let control = AppControl::new(&data_dir);
    let why = control.ask(json!({"cmd": "refuse"})).unwrap_err();
    assert!(why.contains("busy"), "{why}");
    wait_until_ready(&control, &AtomicBool::new(false)).unwrap();
    let done = refresh(&control, &*ledger).unwrap();
    let added = vec!["1.NEF".into(), "2.NEF".into()];
    assert_eq!(done.added, BTreeMap::from([("Trip".into(), added)]));
    assert_eq!(app.tree().len(), 4);

    std::fs::remove_file(dir.path().join("control.json")).unwrap();
    let why = refresh(&control, &*ledger).unwrap_err();
    assert!(why.contains("external control"), "{why}");
}

#[test]
fn a_big_change_goes_in_pieces_the_app_accepts() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i + 1 FROM n WHERE i < 2509)
         INSERT INTO photos SELECT i, i || '.NEF', '', NULL, '', NULL FROM n;
         INSERT INTO collections VALUES (50, 'SmugMug', NULL, 'set'),
             (51, 'Needs republishing', 50, 'collection');
         INSERT INTO collection_photos SELECT 51, id FROM photos WHERE id >= 10;",
    );
    // It may be the person's, unless the record is from a build that had it.
    let why = refresh(&app, &*ledger).unwrap_err();
    assert!(why.contains("rename it first"), "{why}");
    let record = Connection::open(ledger._dir.path().join("published.sqlite")).unwrap();
    record.execute("INSERT INTO legacy VALUES (1)", []).unwrap();
    refresh(&app, &*ledger).unwrap();
    assert!(!ledger.view(&app.catalog).unwrap().remembered.legacy);
    assert_eq!(app.tree()[EDITED], [0; 0]);
    let changes = app.take_changes();
    let removals = changes.iter().filter(|c| c.starts_with("remove"));
    assert_eq!(removals.count(), 3);
}

#[test]
fn a_name_the_app_trims_is_found_again() {
    let (_dir, app, ledger) = setup();
    let mut album = album_at("/api/v2/album/Spaced");
    album.name = " Spaced ".into();
    let mark = ledger.store.mark().unwrap();
    let sending = went(ledger.store.begin_upload(
        "u3",
        &album,
        "c.jpg",
        &md5_bytes(b"c"),
        mark,
        "nicky",
        None,
    ));
    let image = RemoteImage {
        uri: "/api/v2/image/K3".into(),
        url: None,
    };
    ledger.store.finish_upload(sending.id, &image).unwrap();
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.tree()["SmugMug/Spaced"], [3]);
    app.take_changes();
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.take_changes(), [""; 0]);
}

#[test]
fn a_refresh_started_in_preferences_waits_for_them_to_close() {
    struct Closing(AtomicUsize);
    impl App for Closing {
        fn catalog(&self) -> Result<PathBuf, String> {
            panic!("asked too early")
        }
        fn ask(&self, _: Value) -> Result<Value, String> {
            let left = self.0.fetch_sub(1, Ordering::SeqCst);
            Ok(json!({"busy": false, "modal": left > 0}))
        }
    }
    let app = Closing(AtomicUsize::new(1));
    wait_until_ready(&app, &AtomicBool::new(false)).unwrap();
    let app = Closing(AtomicUsize::new(100));
    let why = wait_until_ready(&app, &AtomicBool::new(true)).unwrap_err();
    assert!(why.contains("Stopped"), "{why}");
}

#[test]
fn the_panels_button_says_how_it_went_in_the_app_and_the_panel() {
    let h = Harness::new();
    h.host.open_panel(PANEL_ID).unwrap();
    h.host.click(PANEL_ID, "refresh").unwrap();
    // No app answers here.
    let said = |r: &[Recorded]| {
        r.iter().any(|r| {
            matches!(r, Recorded::Request { method, params, .. }
                if method == "notify" && params.to_string().contains("external control"))
        })
    };
    let recorded = h
        .host
        .wait_for(|r| said(r) && latest_panel_update(r).is_some());
    let mut texts = Vec::new();
    collect_texts(&latest_panel_update(&recorded).unwrap(), &mut texts);
    assert!(texts.join(" ").contains("external control"), "{texts:?}");
    h.host.finish().unwrap();
}

#[test]
fn a_catalog_opened_midway_isnt_changed() {
    /// Has another catalog open after some changes to the first.
    struct Switching<'a> {
        first: &'a FakeApp,
        other: &'a FakeApp,
        after: usize,
    }
    impl App for Switching<'_> {
        // The app writes down which one it has open only later.
        fn catalog(&self) -> Result<PathBuf, String> {
            self.first.catalog()
        }
        fn ask(&self, request: Value) -> Result<Value, String> {
            let made = self.first.changes.lock().unwrap().len();
            match made < self.after {
                true => self.first.ask(request),
                false => self.other.ask(request),
            }
        }
    }
    // The set, the list, its photo, the gallery, and the gallery's photos.
    for after in 1..5 {
        let (_dir, first, ledger) = setup();
        first.sql("UPDATE photos SET edited_at = '2027-01-01 00:00:00' WHERE id = 1");
        let dir = tempfile::tempdir().unwrap();
        let other = FakeApp::new(dir.path());
        other.sql("INSERT INTO collections VALUES (1, 'Mine', NULL, 'collection'), (2, 'B', NULL, 'collection')");
        let app = Switching {
            first: &first,
            other: &other,
            after,
        };
        let why = refresh(&app, &*ledger).unwrap_err();
        assert!(why.contains("isn't the one"), "{why}");
        assert_eq!(first.take_changes().len(), after);
        assert_eq!(other.take_changes(), [""; 0]);
    }
}

#[test]
fn a_catalog_without_published_photos_is_left_alone() {
    let (_dir, app, _) = setup();
    let ledger = FakeLedger::new(Arc::default());
    let why = refresh(&app, &*ledger).unwrap_err();
    assert!(why.contains("nothing to go by yet"), "{why}");
    assert_eq!(app.take_changes(), [""; 0]);
}

#[test]
fn a_common_file_name_is_found_past_the_first_page() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "UPDATE photos SET id = id + 5000;
         UPDATE photo_uuids SET photo = photo + 5000;
         WITH RECURSIVE n(i) AS (SELECT 10 UNION ALL SELECT i + 1 FROM n WHERE i < 1209)
         INSERT INTO photos SELECT i, 'x' || i || '1.NEF', '', NULL, '', NULL FROM n;",
    );
    assert_eq!(refresh(&app, &*ledger).unwrap().added["Trip"].len(), 2);
}

#[test]
fn an_edit_being_saved_is_waited_for() {
    struct Saving(AtomicUsize);
    impl App for Saving {
        fn catalog(&self) -> Result<PathBuf, String> {
            unreachable!()
        }
        fn ask(&self, _: Value) -> Result<Value, String> {
            let saved = self.0.fetch_add(1, Ordering::SeqCst) > 0;
            Ok(json!({"save_state": if saved { "saved" } else { "pending" }}))
        }
    }
    let app = Saving(AtomicUsize::new(0));
    wait_until_ready(&app, &AtomicBool::new(false)).unwrap();
    assert_eq!(app.0.load(Ordering::SeqCst), 2);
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
    let choose = |path: Value| {
        h.host.change(PANEL_ID, "rawmakase-catalog", path).unwrap();
    };
    assert_eq!(reopened(), None);
    open_in_app("/a.rawmakase");
    assert_eq!(reopened().as_deref(), Some("/a.rawmakase"));
    open_in_app("/b.rawmakase");
    assert_eq!(reopened().as_deref(), Some("/b.rawmakase"));
    // The person's own choice stays until they clear it.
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
    // As the run of this program before left it.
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
fn an_export_takes_its_photos_off_the_list_without_a_word() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    app.sql("UPDATE photos SET edited_at = '2026-01-01 00:00:00' WHERE id = 1");
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u1".into(),
        album: TRIP.into(),
        image: "/api/v2/image/K1".into(),
        url: None,
    });
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[EDITED], [1]);

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "a.jpg", Some("u1")).unwrap();
    assert_eq!(h.end(1, false).unwrap().files[0].result, Sent::Sent);
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(app.tree()[EDITED], [0; 0]);
    let told = |r: &Recorded| matches!(r, Recorded::Request { method, .. } if method == "notify");
    assert!(!recorded.iter().any(told));
    h.host.finish().unwrap();
}
