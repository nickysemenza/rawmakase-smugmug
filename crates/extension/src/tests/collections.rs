//! The SmugMug collections, against an app that keeps a real catalog file.
use super::sync::{NEVER, put, sends, sync, synced, take};
use super::*;
use crate::collections::{App, refresh, wait_until_ready};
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
                let rows: Vec<Value> = stmt
                    .query_map([], |r| {
                        Ok(json!({
                            "id": r.get::<_, i64>(0)?,
                            "name": r.get::<_, String>(1)?,
                            "parent_id": r.get::<_, Option<i64>>(2)?,
                            "kind": r.get::<_, String>(3)?,
                        }))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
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
fn a_photo_is_listed_from_its_edit_until_it_is_published_again() {
    let (_dir, app, ledger) = setup();
    app.sql(
        "UPDATE photos SET edited_at = '2026-12-31 01:59:59' WHERE id = 1;
         UPDATE photos SET edited_at = '2026-12-31 02:00:00' WHERE id IN (2, 3);",
    );
    let done = refresh(&app, &*ledger).unwrap();
    assert_eq!(done.edited, [("2.NEF".into(), vec!["Trip".to_string()])]);
    assert_eq!(
        done.added,
        BTreeMap::from([("Trip".into(), vec!["1.NEF".into(), "2.NEF".into()])])
    );
    assert_eq!(app.tree()[EDITED], [2]);

    ledger
        .store
        .note_exported("u2", "/api/v2/image/K2", AT + 1)
        .unwrap();
    app.sql("UPDATE photos SET edited_at = '2026-12-31 02:00:01' WHERE id = 1");
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.tree()[EDITED], [1]);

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
    let note = |img: &str| ledger.store.note_exported("u1", img, AT + 5).unwrap();
    note("/api/v2/image/K9");
    let done = refresh(&app, &*ledger).unwrap();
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
    assert_eq!((done.ignored, done.aside, done.publish.len()), (1, 0, 0));
    let tree = app.tree();
    assert_eq!(tree["SmugMug/Trip"], [1, 2, 4]);
    assert_eq!(tree[NEVER], [0; 0]);
    assert_eq!(tree.len(), 4);
}

#[test]
fn another_open_catalog_is_left_alone() {
    let (_dir, app, ledger) = setup();
    for (case, cmd, reply) in [
        (
            "more_photos",
            "photos",
            json!({"total": 5, "photos": [{"id": 1, "filename": "1.NEF"}]}),
        ),
        (
            "different_photo_id",
            "photos",
            json!({"total": 4, "photos": [{"id": 7, "filename": "1.NEF"}]}),
        ),
        (
            "extra_collection",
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
        assert!(why.contains("isn't the one"), "case {case}: {why}");
        assert_eq!(app.take_changes(), [""; 0], "case {case}");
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
    assert_eq!(
        done.added,
        BTreeMap::from([("Trip".into(), vec!["1.NEF".into(), "2.NEF".into()])])
    );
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
    let why = refresh(&app, &*ledger).unwrap_err();
    assert!(why.contains("rename it first"), "{why}");
    let record = Connection::open(ledger._dir.path().join("published.sqlite")).unwrap();
    record.execute("INSERT INTO legacy VALUES (1)", []).unwrap();
    refresh(&app, &*ledger).unwrap();
    assert!(!ledger.view(&app.catalog).unwrap().remembered.legacy);
    assert_eq!(app.tree()[EDITED], [0; 0]);
    let changes = app.take_changes();
    assert_eq!(
        changes.iter().filter(|c| c.starts_with("remove")).count(),
        3
    );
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
    ledger
        .store
        .finish_upload(
            sending.id,
            &RemoteImage {
                uri: "/api/v2/image/K3".into(),
                url: None,
            },
        )
        .unwrap();
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.tree()["SmugMug/Spaced"], [3]);
    app.take_changes();
    refresh(&app, &*ledger).unwrap();
    assert_eq!(app.take_changes(), [""; 0]);
}

#[test]
fn wait_until_ready_waits_for_modal_and_pending_save_and_stops() {
    struct StateSeq {
        calls: AtomicUsize,
        first_reply: Value,
        later_reply: Value,
    }
    impl App for StateSeq {
        fn catalog(&self) -> Result<PathBuf, String> {
            panic!("asked too early")
        }
        fn ask(&self, _: Value) -> Result<Value, String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(if n == 0 {
                self.first_reply.clone()
            } else {
                self.later_reply.clone()
            })
        }
    }

    // 1. Waits for modal preferences to close.
    let modal = StateSeq {
        calls: AtomicUsize::new(0),
        first_reply: json!({"busy": false, "modal": true}),
        later_reply: json!({"busy": false, "modal": false}),
    };
    wait_until_ready(&modal, &AtomicBool::new(false)).unwrap();
    assert_eq!(modal.calls.load(Ordering::SeqCst), 2, "modal_close");

    // 2. Waits for a pending save to finish.
    let saving = StateSeq {
        calls: AtomicUsize::new(0),
        first_reply: json!({"save_state": "pending"}),
        later_reply: json!({"save_state": "saved"}),
    };
    wait_until_ready(&saving, &AtomicBool::new(false)).unwrap();
    assert_eq!(saving.calls.load(Ordering::SeqCst), 2, "pending_save");

    // 3. Respects stop flag while modal stays open.
    let stuck = StateSeq {
        calls: AtomicUsize::new(0),
        first_reply: json!({"busy": false, "modal": true}),
        later_reply: json!({"busy": false, "modal": true}),
    };
    let why = wait_until_ready(&stuck, &AtomicBool::new(true)).unwrap_err();
    assert!(why.contains("Stopped"), "stopped: {why}");
}

#[test]
fn a_catalog_opened_midway_isnt_changed() {
    struct Switching<'a> {
        first: &'a FakeApp,
        other: &'a FakeApp,
        after: usize,
    }
    impl App for Switching<'_> {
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
        assert!(why.contains("isn't the one"), "after={after}: {why}");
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

    h.begin(1, update()).unwrap();
    h.file(0, "a.jpg", Some("u1")).unwrap();
    assert_eq!(h.end(1, false).unwrap().files[0].result, Sent::Sent);
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    assert_eq!(app.tree()[EDITED], [0; 0]);
    let told = |r: &Recorded| matches!(r, Recorded::Request { method, .. } if method == "notify");
    assert!(!recorded.iter().any(told));
    h.host.finish().unwrap();
}

