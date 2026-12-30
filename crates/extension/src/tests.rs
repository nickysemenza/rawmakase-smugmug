use crate::delivery::{check_format, pack_results};
use crate::{DESTINATION_ID, PANEL_ID, PendingSignIn, SignIn, extension_with_opener};
use contract::{
    Album, ApiKey, Ledger, LedgerError, MatchReport, PublishedCopy, RemoteImage, Replacement,
    SmugError, SmugMug,
};
use rawmakase_extension::mock::{MockHost, Recorded};
use rawmakase_extension::protocol::MAX_LINE;
use rawmakase_extension::protocol::controls::{
    Control, ControlKind, validate as validate_controls,
};
use rawmakase_extension::protocol::manifest::{Files, Manifest, PanelPlace, SettingControl, Start};
use rawmakase_extension::protocol::method::{
    AppEvent, AppRequest, ExportBegin, ExportEnd, ExportEnded, ExportFile, ExportStopped,
    PanelUpdate, Sent,
};
use rawmakase_extension::{ErrorCode, RemoteError, ServeOptions};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct CallLog {
    events: Mutex<Vec<String>>,
}

impl CallLog {
    fn push(&self, entry: impl Into<String>) {
        self.events.lock().unwrap().push(entry.into());
    }

    fn snapshot(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

type UploadFn =
    Arc<dyn Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync>;
type ReplaceFn =
    Arc<dyn Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync>;
type BackupFn = Arc<dyn Fn(&str, &Path, &AtomicBool) -> Result<PathBuf, SmugError> + Send + Sync>;
type ImportFn = Arc<dyn Fn(&Path, &Path, bool) -> Result<MatchReport, LedgerError> + Send + Sync>;

struct FakeSmug {
    log: Arc<CallLog>,
    albums: Mutex<Vec<Album>>,
    next_id: AtomicUsize,
    upload_fn: Mutex<Option<UploadFn>>,
    replace_fn: Mutex<Option<ReplaceFn>>,
    backup_fn: Mutex<Option<BackupFn>>,
    active_total: AtomicUsize,
    peak_total: AtomicUsize,
    active_per_image: Mutex<HashMap<String, usize>>,
    peak_per_image: Mutex<HashMap<String, usize>>,
    upload_calls: AtomicUsize,
    replace_calls: AtomicUsize,
    backup_calls: AtomicUsize,
}

impl FakeSmug {
    fn new(log: Arc<CallLog>) -> Arc<Self> {
        Arc::new(Self {
            log,
            albums: Mutex::new(Vec::new()),
            next_id: AtomicUsize::new(1),
            upload_fn: Mutex::new(None),
            replace_fn: Mutex::new(None),
            backup_fn: Mutex::new(None),
            active_total: AtomicUsize::new(0),
            peak_total: AtomicUsize::new(0),
            active_per_image: Mutex::new(HashMap::new()),
            peak_per_image: Mutex::new(HashMap::new()),
            upload_calls: AtomicUsize::new(0),
            replace_calls: AtomicUsize::new(0),
            backup_calls: AtomicUsize::new(0),
        })
    }

    fn set_albums(&self, albums: Vec<Album>) {
        *self.albums.lock().unwrap() = albums;
    }

    fn on_upload(
        &self,
        f: impl Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync + 'static,
    ) {
        *self.upload_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_replace(
        &self,
        f: impl Fn(&str, &Path, &AtomicBool) -> Result<RemoteImage, SmugError> + Send + Sync + 'static,
    ) {
        *self.replace_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn on_backup(
        &self,
        f: impl Fn(&str, &Path, &AtomicBool) -> Result<PathBuf, SmugError> + Send + Sync + 'static,
    ) {
        *self.backup_fn.lock().unwrap() = Some(Arc::new(f));
    }

    fn enter_total(&self) {
        let now = self.active_total.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_total.fetch_max(now, Ordering::SeqCst);
    }

    fn leave_total(&self) {
        self.active_total.fetch_sub(1, Ordering::SeqCst);
    }

    fn enter_image(&self, image: &str) {
        let mut active = self.active_per_image.lock().unwrap();
        let now = {
            let e = active.entry(image.to_string()).or_insert(0);
            *e += 1;
            *e
        };
        let mut peak = self.peak_per_image.lock().unwrap();
        let p = peak.entry(image.to_string()).or_insert(0);
        *p = (*p).max(now);
    }

    fn leave_image(&self, image: &str) {
        let mut active = self.active_per_image.lock().unwrap();
        if let Some(e) = active.get_mut(image) {
            *e = e.saturating_sub(1);
        }
    }

    fn peak_for_image(&self, image: &str) -> usize {
        self.peak_per_image
            .lock()
            .unwrap()
            .get(image)
            .copied()
            .unwrap_or(0)
    }
}

impl SmugMug for FakeSmug {
    fn whoami(&self) -> Result<String, SmugError> {
        Ok("nicky".into())
    }

    fn albums(&self) -> Result<Vec<Album>, SmugError> {
        self.log.push("smug.albums");
        Ok(self.albums.lock().unwrap().clone())
    }

    fn create_album(&self, name: &str) -> Result<Album, SmugError> {
        self.log.push(format!("smug.create_album:{name}"));
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        let album = Album {
            uri: format!("/api/v2/album/NEW{n}"),
            name: name.into(),
            url: format!("https://nicky.smugmug.com/{name}"),
        };
        self.albums.lock().unwrap().push(album.clone());
        Ok(album)
    }

    fn upload(
        &self,
        album: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.upload_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!(
            "smug.upload:{album}:{}",
            file.file_name().unwrap_or_default().to_string_lossy()
        ));
        self.enter_total();
        let cb = self.upload_fn.lock().unwrap().clone();
        let result = match cb {
            Some(f) => f(album, file, stop),
            None => {
                let n = self.next_id.fetch_add(1, Ordering::SeqCst);
                Ok(RemoteImage {
                    uri: format!("/api/v2/image/UP{n}"),
                    url: Some(format!("https://nicky.smugmug.com/i-UP{n}")),
                })
            }
        };
        self.leave_total();
        result
    }

    fn replace(
        &self,
        image: &str,
        file: &Path,
        stop: &AtomicBool,
    ) -> Result<RemoteImage, SmugError> {
        self.replace_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!("smug.replace:{image}"));
        self.enter_total();
        self.enter_image(image);
        let cb = self.replace_fn.lock().unwrap().clone();
        let result = match cb {
            Some(f) => f(image, file, stop),
            None => Ok(RemoteImage {
                uri: image.to_string(),
                url: Some(format!("https://nicky.smugmug.com{image}")),
            }),
        };
        self.leave_image(image);
        self.leave_total();
        result
    }

    fn save_original(
        &self,
        image: &str,
        folder: &Path,
        stop: &AtomicBool,
    ) -> Result<PathBuf, SmugError> {
        self.backup_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!(
            "smug.save_original:{image}:{}",
            folder.file_name().unwrap_or_default().to_string_lossy()
        ));
        self.enter_image(image);
        let cb = self.backup_fn.lock().unwrap().clone();
        let result = match cb {
            Some(f) => f(image, folder, stop),
            None => {
                let safe = image.replace('/', "_");
                let backup = folder.join(format!("{safe}.jpg"));
                std::fs::write(&backup, b"original").unwrap();
                Ok(backup)
            }
        };
        self.leave_image(image);
        result
    }
}

struct FakeLedger {
    log: Arc<CallLog>,
    copies: Mutex<Vec<PublishedCopy>>,
    next_repl: AtomicI64,
    replacements: Mutex<Vec<Replacement>>,
    record_err: Mutex<Option<String>>,
    begin_repl_err: Mutex<Option<String>>,
    import_fn: Mutex<Option<ImportFn>>,
    import_calls: Mutex<Vec<(PathBuf, PathBuf, bool)>>,
}

impl FakeLedger {
    fn new(log: Arc<CallLog>) -> Arc<Self> {
        Arc::new(Self {
            log,
            copies: Mutex::new(Vec::new()),
            next_repl: AtomicI64::new(1),
            replacements: Mutex::new(Vec::new()),
            record_err: Mutex::new(None),
            begin_repl_err: Mutex::new(None),
            import_fn: Mutex::new(None),
            import_calls: Mutex::new(Vec::new()),
        })
    }

