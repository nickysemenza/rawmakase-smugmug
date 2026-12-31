use base64::prelude::*;
use contract::{AccessToken, ApiKey, SmugError, SmugMug};
use md_5::{Digest, Md5};
use serde_json::json;
use smugmug_client::{Client, Endpoints, SignIn};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum Reply {
    Http {
        status: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    DropAfterBody,
}

impl Reply {
    fn json(value: serde_json::Value) -> Self {
        Self::Http {
            status: "200 OK",
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&value).unwrap(),
        }
    }

    fn text(status: &'static str, body: &str) -> Self {
        Self::Http {
            status,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    fn bytes(status: &'static str, headers: Vec<(String, String)>, body: Vec<u8>) -> Self {
        Self::Http {
            status,
            headers,
            body,
        }
    }
}

struct FakeServer {
    origin: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedRequest) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_bg = captured.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let captured = captured_bg.clone();
                        let handler = handler.clone();
                        thread::spawn(move || handle_conn(stream, captured, handler));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin: format!("http://{addr}"),
            captured,
            stop,
            handle: Some(handle),
        }
    }

    fn start_stalling(
        read_bytes: usize,
        on_partial: Arc<dyn Fn() + Send + Sync>,
        release: Arc<AtomicBool>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let on_partial = on_partial.clone();
                        let release = release.clone();
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 4096];
                            while raw.len() < read_bytes {
                                match stream.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                                }
                            }
                            on_partial();
                            while !release.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin: format!("http://{addr}"),
            captured,
            stop,
            handle: Some(handle),
        }
    }

    fn endpoints(&self) -> Endpoints {
        Endpoints {
            api: self.origin.clone(),
            upload: self.origin.clone(),
            oauth: self.origin.clone(),
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn<F>(
    mut stream: TcpStream,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    handler: Arc<F>,
) where
    F: Fn(&CapturedRequest) -> Reply,
{
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };

    let header_text = std::str::from_utf8(&raw[..header_end - 4]).unwrap();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let target = parts.next().unwrap().to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end..].to_vec();

    while body.len() < content_length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(content_length);

    let req = CapturedRequest {
        method,
        target,
        headers,
        body,
    };
    captured.lock().unwrap().push(req.clone());

    match handler(&req) {
        Reply::Http {
            status,
            headers,
            body,
        } => {
            let mut resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str("\r\n");
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
        Reply::DropAfterBody => {
            drop(stream);
        }
    }
}

fn test_keys() -> (ApiKey, AccessToken) {
    (
        ApiKey {
            key: "consumer-key".into(),
            secret: "consumer-secret".into(),
        },
        AccessToken {
            token: "access-token".into(),
            secret: "access-secret".into(),
        },
    )
}

fn test_client(endpoints: Endpoints) -> Client {
    let (key, token) = test_keys();
    Client::with_endpoints(key, token, endpoints)
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(10))
}

fn album_json_with_privacy(key: &str, name: &str, privacy: &str) -> serde_json::Value {
    json!({
        "Uri": format!("/api/v2/album/{key}"),
        "AlbumKey": key,
        "AllowDownloads": true,
        "Name": name,
        "UrlName": name,
        "WebUri": format!("https://member.smugmug.com/{key}"),
        "Privacy": privacy,
        "ImageCount": 0,
        "ImagesLastUpdated": "2026-01-01T00:00:00Z",
        "LastUpdated": "2026-01-01T00:00:00Z",
        "Uris": {}
    })
}

fn album_json(key: &str, name: &str) -> serde_json::Value {
    album_json_with_privacy(key, name, "Unlisted")
}

fn image_json(archived_uri: &str, size: u64, md5_hex: &str, file_name: &str) -> serde_json::Value {
    json!({
        "Uri": "/api/v2/image/Img1-0",
        "Title": "Original",
        "Altitude": 0,
        "Format": "JPG",
        "FileName": file_name,
        "ImageKey": "Img1",
        "KeywordArray": [],
        "ArchivedUri": archived_uri,
        "ArchivedMD5": md5_hex,
        "ArchivedSize": size,
        "Processing": false,
        "IsVideo": false,
        "Hidden": false,
        "Watermarked": false,
        "DateTimeUploaded": "2026-01-01T00:00:00Z",
        "LastUpdated": "2026-01-01T00:00:00Z"
    })
}