#[test]
fn a_collection_of_virtual_copies_refreshes() {
    let h = Harness::new();
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    app.sql(
        "UPDATE photos SET master_id=1 WHERE id=3;
         INSERT INTO collections VALUES(50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection');
         INSERT INTO collection_photos VALUES(51,3);",
    );
    let done = refresh(&*app, &*h.ledger);
    assert!(done.is_ok(), "{done:?}");
}

struct Changing<'a>(&'a FakeApp, AtomicUsize);
impl App for Changing<'_> {
    fn catalog(&self) -> Result<PathBuf, String> {
        Ok(self.0.catalog.clone())
    }
    fn ask(&self, request: Value) -> Result<Value, String> {
        let answer = self.0.ask(request.clone())?;
        if request["cmd"] == "photos" && request["limit"] == 1 {
            if self.1.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                put(self.0, "Trip", 4);
            } else {
                take(self.0, "Trip", 4);
            }
        }
        Ok(answer)
    }
}

#[test]
fn a_refresh_that_gave_up_keeps_decisions() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    put(&app, "Never published", 3);
    let changing = Changing(&app, AtomicUsize::new(0));
    let failed = refresh(&changing, &*h.ledger);
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(changing.1.load(Ordering::SeqCst), 8);
    refresh(&*app, &*h.ledger).unwrap();
    assert_eq!(app.tree()[NEVER], vec![3]);
    sync(&h, &[3]);
    assert!(sends(&h).is_empty(), "{:?}", sends(&h));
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
fn the_never_published_list_is_there_from_the_start() {
    let (h, app) = synced();
    put(&app, "Trip", 3);
    let one = refresh(&*app, &*h.ledger).unwrap();
    assert!(app.tree().contains_key(NEVER), "{one:?} {:?}", app.tree());
}

#[test]
fn an_update_keeps_the_collections_an_earlier_build_went_by() {
    let (h, app) = super::sync::start_with_trip();
    app.sql("INSERT INTO collection_photos VALUES (51, 3)");
    let record = Connection::open(h.ledger._dir.path().join("published.sqlite")).unwrap();
    record.execute("INSERT INTO legacy VALUES (1)", []).unwrap();
    let done = refresh(&*app, &*h.ledger).unwrap();
    assert_eq!((done.ignored, done.blocked.len()), (1, 0), "{done:?}");
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    assert_eq!(links[&51], TRIP);
    put(&app, "Trip", 4);
    let results = sync(&h, &[3, 4]);
    assert_eq!((results[0].0, results[1].0), (Sent::Skipped, Sent::Sent));
}

#[test]
fn a_record_from_before_collections_gets_no_links_by_name() {
    let h = Harness::with_legacy_ledger(
        3,
        "INSERT INTO sends(photo_uuid,kind,album,image,file_name,file_md5,gallery,started,state,settled)
         VALUES ('u1','upload','/api/v2/album/Trip','/api/v2/image/K1','1.jpg','bytes','Trip',123,'finished',1);
         INSERT INTO published_copies VALUES('/api/v2/image/K1','u1','/api/v2/album/Trip',NULL);",
    );
    let app = Arc::new(FakeApp::new(h.data_dir.path()));
    serve(&app, h.data_dir.path());
    h.smug.set_albums(vec![album_at(TRIP)]);
    app.sql("INSERT INTO collections VALUES(50,'SmugMug',NULL,'set'),(51,'Trip',50,'collection'),(52,'Needs republishing',50,'collection'); INSERT INTO collection_photos VALUES (52,4);");
    let done = refresh(&*app, &*h.ledger);
    let tree = app.tree();
    let links = h.ledger.view(&app.catalog).unwrap().remembered.links;
    put(&app, "Trip", 3);
    if done.is_ok() {
        sync(&h, &[3]);
    }
    assert!(
        sends(&h).is_empty() && tree[EDITED] == vec![4] && !links.contains_key(&51),
        "{:?} {links:?} {tree:?} {done:?}",
        sends(&h)
    );
}