    fn add_copy(&self, copy: PublishedCopy) {
        self.copies.lock().unwrap().push(copy);
    }

    fn all_copies(&self) -> Vec<PublishedCopy> {
        self.copies.lock().unwrap().clone()
    }

    fn on_import(
        &self,
        f: impl Fn(&Path, &Path, bool) -> Result<MatchReport, LedgerError> + Send + Sync + 'static,
    ) {
        *self.import_fn.lock().unwrap() = Some(Arc::new(f));
    }
}

impl Ledger for FakeLedger {
    fn copies_of(&self, photo_uuid: &str) -> Result<Vec<PublishedCopy>, LedgerError> {
        Ok(self
            .copies
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.photo_uuid == photo_uuid)
            .cloned()
            .collect())
    }

    fn published_photos(&self) -> Result<usize, LedgerError> {
        let copies = self.copies.lock().unwrap();
        let photos: std::collections::BTreeSet<_> = copies.iter().map(|c| &c.photo_uuid).collect();
        Ok(photos.len())
    }

    fn record(&self, copy: &PublishedCopy) -> Result<(), LedgerError> {
        self.log
            .push(format!("ledger.record:{}:{}", copy.album, copy.image));
        if let Some(err) = self.record_err.lock().unwrap().clone() {
            return Err(err.into());
        }
        self.copies.lock().unwrap().push(copy.clone());
        Ok(())
    }

    fn begin_replacement(&self, image: &str, backup: &Path) -> Result<Replacement, LedgerError> {
        self.log.push(format!("ledger.begin_replacement:{image}"));
        if let Some(err) = self.begin_repl_err.lock().unwrap().clone() {
            return Err(err.into());
        }
        let id = self.next_repl.fetch_add(1, Ordering::SeqCst);
        let repl = Replacement {
            id,
            image: image.to_string(),
            backup: backup.to_path_buf(),
            finished: None,
        };
        self.replacements.lock().unwrap().push(repl.clone());
        Ok(repl)
    }

    fn finish_replacement(&self, id: i64) -> Result<(), LedgerError> {
        self.log.push(format!("ledger.finish_replacement:{id}"));
        let mut repls = self.replacements.lock().unwrap();
        if let Some(r) = repls.iter_mut().find(|r| r.id == id) {
            r.finished = Some("now".into());
        }
        Ok(())
    }

    fn replacements(&self) -> Result<Vec<Replacement>, LedgerError> {
        Ok(self.replacements.lock().unwrap().clone())
    }

    fn import(
        &self,
        lightroom: &Path,
        rawmakase: &Path,
        apply: bool,
    ) -> Result<MatchReport, LedgerError> {
        self.import_calls.lock().unwrap().push((
            lightroom.to_path_buf(),
            rawmakase.to_path_buf(),
            apply,
        ));
        let cb = self.import_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(lightroom, rawmakase, apply),
            None => Ok(MatchReport::default()),
        }
    }
}

type StartSignInFn = Arc<dyn Fn(&Path, &ApiKey) -> Result<PendingSignIn, SmugError> + Send + Sync>;

struct FakeSignIn {
    signed_in: Mutex<Option<String>>,
    start_fn: Mutex<Option<StartSignInFn>>,
    sign_out_calls: AtomicUsize,
}

impl FakeSignIn {
    fn new(initial: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            signed_in: Mutex::new(initial.map(str::to_string)),
            start_fn: Mutex::new(None),
            sign_out_calls: AtomicUsize::new(0),
        })
    }

    fn on_start(
        &self,
        f: impl Fn(&Path, &ApiKey) -> Result<PendingSignIn, SmugError> + Send + Sync + 'static,
    ) {
        *self.start_fn.lock().unwrap() = Some(Arc::new(f));
    }
}

impl SignIn for FakeSignIn {
    fn signed_in(&self, _data_dir: &Path) -> Result<Option<String>, SmugError> {
        Ok(self.signed_in.lock().unwrap().clone())
    }