fn send_raw_http_get(callback_url: &str, path_and_query: &str) -> String {
    let host_port = callback_url
        .strip_prefix("http://")
        .unwrap()
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(host_port).unwrap();
    let req =
        format!("GET {path_and_query} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    resp
}

#[test]
fn signin_loopback_success() {
    let server = FakeServer::start(|req| {
        if req.target == "/services/oauth/1.0a/getRequestToken/" {
            assert_eq!(req.method, "GET");
            let auth = req.headers.get("authorization").unwrap();
            assert!(auth.contains("oauth_callback=\"http%3A%2F%2F127.0.0.1%3A"));
            assert!(
                req.headers
                    .get("user-agent")
                    .unwrap()
                    .starts_with("rawmakase-smugmug/")
            );
            Reply::text(
                "200 OK",
                "oauth_token=reqtok123&oauth_token_secret=reqsec456&oauth_callback_confirmed=true",
            )
        } else if req.target == "/services/oauth/1.0a/getAccessToken/" {
            assert_eq!(req.method, "GET");
            let auth = req.headers.get("authorization").unwrap();
            assert!(auth.contains("oauth_token=\"reqtok123\""));
            assert!(auth.contains("oauth_verifier=\"654321\""));
            Reply::text("200 OK", "oauth_token=finaltok&oauth_token_secret=finalsec")
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let (api_key, _) = test_keys();
    let sign_in = SignIn::start_with_endpoints(api_key, server.endpoints()).unwrap();
    assert!(!sign_in.is_oob());
    assert!(sign_in.authorize_url().contains("oauth_token=reqtok123"));
    assert!(sign_in.authorize_url().contains("access=Full"));
    assert!(sign_in.authorize_url().contains("permissions=Modify"));

    let cb = sign_in.callback_url().unwrap().to_string();
    let browser = thread::spawn(move || {
        // Browsers often probe favicon first; listener should ignore it.
        let fav = send_raw_http_get(&cb, "/favicon.ico");
        assert!(fav.starts_with("HTTP/1.1 404"));
        send_raw_http_get(&cb, "/?oauth_token=reqtok123&oauth_verifier=654321")
    });

    let stop = AtomicBool::new(false);
    let token = sign_in.wait(&stop, Duration::from_secs(5)).unwrap();
    let page = browser.join().unwrap();
    assert!(page.starts_with("HTTP/1.1 200 OK"));
    assert!(page.contains("You can close this tab"));
    assert_eq!(token.token, "finaltok");
    assert_eq!(token.secret, "finalsec");
}

#[test]
fn signin_wrong_token_rejected() {
    let server = FakeServer::start(|req| {
        if req.target == "/services/oauth/1.0a/getRequestToken/" {
            Reply::text(
                "200 OK",
                "oauth_token=expectedtok&oauth_token_secret=reqsec&oauth_callback_confirmed=true",
            )
        } else {
            panic!("should not exchange access token on mismatched oauth_token");
        }
    });

    let (api_key, _) = test_keys();
    let sign_in = SignIn::start_with_endpoints(api_key, server.endpoints()).unwrap();
    let cb = sign_in.callback_url().unwrap().to_string();
    let browser = thread::spawn(move || {
        send_raw_http_get(&cb, "/?oauth_token=wrongtok&oauth_verifier=111111")
    });

    let stop = AtomicBool::new(false);
    let err = sign_in.wait(&stop, Duration::from_secs(5)).err().unwrap();
    let page = browser.join().unwrap();
    assert!(page.starts_with("HTTP/1.1 400"));
    assert!(matches!(err, SmugError::Auth(_)));
}

#[test]
fn signin_timeout_and_stop() {
    let server = FakeServer::start(|_| {
        Reply::text(
            "200 OK",
            "oauth_token=tok&oauth_token_secret=sec&oauth_callback_confirmed=true",
        )
    });

    let (api_key, _) = test_keys();
    let sign_in = SignIn::start_with_endpoints(api_key.clone(), server.endpoints()).unwrap();
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let err = sign_in
        .wait(&stop, Duration::from_millis(80))
        .err()
        .unwrap();
    assert!(matches!(err, SmugError::Auth(_)));
    assert!(start.elapsed() < Duration::from_secs(2));

    let sign_in2 = SignIn::start_with_endpoints(api_key, server.endpoints()).unwrap();
    let stop2 = Arc::new(AtomicBool::new(false));
    let stop_flag = stop2.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        stop_flag.store(true, Ordering::Relaxed);
    });
    let err2 = sign_in2.wait(&stop2, Duration::from_secs(5)).err().unwrap();
    assert_eq!(err2, SmugError::Cancelled);
}

#[test]
fn signin_falls_back_to_oob_when_loopback_refused() {
    let server = FakeServer::start(|req| {
        if req.target == "/services/oauth/1.0a/getRequestToken/" {
            let auth = req.headers.get("authorization").unwrap();
            if auth.contains("oauth_callback=\"oob\"") {
                Reply::text(
                    "200 OK",
                    "oauth_token=oobtok&oauth_token_secret=oobsec&oauth_callback_confirmed=true",
                )
            } else {
                Reply::text("400 Bad Request", "oauth_problem=callback_refused")
            }
        } else if req.target == "/services/oauth/1.0a/getAccessToken/" {
            let auth = req.headers.get("authorization").unwrap();
            assert!(auth.contains("oauth_verifier=\"123456\""));
            Reply::text("200 OK", "oauth_token=acc&oauth_token_secret=sec")
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let (api_key, _) = test_keys();
    let sign_in = SignIn::start_with_endpoints(api_key, server.endpoints()).unwrap();
    assert!(sign_in.is_oob());
    let token = sign_in.finish_with_code(" 123456 ").unwrap();
    assert_eq!(token.token, "acc");
    assert_eq!(token.secret, "sec");
}

#[test]
fn whoami_pagination_and_create_unlisted_album() {
    let server = FakeServer::start(|req| {
        if req.target.starts_with("/api/v2!authuser") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "User": {
                        "Uri": "/api/v2/user/nick",
                        "Name": "Nicky",
                        "NickName": "nick",
                        "WebUri": "https://nick.smugmug.com",
                        "Uris": {
                            "Node": "/api/v2/node/root1",
                            "UserAlbums": "/api/v2/user/nick!albums"
                        }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/user/nick!albums")
            && !req.target.contains("start=2")
        {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Album": [album_json("A1", "One")],
                    "Pages": { "NextPage": "/api/v2/user/nick!albums?start=2&count=1" }
                }
            }))
        } else if req.target.starts_with("/api/v2/user/nick!albums") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Album": [album_json("A2", "Two")],
                    "Pages": {}
                }
            }))
        } else if req.target.starts_with("/api/v2/node/root1!children") && req.method == "POST" {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["Type"], "Album");
            assert_eq!(body["Name"], "Trips");
            assert_eq!(body["Privacy"], "Unlisted");
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": {
                        "Uri": "/api/v2/node/n2",
                        "Name": "Trips",
                        "UrlName": "Trips",
                        "WebUri": "https://nick.smugmug.com/Trips",
                        "Privacy": "Unlisted",
                        "HasChildren": false,
                        "IsRoot": false,
                        "NodeID": "n2",
                        "Type": "Album",
                        "DateAdded": "2026-01-01T00:00:00Z",
                        "DateModified": "2026-01-01T00:00:00Z",
                        "Uris": { "Album": "/api/v2/album/NewAlb" }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/node/root1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": {
                        "Uri": "/api/v2/node/root1",
                        "Name": "Root",
                        "UrlName": "root",
                        "WebUri": "https://nick.smugmug.com",
                        "Privacy": "Public",
                        "HasChildren": true,
                        "IsRoot": true,
                        "NodeID": "root1",
                        "Type": "Folder",
                        "DateAdded": "2026-01-01T00:00:00Z",
                        "DateModified": "2026-01-01T00:00:00Z",
                        "Uris": { "ChildNodes": "/api/v2/node/root1!children" }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/album/NewAlb") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("NewAlb", "Trips") }
            }))
        } else {
            Reply::text("404 Not Found", "unknown")
        }
    });

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);
    assert_eq!(client.whoami().unwrap(), "nick");

    let albums = client.albums(&stop).unwrap();
    assert_eq!(albums.len(), 2);
    assert_eq!(albums[0].uri, "/api/v2/album/A1");
    assert_eq!(albums[1].name, "Two");

    let created = client.create_album("Trips", &stop).unwrap();
    assert_eq!(created.uri, "/api/v2/album/NewAlb");
    assert_eq!(created.name, "Trips");
}