    fn start(&self, data_dir: &Path, api_key: &ApiKey) -> Result<PendingSignIn, SmugError> {
        let cb = self.start_fn.lock().unwrap().clone();
        match cb {
            Some(f) => f(data_dir, api_key),
            None => {
                let signed_in = self.signed_in.lock().unwrap().clone();
                let _ = signed_in;
                Ok(PendingSignIn::new(
                    "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=req123",
                    |_stop| Ok("nicky".into()),
                ))
            }
        }
    }

    fn sign_out(&self, _data_dir: &Path) -> Result<(), SmugError> {
        self.sign_out_calls.fetch_add(1, Ordering::SeqCst);
        *self.signed_in.lock().unwrap() = None;
        Ok(())
    }
}

struct Harness {
    host: MockHost,
    data_dir: tempfile::TempDir,
    export_dir: tempfile::TempDir,
    smug: Arc<FakeSmug>,
    ledger: Arc<FakeLedger>,
    sign_in: Arc<FakeSignIn>,
    log: Arc<CallLog>,
    opened_urls: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new() -> Self {
        Self::with_settings(default_settings())
    }

    fn with_settings(settings: Value) -> Self {
        let log = Arc::new(CallLog::default());
        let smug = FakeSmug::new(log.clone());
        let ledger = FakeLedger::new(log.clone());
        let sign_in = FakeSignIn::new(Some("nicky"));
        Self::from_parts(settings, log, smug, ledger, sign_in)
    }

    fn from_parts(
        settings: Value,
        log: Arc<CallLog>,
        smug: Arc<FakeSmug>,
        ledger: Arc<FakeLedger>,
        sign_in: Arc<FakeSignIn>,
    ) -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let opened_urls = Arc::new(Mutex::new(Vec::new()));

        let smug_clone = smug.clone();
        let ledger_clone = ledger.clone();
        let opener_urls = opened_urls.clone();
        let ext = extension_with_opener(
            Arc::new(move |_dir, _key| Ok(smug_clone.clone() as Arc<dyn SmugMug>)),
            Arc::new(move |_dir| Ok(ledger_clone.clone() as Arc<dyn Ledger>)),
            sign_in.clone(),
            Arc::new(move |url| {
                opener_urls.lock().unwrap().push(url.to_string());
                Ok(())
            }),
        );

        let host =
            MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
        let mut hello = MockHost::hello_params();
        hello.data_dir = data_dir.path().to_path_buf();
        hello.settings = settings.as_object().unwrap().clone();
        let reply = host.hello_with(hello).unwrap();
        assert!(reply.implements.contains(&format!("panel/{PANEL_ID}")));
        assert!(
            reply
                .implements
                .contains(&format!("export-destination/{DESTINATION_ID}"))
        );

        Self {
            host,
            data_dir,
            export_dir,
            smug,
            ledger,
            sign_in,
            log,
            opened_urls,
        }
    }

    fn write_export(&self, name: &str) -> PathBuf {
        let path = self.export_dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, name).unwrap();
        path
    }

    fn begin(&self, count: u32, options: Value) -> Result<Value, RemoteError> {
        self.host
            .request(begin_req("1", self.export_dir.path(), count, options))
    }

    fn file(&self, index: u32, name: &str, photo_uuid: Option<&str>) -> Result<Value, RemoteError> {
        let path = self.write_export(name);
        self.host.request(file_req("1", index, &path, photo_uuid))
    }

    fn end(&self, files: u32, cancelled: bool) -> Result<ExportEnded, RemoteError> {
        let val = self.host.request(end_req("1", files, cancelled))?;
        Ok(serde_json::from_value(val).unwrap())
    }
}

fn default_settings() -> Value {
    json!({
        "api-key": "test-api-key",
        "api-secret": "super-secret-value-xyz",
    })
}

fn begin_req(delivery: &str, folder: &Path, count: u32, options: Value) -> AppRequest {
    AppRequest::ExportBegin(ExportBegin {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        folder: Some(folder.to_path_buf()),
        count,
        options: options.as_object().unwrap().clone(),
    })
}

fn file_req(delivery: &str, index: u32, path: &Path, photo_uuid: Option<&str>) -> AppRequest {
    let name = path.file_name().unwrap().to_str().unwrap().to_string();
    AppRequest::ExportFile(ExportFile {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        index,
        path: path.to_path_buf(),
        name,
        width: Some(1000),
        height: Some(800),
        captured: None,
        photo_uuid: photo_uuid.map(str::to_string),
        catalog: None,
    })
}

fn end_req(delivery: &str, files: u32, cancelled: bool) -> AppRequest {
    AppRequest::ExportEnd(ExportEnd {
        delivery: delivery.into(),
        destination: DESTINATION_ID.into(),
        files,
        cancelled,
    })
}

fn find_control<'a>(controls: &'a [Control], id: &str) -> Option<&'a Control> {
    for c in controls {
        if c.id.as_deref() == Some(id) {
            return Some(c);
        }
        if let ControlKind::Section { controls, .. } = &c.kind
            && let Some(found) = find_control(controls, id)
        {
            return Some(found);
        }
    }
    None
}

fn collect_texts(controls: &[Control], out: &mut Vec<String>) {
    for c in controls {
        if let Some(l) = &c.label {
            out.push(l.clone());
        }
        if let Some(h) = &c.help {
            out.push(h.clone());
        }
        match &c.kind {
            ControlKind::Section {
                title, controls, ..
            } => {
                out.push(title.clone());
                collect_texts(controls, out);
            }
            ControlKind::Label { text } | ControlKind::Help { text } => out.push(text.clone()),
            ControlKind::Button { title } => out.push(title.clone()),
            _ => {}
        }
    }
}

fn latest_panel_update(recorded: &[Recorded]) -> Option<Vec<Control>> {
    recorded.iter().rev().find_map(|r| match r {
        Recorded::Event { name, params } if name == "panel-update" => {
            let update: PanelUpdate = serde_json::from_value(params.clone()).ok()?;
            (update.panel == PANEL_ID).then_some(update.controls)
        }
        _ => None,
    })
}