#[test]
fn upload_headers_md5_and_replace_sends_no_metadata_headers() {
    let server = FakeServer::start(|_| {
        Reply::json(json!({
            "stat": "ok",
            "method": "smugmug.images.upload",
            "Image": {
                "ImageUri": "/api/v2/image/ImgKey9-2",
                "URL": "https://nick.smugmug.com/Photos/i-ImgKey9"
            }
        }))
    });

    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("export.jpg");
    let data = b"jpeg-file-contents-for-md5-check".to_vec();
    std::fs::write(&file_path, &data).unwrap();
    let expected_md5 = BASE64_STANDARD.encode(Md5::digest(&data));

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);

    let uploaded = client
        .upload("/api/v2/album/Alb1", &file_path, &stop)
        .unwrap();
    assert_eq!(uploaded.uri, "/api/v2/image/ImgKey9");
    assert_eq!(
        uploaded.url.as_deref(),
        Some("https://nick.smugmug.com/Photos/i-ImgKey9")
    );

    let replaced = client
        .replace("/api/v2/image/ImgKey9", &file_path, &stop)
        .unwrap();
    assert_eq!(replaced.uri, "/api/v2/image/ImgKey9");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);

    // Upload request headers & MD5
    let up = &reqs[0];
    assert_eq!(up.body, data);
    assert_eq!(up.headers.get("content-md5").unwrap(), &expected_md5);
    assert_eq!(
        up.headers.get("content-length").unwrap(),
        &data.len().to_string()
    );
    assert_eq!(up.headers.get("x-smug-version").unwrap(), "v2");
    assert_eq!(up.headers.get("x-smug-responsetype").unwrap(), "JSON");
    assert_eq!(up.headers.get("x-smug-filename").unwrap(), "export.jpg");
    assert_eq!(
        up.headers.get("x-smug-albumuri").unwrap(),
        "/api/v2/album/Alb1"
    );
    assert!(
        up.headers
            .get("user-agent")
            .unwrap()
            .starts_with("rawmakase-smugmug/")
    );
    assert!(
        up.headers
            .get("authorization")
            .unwrap()
            .starts_with("OAuth ")
    );

    // Replace request sends X-Smug-ImageUri and NO metadata headers
    let rep = &reqs[1];
    assert_eq!(
        rep.headers.get("x-smug-imageuri").unwrap(),
        "/api/v2/image/ImgKey9"
    );
    assert!(!rep.headers.contains_key("x-smug-albumuri"));
    assert!(!rep.headers.contains_key("x-smug-title"));
    assert!(!rep.headers.contains_key("x-smug-caption"));
    assert!(!rep.headers.contains_key("x-smug-keywords"));
    assert!(!rep.headers.contains_key("x-smug-hidden"));
}

#[test]
fn upload_200_with_failure_stat_maps_to_refused_not_found_and_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, b"bytes").unwrap();
    let stop = AtomicBool::new(false);

    // Refused
    let s1 = FakeServer::start(|_| {
        Reply::json(json!({ "stat": "fail", "code": 64, "message": "unknown file type" }))
    });
    let err1 = test_client(s1.endpoints())
        .upload("/api/v2/album/A", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err1, SmugError::Refused(_)));

    // NotFound
    let s2 = FakeServer::start(|_| {
        Reply::json(json!({ "stat": "fail", "code": 404, "message": "album not found" }))
    });
    let err2 = test_client(s2.endpoints())
        .upload("/api/v2/album/Missing", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err2, SmugError::NotFound(_)));

    // Auth
    let s3 = FakeServer::start(|_| {
        Reply::json(json!({ "stat": "fail", "code": 401, "message": "invalid token" }))
    });
    let err3 = test_client(s3.endpoints())
        .upload("/api/v2/album/A", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err3, SmugError::Auth(_)));
}

#[test]
fn connection_dropped_after_body_gives_uncertain_with_single_upload_request() {
    let server = FakeServer::start(|_| Reply::DropAfterBody);
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, vec![0xAB; 128 * 1024]).unwrap();

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);
    let err = client
        .upload("/api/v2/album/A", &file_path, &stop)
        .unwrap_err();

    assert!(matches!(err, SmugError::Uncertain(_)));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn stop_interrupts_upload_mid_transfer() {
    let stop = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let stop_for_server = stop.clone();
    let release_for_server = release.clone();

    let server = FakeServer::start_stalling(
        4096,
        Arc::new(move || {
            stop_for_server.store(true, Ordering::Relaxed);
        }),
        release_for_server,
    );

    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("big.jpg");
    // Large enough to exceed socket write buffers so the upload stays in-flight while server stalls.
    std::fs::write(&file_path, vec![0x55; 4 * 1024 * 1024]).unwrap();

    let client = test_client(server.endpoints());
    let started = Instant::now();
    let err = client
        .upload("/api/v2/album/A", &file_path, &stop)
        .unwrap_err();
    release.store(true, Ordering::Relaxed);

    // Part of it was sent, so it can't claim nothing happened.
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn save_original_wrong_md5_leaves_no_file_and_good_download_sanitizes_name() {
    let payload = b"true-original-bytes-for-backup".to_vec();
    let good_md5: String = Md5::digest(&payload)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    // Wrong MD5 server
    let payload_bad = payload.clone();
    let bad_server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            let host = req.headers.get("host").unwrap();
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Image": image_json(
                        &format!("http://{host}/archive.jpg"),
                        payload_bad.len() as u64,
                        "00000000000000000000000000000000",
                        "photo.jpg"
                    )
                }
            }))
        } else {
            Reply::bytes("200 OK", vec![], payload_bad.clone())
        }
    });

    let folder = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);
    let err = test_client(bad_server.endpoints())
        .save_original("/api/v2/image/Img1", folder.path(), &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Uncertain(_)));
    assert_eq!(
        std::fs::read_dir(folder.path()).unwrap().count(),
        0,
        "wrong MD5 must leave no file (including temp files) behind"
    );

    // Good download with hostile FileName + external host (no OAuth sent to external host)
    let payload_ext = payload.clone();
    let ext_server =
        FakeServer::start(move |_| Reply::bytes("200 OK", vec![], payload_ext.clone()));
    let ext_url = format!("{}/original.jpg", ext_server.origin);
    let payload_len = payload.len() as u64;
    let good_md5_bg = good_md5.clone();
    let good_server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Image": image_json(&ext_url, payload_len, &good_md5_bg, "../../evil/name.jpg")
                }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let client = test_client(good_server.endpoints());
    let first = client
        .save_original("/api/v2/image/Img1", folder.path(), &stop)
        .unwrap();
    assert_eq!(first.path.parent().unwrap(), folder.path());
    assert_eq!(first.path.file_name().unwrap(), "name.jpg");
    assert_eq!(first.md5, good_md5);
    assert_eq!(std::fs::read(&first.path).unwrap(), payload);

    // Second save produces a unique filename without clobbering the first.
    let second = client
        .save_original("/api/v2/image/Img1", folder.path(), &stop)
        .unwrap();
    assert_ne!(first.path, second.path);
    assert_eq!(second.path.file_name().unwrap(), "name-1.jpg");
    assert_eq!(second.md5, good_md5);

    // External archive host must not receive OAuth credentials.
    let ext_reqs = ext_server.requests();
    assert_eq!(ext_reqs.len(), 2);
    assert!(
        ext_reqs
            .iter()
            .all(|r| !r.headers.contains_key("authorization"))
    );
}

#[test]
fn a_file_is_sent_once_and_a_503_leaves_it_uncertain() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("photo.jpg");
    std::fs::write(&file, vec![0xAB; 128 * 1024]).unwrap();
    let stop = AtomicBool::new(false);
    for (status, uncertain) in [
        ("503 Service Unavailable", true),
        ("429 Too Many Requests", false),
    ] {
        let server = FakeServer::start(move |_| {
            let retry = vec![("Retry-After".into(), "0".into())];
            Reply::bytes(status, retry, b"later".to_vec())
        });
        let client = test_client(server.endpoints());
        for sent in [
            client.upload("/api/v2/album/Alb1", &file, &stop),
            client.replace("/api/v2/image/K1", &file, &stop),
        ] {
            let err = sent.unwrap_err();
            match uncertain {
                true => assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}"),
                false => assert!(matches!(err, SmugError::Unreachable(_)), "{err:?}"),
            }
        }
        assert_eq!(server.requests().len(), 2, "{status}");
    }
}