fn count_panel_updates(recorded: &[Recorded]) -> usize {
    recorded
        .iter()
        .filter(|r| matches!(r, Recorded::Event { name, .. } if name == "panel-update"))
        .count()
}

#[test]
fn manifest_parses_and_matches_program() {
    let manifest = Manifest::parse(include_str!("../../../rawmakase-extension.toml")).unwrap();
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
    assert_eq!(dest.options.len(), 3);
    assert_eq!(dest.options[0].id, "action");
    assert_eq!(
        dest.options[0].control,
        SettingControl::Segmented(vec!["Update published".into(), "Add to gallery".into()])
    );
    assert_eq!(dest.options[0].default, json!("Update published"));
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

    assert_eq!(manifest.panels.len(), 1);
    assert_eq!(manifest.panels[0].id, PANEL_ID);
    assert_eq!(manifest.panels[0].place, PanelPlace::Preferences);

    let h = Harness::new();
    let expected: Vec<String> = manifest.contributions();
    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log.clone());
    let sign_in = FakeSignIn::new(None);
    let ext = crate::extension(
        move |_, _| Ok(smug.clone() as Arc<dyn SmugMug>),
        move |_| Ok(ledger.clone() as Arc<dyn Ledger>),
        sign_in,
    );
    let host2 = MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
    let mut got = host2.hello().unwrap().implements;
    got.sort();
    let mut want = expected;
    want.sort();
    assert_eq!(got, want);
    host2.finish().unwrap();
    h.host.finish().unwrap();
}

#[test]
fn update_published_follows_exact_backup_and_replacement_order() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG1".into(),
        url: Some("https://nicky.smugmug.com/A/i-IMG1".into()),
    });

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "sunset.jpg", Some("uuid-1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Sent);
    assert!(h.data_dir.path().join("originals").is_dir());
    assert_eq!(
        h.log.snapshot(),
        vec![
            "smug.save_original:/api/v2/image/IMG1:originals",
            "ledger.begin_replacement:/api/v2/image/IMG1",
            "smug.replace:/api/v2/image/IMG1",
            "ledger.finish_replacement:1",
        ]
    );
    h.host.finish().unwrap();
}

#[test]
fn replacement_answered_with_another_image_is_not_marked_finished() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG1".into(),
        url: None,
    });
    h.smug.on_replace(|_, _, _| {
        Ok(RemoteImage {
            uri: "/api/v2/image/OTHER".into(),
            url: None,
        })
    });

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "a.jpg", Some("uuid-1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    let message = ended.files[0].message.as_deref().unwrap();
    assert!(message.contains("/api/v2/image/OTHER"), "{message}");
    assert_eq!(h.ledger.replacements().unwrap()[0].finished, None);
    h.host.finish().unwrap();
}

#[test]
fn failed_backup_or_begin_replacement_prevents_replace() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-1".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG1".into(),
        url: None,
    });
    h.smug
        .on_backup(|_, _, _| Err(SmugError::Refused("md5 mismatch".into())));

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "a.jpg", Some("uuid-1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(h.smug.replace_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        h.log.snapshot(),
        vec!["smug.save_original:/api/v2/image/IMG1:originals"]
    );
    h.host.finish().unwrap();

    // Also verify a failed begin_replacement prevents replace.
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-2".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG2".into(),
        url: None,
    });
    *h2.ledger.begin_repl_err.lock().unwrap() = Some("disk full".into());

    h2.begin(1, json!({"action": "Update published"})).unwrap();
    h2.file(0, "b.jpg", Some("uuid-2")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(ended.files[0].result, Sent::Failed);
    assert_eq!(h2.smug.replace_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        h2.log.snapshot(),
        vec![
            "smug.save_original:/api/v2/image/IMG2:originals",
            "ledger.begin_replacement:/api/v2/image/IMG2",
        ]
    );
    h2.host.finish().unwrap();
}

#[test]
fn update_published_skips_unpublished_and_missing_photo_uuid() {
    let h = Harness::new();
    h.begin(2, json!({"action": "Update published"})).unwrap();
    h.file(0, "new.jpg", Some("uuid-unknown")).unwrap();
    h.file(1, "external.jpg", None).unwrap();
    let ended = h.end(2, false).unwrap();

    assert_eq!(ended.files.len(), 2);
    assert_eq!(ended.files[0].index, 0);
    assert_eq!(ended.files[0].result, Sent::Skipped);
    assert_eq!(ended.files[0].message.as_deref(), Some("not published yet"));
    assert_eq!(ended.files[1].index, 1);
    assert_eq!(ended.files[1].result, Sent::Skipped);
    assert!(
        ended.files[1]
            .message
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    );
    assert_eq!(ended.message, None);
    h.host.finish().unwrap();
}

#[test]
fn multi_gallery_partial_failure_is_reported_honestly() {
    let h = Harness::new();
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-multi".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/IMG-A".into(),
        url: None,
    });
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-multi".into(),
        album: "/api/v2/album/B".into(),
        image: "/api/v2/image/IMG-B".into(),
        url: None,
    });
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "uuid-multi".into(),
        album: "/api/v2/album/C".into(),
        image: "/api/v2/image/IMG-C".into(),
        url: None,
    });
    h.smug.on_replace(|image, _, _| {
        if image == "/api/v2/image/IMG-B" {
            Err(SmugError::NotFound("deleted from gallery B".into()))
        } else {
            Ok(RemoteImage {
                uri: image.to_string(),
                url: None,
            })
        }
    });

    h.begin(1, json!({"action": "Update published"})).unwrap();
    h.file(0, "multi.jpg", Some("uuid-multi")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(msg.contains("2 of 3"), "expected partial count: {msg}");
    assert!(msg.contains("deleted from gallery B"), "{msg}");
    h.host.finish().unwrap();
}