#[test]
fn replace_never_retries_after_uncertain_drop() {
    let server = FakeServer::start(|_| Reply::DropAfterBody);
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, vec![0xAB; 128 * 1024]).unwrap();

    let err = test_client(server.endpoints())
        .replace("/api/v2/image/K1", &file_path, &AtomicBool::new(false))
        .unwrap_err();

    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_silent_server_is_given_up_on() {
    let release = Arc::new(AtomicBool::new(false));
    let server = FakeServer::start_stalling(1, Arc::new(|| {}), release.clone());
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, b"bytes").unwrap();
    let limit = Duration::from_millis(100);
    let client = test_client(server.endpoints()).with_limits(limit, limit);

    let upload = client.upload("/api/v2/album/A", &file_path, &AtomicBool::new(false));
    let read = client.whoami();
    release.store(true, Ordering::Relaxed);

    assert!(matches!(upload, Err(SmugError::Uncertain(_))), "{upload:?}");
    assert!(matches!(read, Err(SmugError::Uncertain(_))), "{read:?}");
}

#[test]
fn save_original_validates_identity_photo_processing_size_and_md5() {
    let payload = b"valid-photo-bytes".to_vec();
    let good_md5: String = Md5::digest(&payload)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let upper_md5 = good_md5.to_ascii_uppercase();
    let stop = AtomicBool::new(false);

    // Helper: serve one customized Image JSON + payload.
    let run_case = |mutate: Box<dyn Fn(&mut serde_json::Value) + Send + Sync>| {
        let p = payload.clone();
        let md5 = upper_md5.clone();
        let server = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2/image/Img1") {
                let host = req.headers.get("host").unwrap();
                let mut img = image_json(
                    &format!("http://{host}/orig.jpg"),
                    p.len() as u64,
                    &md5,
                    "photo.jpg",
                );
                mutate(&mut img);
                Reply::json(json!({
                    "Code": 200,
                    "Message": "Ok",
                    "Response": { "Image": img }
                }))
            } else {
                Reply::bytes("200 OK", vec![], p.clone())
            }
        });
        let folder = tempfile::tempdir().unwrap();
        let res = test_client(server.endpoints()).save_original(
            "/api/v2/image/Img1",
            folder.path(),
            &stop,
        );
        let remaining = std::fs::read_dir(folder.path()).unwrap().count();
        (res, remaining)
    };

    // Uppercase ArchivedMD5 succeeds and returns lowercase Saved.md5.
    let (ok, count) = run_case(Box::new(|_| {}));
    let saved = ok.unwrap();
    assert_eq!(saved.md5, good_md5);
    assert_eq!(count, 1);

    // Wrong ImageKey -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["ImageKey"] = json!("OtherKey");
    }));
    assert!(res.is_err(), "wrong ImageKey must fail");
    assert_eq!(count, 0);

    // Wrong canonical Uri -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["Uri"] = json!("/api/v2/image/OtherKey-0");
    }));
    assert!(res.is_err(), "wrong Uri must fail");
    assert_eq!(count, 0);

    // Video -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["IsVideo"] = json!(true);
    }));
    assert!(res.is_err(), "video must fail");
    assert_eq!(count, 0);

    // Processing -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["Processing"] = json!(true);
    }));
    assert!(res.is_err(), "processing image must fail");
    assert_eq!(count, 0);

    // Missing ArchivedSize -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img.as_object_mut().unwrap().remove("ArchivedSize");
    }));
    assert!(res.is_err(), "missing ArchivedSize must fail");
    assert_eq!(count, 0);

    // Zero ArchivedSize -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["ArchivedSize"] = json!(0);
    }));
    assert!(res.is_err(), "zero ArchivedSize must fail");
    assert_eq!(count, 0);

    // Invalid ArchivedMD5 (not 32 hex) -> fails, no file left behind.
    let (res, count) = run_case(Box::new(|img| {
        img["ArchivedMD5"] = json!("not-a-32-char-md5");
    }));
    assert!(res.is_err(), "invalid ArchivedMD5 must fail");
    assert_eq!(count, 0);
}