#[test]
fn add_to_gallery_lookup_ambiguity_and_creation() {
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
            uri: "/api/v2/album/B1".into(),
            name: "Iceland".into(),
            url: "https://nicky.smugmug.com/Trips/Iceland".into(),
        },
    ]);

    // Ambiguous name refused in begin, naming both matches.
    let err = h
        .begin(
            1,
            json!({"action": "Add to gallery", "gallery": "Japan", "create-gallery": true}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("2024/Japan"), "{}", err.message);
    assert!(err.message.contains("2025/Japan"), "{}", err.message);

    // URL disambiguates (even with trailing slash and http://).
    h.begin(
        1,
        json!({"action": "Add to gallery", "gallery": "http://nicky.smugmug.com/2025/Japan/"}),
    )
    .unwrap();
    h.file(0, "kyoto.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    assert_eq!(
        ended.location.as_deref(),
        Some("https://nicky.smugmug.com/2025/Japan")
    );
    assert_eq!(h.ledger.all_copies()[0].album, "/api/v2/album/A2");

    // Exact name match works.
    h.host
        .request(begin_req(
            "2",
            h.export_dir.path(),
            1,
            json!({"action": "Add to gallery", "gallery": "Iceland"}),
        ))
        .unwrap();
    let p = h.write_export("vik.jpg");
    h.host.request(file_req("2", 0, &p, Some("u2"))).unwrap();
    h.host.request(end_req("2", 1, false)).unwrap();
    assert_eq!(h.ledger.all_copies()[1].album, "/api/v2/album/B1");

    // Missing gallery refused when create-gallery is off.
    let err = h
        .host
        .request(begin_req(
            "3",
            h.export_dir.path(),
            1,
            json!({"action": "Add to gallery", "gallery": "Patagonia", "create-gallery": false}),
        ))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);

    // Unknown URL is never created even when create-gallery is on.
    let err = h
        .host
        .request(begin_req(
            "4",
            h.export_dir.path(),
            1,
            json!({"action": "Add to gallery", "gallery": "https://nicky.smugmug.com/Missing", "create-gallery": true}),
        ))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidRequest);

    // Missing gallery created when create-gallery is on.
    h.host
        .request(begin_req(
            "5",
            h.export_dir.path(),
            1,
            json!({"action": "Add to gallery", "gallery": "Patagonia", "create-gallery": true}),
        ))
        .unwrap();
    let p = h.write_export("fitz.jpg");
    h.host.request(file_req("5", 0, &p, Some("u3"))).unwrap();
    let ended: ExportEnded =
        serde_json::from_value(h.host.request(end_req("5", 1, false)).unwrap()).unwrap();
    assert_eq!(
        ended.location.as_deref(),
        Some("https://nicky.smugmug.com/Patagonia")
    );
    assert!(
        h.log
            .snapshot()
            .iter()
            .any(|e| e == "smug.create_album:Patagonia")
    );

    h.host.finish().unwrap();
}

#[test]
fn add_to_gallery_replaces_existing_copy_and_reports_record_failure_loudly() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/TARGET".into(),
        name: "Target".into(),
        url: "https://nicky.smugmug.com/Target".into(),
    }]);
    // Photo u-existing is already in TARGET; u-other is in a different album.
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u-existing".into(),
        album: "/api/v2/album/TARGET".into(),
        image: "/api/v2/image/OLD1".into(),
        url: Some("https://nicky.smugmug.com/Target/i-OLD1".into()),
    });
    h.ledger.add_copy(PublishedCopy {
        photo_uuid: "u-other".into(),
        album: "/api/v2/album/OTHER".into(),
        image: "/api/v2/image/OTHER1".into(),
        url: None,
    });

    h.begin(2, json!({"action": "Add to gallery", "gallery": "Target"}))
        .unwrap();
    h.file(0, "existing.jpg", Some("u-existing")).unwrap();
    h.file(1, "newcopy.jpg", Some("u-other")).unwrap();
    let ended = h.end(2, false).unwrap();

    assert!(ended.files.iter().all(|f| f.result == Sent::Sent));
    // u-existing replaced (no upload), u-other uploaded once and recorded straight after.
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.smug.replace_calls.load(Ordering::SeqCst), 1);
    let events = h.log.snapshot();
    let upload_idx = events
        .iter()
        .position(|e| e == "smug.upload:/api/v2/album/TARGET:newcopy.jpg")
        .unwrap();
    let record_idx = events
        .iter()
        .position(|e| e.starts_with("ledger.record:/api/v2/album/TARGET:"))
        .unwrap();
    assert!(record_idx > upload_idx);
    h.host.finish().unwrap();

    // If ledger.record fails after upload, say so loudly with the image URL.
    let h2 = Harness::new();
    h2.smug.set_albums(vec![Album {
        uri: "/api/v2/album/TARGET".into(),
        name: "Target".into(),
        url: "https://nicky.smugmug.com/Target".into(),
    }]);
    h2.smug.on_upload(|_, _, _| {
        Ok(RemoteImage {
            uri: "/api/v2/image/ORPHAN".into(),
            url: Some("https://nicky.smugmug.com/Target/i-ORPHAN".into()),
        })
    });
    *h2.ledger.record_err.lock().unwrap() = Some("sqlite readonly".into());

    h2.begin(1, json!({"action": "Add to gallery", "gallery": "Target"}))
        .unwrap();
    h2.file(0, "orphan.jpg", Some("u-orphan")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(
        msg.contains("https://nicky.smugmug.com/Target/i-ORPHAN"),
        "{msg}"
    );
    assert!(msg.contains("sqlite readonly"), "{msg}");
    assert_eq!(
        ended.files[0].url.as_deref(),
        Some("https://nicky.smugmug.com/Target/i-ORPHAN")
    );
    h2.host.finish().unwrap();
}