#[test]
fn create_album_checks_stop_before_post_and_confirms_unlisted_readback() {
    let stop_before_post = Arc::new(AtomicBool::new(false));
    let stop_trigger = stop_before_post.clone();
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_count_bg = post_count.clone();

    let server_stop = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "User": {
                        "Uri": "/api/v2/user/nick",
                        "Name": "Nicky",
                        "NickName": "nick",
                        "WebUri": "https://nick.smugmug.com",
                        "Uris": { "Node": "/api/v2/node/root1" }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/node/root1!children") && req.method == "POST" {
            post_count_bg.fetch_add(1, Ordering::SeqCst);
            Reply::text("500 Internal Server Error", "should not POST")
        } else {
            // Flip stop while returning root node so check right before POST catches it.
            stop_trigger.store(true, Ordering::Relaxed);
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": {
                        "Uri": "/api/v2/node/root1",
                        "Name": "Root",
                        "UrlName": "root",
                        "WebUri": "https://nick.smugmug.com",
                        "Privacy": "Public",
                        "HasChildren": true,
                        "IsRoot": true,
                        "NodeID": "root1",
                        "Type": "Folder",
                        "DateAdded": "2026-01-01T00:00:00Z",
                        "DateModified": "2026-01-01T00:00:00Z",
                        "Uris": { "ChildNodes": "/api/v2/node/root1!children" }
                    }
                }
            }))
        }
    });

    let err = test_client(server_stop.endpoints())
        .create_album("Trips", &stop_before_post)
        .unwrap_err();
    assert_eq!(err, SmugError::Cancelled);
    assert_eq!(post_count.load(Ordering::SeqCst), 0);

    // Helper for post-creation read-back scenarios.
    let run_readback = |readback_reply: Box<dyn Fn() -> Reply + Send + Sync>| {
        let server = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2!authuser") {
                Reply::json(json!({
                    "Code": 200,
                    "Message": "Ok",
                    "Response": {
                        "User": {
                            "Uri": "/api/v2/user/nick",
                            "Name": "Nicky",
                            "NickName": "nick",
                            "WebUri": "https://nick.smugmug.com",
                            "Uris": { "Node": "/api/v2/node/root1" }
                        }
                    }
                }))
            } else if req.target.starts_with("/api/v2/node/root1!children") && req.method == "POST"
            {
                Reply::json(json!({
                    "Code": 201,
                    "Message": "Created",
                    "Response": {
                        "Node": {
                            "Uri": "/api/v2/node/n2",
                            "Name": "Trips",
                            "UrlName": "Trips",
                            "WebUri": "https://nick.smugmug.com/Trips",
                            "Privacy": "Unlisted",
                            "HasChildren": false,
                            "IsRoot": false,
                            "NodeID": "n2",
                            "Type": "Album",
                            "DateAdded": "2026-01-01T00:00:00Z",
                            "DateModified": "2026-01-01T00:00:00Z",
                            "Uris": { "Album": "/api/v2/album/NewAlb" }
                        }
                    }
                }))
            } else if req.target.starts_with("/api/v2/node/root1") {
                Reply::json(json!({
                    "Code": 200,
                    "Message": "Ok",
                    "Response": {
                        "Node": {
                            "Uri": "/api/v2/node/root1",
                            "Name": "Root",
                            "UrlName": "root",
                            "WebUri": "https://nick.smugmug.com",
                            "Privacy": "Public",
                            "HasChildren": true,
                            "IsRoot": true,
                            "NodeID": "root1",
                            "Type": "Folder",
                            "DateAdded": "2026-01-01T00:00:00Z",
                            "DateModified": "2026-01-01T00:00:00Z",
                            "Uris": { "ChildNodes": "/api/v2/node/root1!children" }
                        }
                    }
                }))
            } else {
                readback_reply()
            }
        });
        test_client(server.endpoints()).create_album("Trips", &AtomicBool::new(false))
    };

    // Read-back returns 404 after POST succeeded -> Uncertain (not NotFound), naming URL.
    let err = run_readback(Box::new(|| Reply::text("404 Not Found", "gone"))).unwrap_err();
    match err {
        SmugError::Uncertain(msg) => {
            assert!(msg.contains("https://nick.smugmug.com/Trips"), "{msg}")
        }
        other => panic!("expected Uncertain, got {other:?}"),
    }

    // Read-back shows Public instead of Unlisted -> Uncertain naming its URL.
    let err = run_readback(Box::new(|| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": { "Album": album_json_with_privacy("NewAlb", "Trips", "Public") }
        }))
    }))
    .unwrap_err();
    match err {
        SmugError::Uncertain(msg) => {
            assert!(msg.contains("https://member.smugmug.com/NewAlb"), "{msg}")
        }
        other => panic!("expected Uncertain, got {other:?}"),
    }

    // Read-back returns a different album -> Uncertain naming URL.
    let err = run_readback(Box::new(|| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": { "Album": album_json_with_privacy("OtherAlb", "Trips", "Unlisted") }
        }))
    }))
    .unwrap_err();
    match err {
        SmugError::Uncertain(msg) => assert!(
            msg.contains("https://nick.smugmug.com/Trips")
                || msg.contains("https://member.smugmug.com/OtherAlb"),
            "{msg}"
        ),
        other => panic!("expected Uncertain, got {other:?}"),
    }

    // `albums()` respects `stop`.
    let stop_now = AtomicBool::new(true);
    let err = test_client(server_stop.endpoints())
        .albums(&stop_now)
        .unwrap_err();
    assert_eq!(err, SmugError::Cancelled);
}