#[test]
fn uncertain_upload_fails_without_retry_and_tells_user_to_check_gallery() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Uncertain("connection reset after send".into())));

    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "maybe.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ended.files.len(), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(msg.contains("check the gallery"), "{msg}");
    assert!(h.ledger.all_copies().is_empty());
    h.host.finish().unwrap();

    // Also verify Uncertain on replace is never retried and never calls finish_replacement.
    let h2 = Harness::new();
    h2.ledger.add_copy(PublishedCopy {
        photo_uuid: "u-rep".into(),
        album: "/api/v2/album/A".into(),
        image: "/api/v2/image/R1".into(),
        url: None,
    });
    h2.smug
        .on_replace(|_, _, _| Err(SmugError::Uncertain("timed out waiting for reply".into())));

    h2.begin(1, json!({"action": "Update published"})).unwrap();
    h2.file(0, "rep.jpg", Some("u-rep")).unwrap();
    let ended = h2.end(1, false).unwrap();

    assert_eq!(h2.smug.replace_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ended.files[0].result, Sent::Failed);
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(msg.contains("check the gallery"), "{msg}");
    assert!(
        h2.log
            .snapshot()
            .iter()
            .all(|e| !e.starts_with("ledger.finish_replacement")),
        "must not finish replacement on uncertain result"
    );
    h2.host.finish().unwrap();
}

#[test]
fn begin_requires_api_credentials_and_sign_in() {
    let h = Harness::with_settings(json!({"api-key": "", "api-secret": ""}));
    let err = h.begin(1, json!({})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NeedsSetup);
    h.host.finish().unwrap();

    // Signed-out factory error maps to NeedsSetup.
    let log = Arc::new(CallLog::default());
    let ledger = FakeLedger::new(log);
    let sign_in = FakeSignIn::new(None);
    let ext = extension_with_opener(
        Arc::new(|_, _| Err(SmugError::Auth("not signed in".into()))),
        Arc::new(move |_| Ok(ledger.clone() as Arc<dyn Ledger>)),
        sign_in,
        Arc::new(|_| Ok(())),
    );
    let host = MockHost::start_with_options(ext, ServeOptions { api: 6 }, |_, _| Ok(Value::Null));
    let mut hello = MockHost::hello_params();
    hello.settings = default_settings().as_object().unwrap().clone();
    host.hello_with(hello).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let err = host
        .request(begin_req("1", dir.path(), 1, json!({})))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NeedsSetup);
    assert!(err.message.contains("sign in"), "{}", err.message);
    host.finish().unwrap();
}

#[test]
fn auth_error_and_unreachable_streak_stop_trying_remaining_files() {
    // Auth halts remaining files.
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug
        .on_upload(|_, _, _| Err(SmugError::Auth("token expired".into())));

    h.begin(15, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    for i in 0..15 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let ended = h.end(15, false).unwrap();
    assert_eq!(ended.files.len(), 15);
    assert!(ended.files.iter().all(|f| f.result == Sent::Failed));
    assert!(
        h.smug.upload_calls.load(Ordering::SeqCst) <= 3,
        "at most one call per worker thread"
    );
    h.host.finish().unwrap();

    // Several Unreachable in a row halt remaining files.
    let h2 = Harness::new();
    h2.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h2.smug
        .on_upload(|_, _, _| Err(SmugError::Unreachable("offline".into())));

    h2.begin(20, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    for i in 0..20 {
        h2.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let ended = h2.end(20, false).unwrap();
    assert_eq!(ended.files.len(), 20);
    assert!(ended.files.iter().all(|f| f.result == Sent::Failed));
    let calls = h2.smug.upload_calls.load(Ordering::SeqCst);
    assert!(
        (3..=5).contains(&calls),
        "expected 3..=5 upload attempts before halting, got {calls}"
    );
    h2.host.finish().unwrap();
}

#[test]
fn format_filter_accepts_supported_and_refuses_unsupported() {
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
    h.begin(4, json!({"action": "Add to gallery", "gallery": "Mix"}))
        .unwrap();
    h.file(0, "ok.jpg", Some("u0")).unwrap();
    h.file(1, "ok.HEIC", Some("u1")).unwrap();
    h.file(2, "bad.tif", Some("u2")).unwrap();
    h.file(3, "bad.webp", Some("u3")).unwrap();
    let ended = h.end(4, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 2);
    let by_idx: BTreeMap<u32, Sent> = ended.files.iter().map(|f| (f.index, f.result)).collect();
    assert_eq!(by_idx[&0], Sent::Sent);
    assert_eq!(by_idx[&1], Sent::Sent);
    assert_eq!(by_idx[&2], Sent::Failed);
    assert_eq!(by_idx[&3], Sent::Failed);
    h.host.finish().unwrap();
}

#[test]
fn duplicate_photo_uuid_in_one_delivery_sends_only_the_first() {
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Album".into(),
        url: "https://nicky.smugmug.com/Album".into(),
    }]);
    h.begin(2, json!({"action": "Add to gallery", "gallery": "Album"}))
        .unwrap();
    h.file(0, "first.jpg", Some("same-uuid")).unwrap();
    h.file(1, "second.jpg", Some("same-uuid")).unwrap();
    let ended = h.end(2, false).unwrap();

    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 1);
    let by_idx: BTreeMap<u32, Sent> = ended.files.iter().map(|f| (f.index, f.result)).collect();
    assert_eq!(by_idx[&0], Sent::Sent);
    assert_eq!(by_idx[&1], Sent::Skipped);
    h.host.finish().unwrap();
}

#[test]
fn background_uploads_cap_at_three_and_same_image_never_overlaps() {
    // 1. Verify export.file returns immediately and concurrency caps at 3.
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
    h.smug.on_upload(move |_, _, _| {
        started_clone.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*gate_clone;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = cv.wait_timeout(open, Duration::from_secs(5)).unwrap().0;
        }
        Ok(RemoteImage {
            uri: "/api/v2/image/X".into(),
            url: None,
        })
    });

    h.begin(6, json!({"action": "Add to gallery", "gallery": "Fast"}))
        .unwrap();
    let t0 = Instant::now();
    for i in 0..6 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "export.file must return immediately while uploads block"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(h.smug.peak_total.load(Ordering::SeqCst), 3);

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    h.end(6, false).unwrap();
    assert_eq!(h.smug.peak_total.load(Ordering::SeqCst), 3);
    h.host.finish().unwrap();

    // 2. Two different photo_uuids mapped to the SAME remote image URI never overlap.
    let h2 = Harness::new();
    for uuid in ["uuid-a", "uuid-b", "uuid-c"] {
        h2.ledger.add_copy(PublishedCopy {
            photo_uuid: uuid.into(),
            album: "/api/v2/album/A".into(),
            image: "/api/v2/image/SHARED".into(),
            url: None,
        });
    }
    h2.smug.on_replace(|image, _, _| {
        std::thread::sleep(Duration::from_millis(40));
        Ok(RemoteImage {
            uri: image.to_string(),
            url: None,
        })
    });
    h2.begin(3, json!({"action": "Update published"})).unwrap();
    h2.file(0, "a.jpg", Some("uuid-a")).unwrap();
    h2.file(1, "b.jpg", Some("uuid-b")).unwrap();
    h2.file(2, "c.jpg", Some("uuid-c")).unwrap();
    let ended = h2.end(3, false).unwrap();
    assert!(ended.files.iter().all(|f| f.result == Sent::Sent));
    assert_eq!(h2.smug.peak_for_image("/api/v2/image/SHARED"), 1);
    h2.host.finish().unwrap();
}