#[test]
fn upload_and_replace_validate_returned_image_and_album_uris() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, b"jpeg-bytes").unwrap();
    let stop = AtomicBool::new(false);

    // Malformed ImageUri -> Uncertain on upload and replace.
    let bad_uri_server = FakeServer::start(|_| {
        Reply::json(json!({
            "stat": "ok",
            "Image": { "ImageUri": "/api/v2/image/not_valid!" }
        }))
    });
    let err = test_client(bad_uri_server.endpoints())
        .upload("/api/v2/album/Alb1", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");

    let err = test_client(bad_uri_server.endpoints())
        .replace("/api/v2/image/Img1", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");

    // Upload where AlbumImageUri names a different album -> Uncertain.
    let wrong_album_server = FakeServer::start(|_| {
        Reply::json(json!({
            "stat": "ok",
            "Image": {
                "ImageUri": "/api/v2/image/Img1-0",
                "AlbumImageUri": "/api/v2/album/OtherAlb/image/Img1-0"
            }
        }))
    });
    let err = test_client(wrong_album_server.endpoints())
        .upload("/api/v2/album/Alb1", &file_path, &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
}

#[test]
fn held_and_find_work_as_documented() {
    let target_md5 = "0123456789abcdef0123456789abcdef";
    let other_md5 = "fedcba9876543210fedcba9876543210";

    let server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            let mut img = image_json(
                "https://photos.smugmug.com/o.jpg",
                12,
                &target_md5.to_ascii_uppercase(),
                "a.jpg",
            );
            img["Processing"] = json!(true);
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Image": img }
            }))
        } else if req.target.starts_with("/api/v2/album/Alb1!images")
            && !req.target.contains("start=2")
        {
            let mut img1 = image_json("https://photos.smugmug.com/1.jpg", 12, other_md5, "1.jpg");
            img1["Uri"] = json!("/api/v2/album/Alb1/image/KeyA-0");
            img1["ImageKey"] = json!("KeyA");
            let mut img2 = image_json(
                "https://photos.smugmug.com/2.jpg",
                12,
                &target_md5.to_ascii_uppercase(),
                "2.jpg",
            );
            img2["Uri"] = json!("/api/v2/album/Alb1/image/KeyB-3");
            img2["ImageKey"] = json!("KeyB");
            img2["WebUri"] = json!("https://nick.smugmug.com/Alb1/i-KeyB");
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "AlbumImage": [img1, img2],
                    "Pages": { "NextPage": "/api/v2/album/Alb1!images?start=2&count=2" }
                }
            }))
        } else if req.target.starts_with("/api/v2/album/Alb1!images") {
            let mut img3 = image_json("https://photos.smugmug.com/3.jpg", 12, target_md5, "3.jpg");
            img3["Uri"] = json!("/api/v2/album/Alb1/image/KeyC-0");
            img3["ImageKey"] = json!("KeyC");
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "AlbumImage": [img3],
                    "Pages": {}
                }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);

    let held = client.held("/api/v2/image/Img1", &stop).unwrap();
    assert_eq!(held.md5, target_md5);
    assert!(held.processing);

    let found = client
        .find(
            "/api/v2/album/Alb1",
            &target_md5.to_ascii_uppercase(),
            &stop,
        )
        .unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].image.uri, "/api/v2/image/KeyB");
    assert_eq!(
        found[0].image.url.as_deref(),
        Some("https://nick.smugmug.com/Alb1/i-KeyB")
    );
    assert!(!found[0].processing);
    assert_eq!(found[1].image.uri, "/api/v2/image/KeyC");
    assert_eq!(found[1].image.url, None);
    assert!(!found[1].processing);
}

#[test]
fn point11_find_checks_album_image_uri_skips_videos_and_exposes_processing() {
    let target_md5 = "0123456789abcdef0123456789abcdef";

    let server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/album/Alb1!images") {
            // 1. Wrong album in Uri -> must be rejected/skipped.
            let mut wrong_album =
                image_json("https://photos.smugmug.com/1.jpg", 12, target_md5, "1.jpg");
            wrong_album["Uri"] = json!("/api/v2/album/OtherAlb/image/KeyWrongAlb-0");
            wrong_album["ImageKey"] = json!("KeyWrongAlb");

            // 2. Uri image key disagrees with ImageKey -> must be rejected/skipped.
            let mut wrong_key =
                image_json("https://photos.smugmug.com/2.jpg", 12, target_md5, "2.jpg");
            wrong_key["Uri"] = json!("/api/v2/album/Alb1/image/KeyA-0");
            wrong_key["ImageKey"] = json!("KeyB");

            // 3. Video with matching MD5 -> must be skipped.
            let mut video = image_json("https://photos.smugmug.com/3.mp4", 12, target_md5, "3.mp4");
            video["Uri"] = json!("/api/v2/album/Alb1/image/KeyVid-0");
            video["ImageKey"] = json!("KeyVid");
            video["IsVideo"] = json!(true);

            // 4. Valid photo still processing -> accepted with processing: true!
            let mut proc_img =
                image_json("https://photos.smugmug.com/4.jpg", 12, target_md5, "4.jpg");
            proc_img["Uri"] = json!("/api/v2/album/Alb1/image/KeyProc-0");
            proc_img["ImageKey"] = json!("KeyProc");
            proc_img["Processing"] = json!(true);

            // 5. Valid finished photo -> accepted with processing: false!
            let mut ok_img =
                image_json("https://photos.smugmug.com/5.jpg", 12, target_md5, "5.jpg");
            ok_img["Uri"] = json!("/api/v2/album/Alb1/image/KeyOk-2");
            ok_img["ImageKey"] = json!("KeyOk");

            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "AlbumImage": [wrong_album, wrong_key, video, proc_img, ok_img],
                    "Pages": {}
                }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);

    let found = client
        .find("/api/v2/album/Alb1", target_md5, &stop)
        .unwrap();
    assert_eq!(
        found.len(),
        2,
        "only valid non-video album entries accepted: {found:?}"
    );
    assert_eq!(found[0].image.uri, "/api/v2/image/KeyProc");
    assert!(found[0].processing, "must expose processing=true");
    assert_eq!(found[1].image.uri, "/api/v2/image/KeyOk");
    assert!(!found[1].processing);
}

#[test]
fn signin_token_exchange_respects_read_limit_and_stop() {
    // 1) Token exchange stalls -> fails at read_limit.
    let release1 = Arc::new(AtomicBool::new(false));
    let release1_bg = release1.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_srv_bg = stop_srv.clone();
    let exchanged_hit = Arc::new(AtomicBool::new(false));
    let exchanged_hit_bg = exchanged_hit.clone();
    let srv_handle = thread::spawn(move || {
        while !stop_srv_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let release = release1_bg.clone();
                    let hit = exchanged_hit_bg.clone();
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let head = std::str::from_utf8(&buf[..n]).unwrap_or("");
                        if head.contains("getRequestToken") {
                            let body = "oauth_token=rtok&oauth_token_secret=rsec&oauth_callback_confirmed=true";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else {
                            hit.store(true, Ordering::SeqCst);
                            while !release.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(10));
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let origin = format!("http://{addr}");
    let endpoints = Endpoints {
        api: origin.clone(),
        upload: origin.clone(),
        oauth: origin,
    };
    let (api_key, _) = test_keys();

    // Case A: read_limit bounds the stalled token exchange.
    let sign_in = SignIn::start_with_endpoints(api_key.clone(), endpoints.clone())
        .unwrap()
        .with_read_limit(Duration::from_millis(100));
    let cb = sign_in.callback_url().unwrap().to_string();
    let b1 =
        thread::spawn(move || send_raw_http_get(&cb, "/?oauth_token=rtok&oauth_verifier=123456"));
    let started = Instant::now();
    let err = sign_in
        .wait(&AtomicBool::new(false), Duration::from_secs(5))
        .err()
        .unwrap();
    let _ = b1.join();
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    // Case B: `stop` cancels an in-flight stalled token exchange.
    exchanged_hit.store(false, Ordering::SeqCst);
    let sign_in2 = SignIn::start_with_endpoints(api_key, endpoints)
        .unwrap()
        .with_read_limit(Duration::from_secs(30));
    let cb2 = sign_in2.callback_url().unwrap().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let hit_check = exchanged_hit.clone();
    let b2 = thread::spawn(move || {
        let _ = send_raw_http_get(&cb2, "/?oauth_token=rtok&oauth_verifier=123456");
        while !hit_check.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        stop_bg.store(true, Ordering::Relaxed);
    });
    let started2 = Instant::now();
    let err2 = sign_in2.wait(&stop, Duration::from_secs(5)).err().unwrap();
    let _ = b2.join();
    assert_eq!(err2, SmugError::Cancelled);
    assert!(started2.elapsed() < Duration::from_secs(2));

    release1.store(true, Ordering::Relaxed);
    stop_srv.store(true, Ordering::Relaxed);
    let _ = srv_handle.join();
}

/// SmugMug can hand out a short file for a while after an update.
#[test]
fn save_original_waits_for_the_whole_file_and_stops_when_asked() {
    let payload = b"the-whole-original".to_vec();
    let md5: String = Md5::digest(&payload)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let short_for = |times: usize| {
        let (payload, md5) = (payload.clone(), md5.clone());
        let served = AtomicUsize::new(0);
        FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2/image/Img1") {
                let host = req.headers.get("host").unwrap();
                let url = format!("http://{host}/orig.jpg");
                let img = image_json(&url, payload.len() as u64, &md5, "photo.jpg");
                let response = json!({"Image": img});
                Reply::json(json!({"Code": 200, "Message": "Ok", "Response": response}))
            } else if served.fetch_add(1, Ordering::SeqCst) < times {
                Reply::bytes("200 OK", vec![], payload[..5].to_vec())
            } else {
                Reply::bytes("200 OK", vec![], payload.clone())
            }
        })
    };
    let folder = tempfile::tempdir().unwrap();
    let files = || std::fs::read_dir(folder.path()).unwrap().count();
    let stop = AtomicBool::new(false);
    let save = |server: &FakeServer, base: Duration| {
        test_client(server.endpoints())
            .with_retry_base_delay(base)
            .save_original("/api/v2/image/Img1", folder.path(), &stop)
    };

    let saved = save(&short_for(3), Duration::from_millis(1)).unwrap();
    assert_eq!(std::fs::read(&saved.path).unwrap(), payload);
    assert_eq!(files(), 1);

    let never = short_for(usize::MAX);
    let err = save(&never, Duration::from_millis(1)).unwrap_err();
    assert!(err.to_string().contains("try again"), "{err}");
    assert_eq!(files(), 1);

    // The first wait here is 25 seconds.
    let started = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            stop.store(true, Ordering::Relaxed);
        });
        let err = save(&never, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, SmugError::Cancelled), "{err:?}");
    });
    assert!(started.elapsed() < Duration::from_secs(3));
}