#[test]
fn cancelled_export_skips_waiting_and_stop_ends_immediately() {
    // 1. Cancelled export finishes in-flight uploads and skips waiting ones.
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_clone = gate.clone();
    let started = Arc::new(AtomicUsize::new(0));
    let started_clone = started.clone();
    h.smug.on_upload(move |_, _, _| {
        started_clone.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*gate_clone;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = cv.wait_timeout(open, Duration::from_secs(5)).unwrap().0;
        }
        Ok(RemoteImage {
            uri: "/api/v2/image/OK".into(),
            url: None,
        })
    });

    h.begin(5, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    for i in 0..5 {
        h.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let end_id = h.host.send_request(end_req("1", 5, true));
    h.host
        .wait_for(|r| r.iter().any(|e| matches!(e, Recorded::Progress { .. })));
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let ended: ExportEnded = serde_json::from_value(h.host.wait(end_id).unwrap()).unwrap();
    let skipped: Vec<_> = ended
        .files
        .iter()
        .filter(|f| f.result == Sent::Skipped)
        .collect();
    assert_eq!(skipped.len(), 2);
    assert!(
        skipped
            .iter()
            .all(|f| f.message.as_deref() == Some("the export was cancelled"))
    );
    assert_eq!(h.smug.upload_calls.load(Ordering::SeqCst), 3);
    h.host.finish().unwrap();

    // 2. Stop cancels export.end promptly and flips the worker stop flag.
    let h2 = Harness::new();
    h2.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    let saw_stop = Arc::new(AtomicBool::new(false));
    let saw_stop_clone = saw_stop.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let entered_clone = entered.clone();
    h2.smug.on_upload(move |_, _, stop| {
        entered_clone.fetch_add(1, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if stop.load(Ordering::Relaxed) {
            saw_stop_clone.store(true, Ordering::SeqCst);
            Err(SmugError::Cancelled)
        } else {
            Ok(RemoteImage {
                uri: "/api/v2/image/LATE".into(),
                url: None,
            })
        }
    });

    h2.begin(5, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    for i in 0..5 {
        h2.file(i, &format!("{i}.jpg"), Some(&format!("u{i}")))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) < 3 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let end_id = h2.host.send_request(end_req("1", 5, false));
    h2.host
        .wait_for(|r| r.iter().any(|e| matches!(e, Recorded::Progress { .. })));
    let t_cancel = Instant::now();
    h2.host.cancel(end_id);
    let err = h2.host.wait(end_id).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(t_cancel.elapsed() < Duration::from_secs(2));
    h2.host.event(AppEvent::ExportStopped(ExportStopped {
        delivery: "1".into(),
        destination: DESTINATION_ID.into(),
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !saw_stop.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h2.smug.upload_calls.load(Ordering::SeqCst), 3);
    h2.host.finish().unwrap();
}

#[test]
fn results_compact_to_protocol_line_and_redact_secrets() {
    // 1. Pack thousands of results into one protocol line.
    let mut all = BTreeMap::new();
    for i in 0..10_000u32 {
        all.insert(
            i,
            crate::delivery::test_recorded(
                if i % 2 == 0 { Sent::Sent } else { Sent::Failed },
                Some("something went wrong with this photo".into()),
                Some(format!("/api/v2/image/I{i}")),
                Some(format!("https://nicky.smugmug.com/i-I{i}")),
            ),
        );
    }
    let packed = pack_results(&all, MAX_LINE - 4096).unwrap();
    assert_eq!(packed.len(), 5_000, "sent files dropped, all failed kept");
    let answer = ExportEnded {
        files: packed,
        ..Default::default()
    };
    answer.validate().unwrap();
    assert!(serde_json::to_string(&answer).unwrap().len() < MAX_LINE - 2048);

    // 2. API secret never leaks in delivery errors.
    let h = Harness::new();
    h.smug.set_albums(vec![Album {
        uri: "/api/v2/album/A".into(),
        name: "Trip".into(),
        url: "https://nicky.smugmug.com/Trip".into(),
    }]);
    h.smug.on_upload(|_, _, _| {
        Err(SmugError::Refused(
            "bad sig with super-secret-value-xyz inside".into(),
        ))
    });
    h.begin(1, json!({"action": "Add to gallery", "gallery": "Trip"}))
        .unwrap();
    h.file(0, "a.jpg", Some("u1")).unwrap();
    let ended = h.end(1, false).unwrap();
    let msg = ended.files[0].message.as_deref().unwrap();
    assert!(!msg.contains("super-secret-value-xyz"), "{msg}");
    assert!(msg.contains("[redacted]"), "{msg}");
    h.host.finish().unwrap();
}

#[test]
fn panel_sign_in_and_sign_out_run_without_blocking_request_loop() {
    let log = Arc::new(CallLog::default());
    let smug = FakeSmug::new(log.clone());
    let ledger = FakeLedger::new(log.clone());
    let sign_in = FakeSignIn::new(None);

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_clone = gate.clone();
    let sign_in_ref = sign_in.clone();
    sign_in.on_start(move |_, _| {
        let gate_inner = gate_clone.clone();
        let sign_in_inner = sign_in_ref.clone();
        Ok(PendingSignIn::new(
            "https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=tok1",
            move |_stop| {
                let (lock, cv) = &*gate_inner;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = cv.wait_timeout(ready, Duration::from_secs(5)).unwrap().0;
                }
                *sign_in_inner.signed_in.lock().unwrap() = Some("nicky".into());
                Ok("nicky".into())
            },
        ))
    });

    let h = Harness::from_parts(default_settings(), log, smug, ledger, sign_in);
    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(find_control(&controls, "sign-in").is_some());
    assert!(find_control(&controls, "sign-out").is_none());

    // Clicking Sign in returns immediately while wait() is still blocked.
    let t0 = Instant::now();
    let controls = h.host.click(PANEL_ID, "sign-in").unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    validate_controls(&controls).unwrap();
    assert!(find_control(&controls, "cancel-sign-in").is_some());

    // Wait for browser opener to receive the authorize URL.
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.opened_urls.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        *h.opened_urls.lock().unwrap(),
        vec!["https://api.smugmug.com/services/oauth/1.0a/authorize?oauth_token=tok1"]
    );

    // Release wait() and expect a panel-update showing the signed-in name.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&recorded).unwrap();
    validate_controls(&updated).unwrap();
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(texts.iter().any(|t| t == "nicky"), "{texts:?}");
    assert!(find_control(&updated, "sign-out").is_some());

    // Sign out clears signed-in state.
    let controls = h.host.click(PANEL_ID, "sign-out").unwrap();
    validate_controls(&controls).unwrap();
    assert!(find_control(&controls, "sign-in").is_some());
    assert_eq!(h.sign_in.sign_out_calls.load(Ordering::SeqCst), 1);
    h.host.finish().unwrap();
}

#[test]
fn panel_lightroom_check_then_import_flow() {
    let h = Harness::new();
    let fail_check = Arc::new(AtomicBool::new(true));
    let fail_check_clone = fail_check.clone();
    h.ledger.on_import(move |_lr, _rm, apply| {
        if !apply && fail_check_clone.load(Ordering::SeqCst) {
            return Err("cannot read Lightroom catalog".into());
        }
        Ok(MatchReport {
            published: 12,
            matched: 10,
            photos: 8,
            galleries: 2,
            other_services: 1,
            already_known: 2,
            problems: vec!["IMG_0099.CR3: not found in RAWmakase catalog".into()],
        })
    });

    // Initially both Check and Import are disabled.
    let controls = h.host.open_panel(PANEL_ID).unwrap();
    validate_controls(&controls).unwrap();
    assert!(find_control(&controls, "check").unwrap().disabled);
    assert!(find_control(&controls, "import").unwrap().disabled);

    // Choose both files -> Check enabled, Import still disabled.
    let controls = h
        .host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/one.lrcat"))
        .unwrap();
    assert!(find_control(&controls, "check").unwrap().disabled);
    let controls = h
        .host
        .change(PANEL_ID, "rawmakase-catalog", json!("/tmp/one.rawmakase"))
        .unwrap();
    validate_controls(&controls).unwrap();
    assert!(!find_control(&controls, "check").unwrap().disabled);
    assert!(find_control(&controls, "import").unwrap().disabled);

    // Blocking check error -> Import stays disabled even if clicked directly.
    let controls = h.host.click(PANEL_ID, "check").unwrap();
    validate_controls(&controls).unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 1);
    let updated = latest_panel_update(&recorded).unwrap();
    validate_controls(&updated).unwrap();
    assert!(find_control(&updated, "import").unwrap().disabled);
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("cannot read Lightroom catalog")),
        "{texts:?}"
    );
    // Direct click on import must be a no-op (no apply=true call).
    h.host.click(PANEL_ID, "import").unwrap();
    assert!(
        h.ledger
            .import_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, apply)| !apply)
    );

    // Clean check -> dry-run report shown, Import enabled!
    fail_check.store(false, Ordering::SeqCst);
    h.host.click(PANEL_ID, "check").unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 2);
    let updated = latest_panel_update(&recorded).unwrap();
    validate_controls(&updated).unwrap();
    assert!(!find_control(&updated, "import").unwrap().disabled);
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Matched 10 copies of 8 photos")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("IMG_0099.CR3")),
        "{texts:?}"
    );

    // Changing either file disables Import until re-checked.
    let controls = h
        .host
        .change(PANEL_ID, "lightroom-catalog", json!("/tmp/two.lrcat"))
        .unwrap();
    validate_controls(&controls).unwrap();
    assert!(find_control(&controls, "import").unwrap().disabled);

    // Re-checking the new pair enables Import; clicking Import applies it and updates known count.
    h.host.click(PANEL_ID, "check").unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 3);
    let updated = latest_panel_update(&recorded).unwrap();
    assert!(!find_control(&updated, "import").unwrap().disabled);

    // The fake import writes nothing, so stand in for the copies it would record.
    for (photo, image) in [("u1", "I1"), ("u1", "I2"), ("u2", "I3")] {
        h.ledger.add_copy(PublishedCopy {
            photo_uuid: photo.into(),
            album: "/api/v2/album/A".into(),
            image: format!("/api/v2/image/{image}"),
            url: None,
        });
    }
    h.host.click(PANEL_ID, "import").unwrap();
    let recorded = h.host.wait_for(|r| count_panel_updates(r) >= 4);
    let updated = latest_panel_update(&recorded).unwrap();
    validate_controls(&updated).unwrap();
    assert!(find_control(&updated, "import").unwrap().disabled);
    let mut texts = Vec::new();
    collect_texts(&updated, &mut texts);
    assert!(
        texts.iter().any(|t| t.contains("Imported 10 copies")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t == "2 photos"), "{texts:?}");

    let calls = h.ledger.import_calls.lock().unwrap();
    let last = calls.last().unwrap();
    assert_eq!(last.0, PathBuf::from("/tmp/two.lrcat"));
    assert_eq!(last.1, PathBuf::from("/tmp/one.rawmakase"));
    assert!(last.2, "last call must be apply=true");

    h.host.finish().unwrap();
}
