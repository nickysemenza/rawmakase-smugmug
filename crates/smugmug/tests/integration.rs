use base64::prelude::*;
use contract::{AccessToken, ApiKey, ChildKind, Privacy, SmugError, SmugMug};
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

fn listing_reply(
    req_target: &str,
    locator: &str,
    items: Option<serde_json::Value>,
    pages: serde_json::Value,
) -> Reply {
    let mut resp = serde_json::Map::new();
    resp.insert("Uri".into(), json!(req_target));
    resp.insert("Locator".into(), json!(locator));
    resp.insert("LocatorType".into(), json!("Objects"));
    if let Some(items) = items {
        resp.insert(locator.into(), items);
    }
    resp.insert("Pages".into(), pages);
    Reply::json(json!({
        "Code": 200,
        "Message": "Ok",
        "Response": resp
    }))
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
            && query_param(&req.target, "start") == Some("1")
        {
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A1", "One")])),
                json!({
                    "Total": 2,
                    "Start": 1,
                    "Count": 1,
                    "RequestedCount": 200,
                    "NextPage": "/api/v2/user/nick!albums?start=2&count=200"
                }),
            )
        } else if req.target.starts_with("/api/v2/user/nick!albums")
            && query_param(&req.target, "start") == Some("2")
        {
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A2", "Two")])),
                json!({
                    "Total": 2,
                    "Start": 2,
                    "Count": 1,
                    "RequestedCount": 200
                }),
            )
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
                        "Uris": {
                            "Album": "/api/v2/album/NewAlb",
                            "ParentNode": "/api/v2/node/n2!parent"
                        }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/node/root1!children") && req.method == "GET" {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "n2",
                    "Trips",
                    "Album",
                    Some("Unlisted"),
                    None,
                    Some("/api/v2/album/NewAlb")
                )])),
                json!({ "Total": 1, "Start": 1, "Count": 1, "RequestedCount": 200 }),
            )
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
    assert_eq!(client.whoami(&AtomicBool::new(false)).unwrap(), "nick");

    let albums = client.albums(&stop).unwrap();
    assert_eq!(albums.len(), 2);
    assert_eq!(albums[0].uri, "/api/v2/album/A1");
    assert_eq!(albums[1].name, "Two");

    let root = client.top_folder(&stop).unwrap();
    assert_eq!(root, "/api/v2/node/root1");

    let created = client.create_gallery(&root, "Trips", &stop).unwrap();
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
    let read = client.whoami(&AtomicBool::new(false));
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
fn create_gallery_checks_stop_before_post_and_confirms_unlisted_readback() {
    let stop_before_post = AtomicBool::new(true);
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_count_bg = post_count.clone();

    let server_stop = FakeServer::start(move |req| {
        if req.method == "POST" {
            post_count_bg.fetch_add(1, Ordering::SeqCst);
        }
        Reply::text("500 Internal Server Error", "should not POST")
    });

    let err = test_client(server_stop.endpoints())
        .create_gallery("/api/v2/node/root1", "Trips", &stop_before_post)
        .unwrap_err();
    assert_eq!(err, SmugError::Cancelled);
    assert_eq!(post_count.load(Ordering::SeqCst), 0);

    // Helper for post-creation read-back scenarios.
    let run_readback = |readback_reply: Box<dyn Fn() -> Reply + Send + Sync>| {
        let server = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2/node/root1!children") && req.method == "POST" {
                Reply::json(json!({
                    "Code": 201,
                    "Message": "Created",
                    "Response": {
                        "Node": {
                            "Uri": "/api/v2/node/n2",
                            "Name": "Trips",
                            "WebUri": "https://member.smugmug.com/Trips",
                            "Privacy": "Unlisted",
                            "IsRoot": false,
                            "NodeID": "n2",
                            "Type": "Album",
                            "Uris": {
                                "Album": "/api/v2/album/NewAlb",
                                "ParentNode": "/api/v2/node/root1"
                            }
                        }
                    }
                }))
            } else {
                readback_reply()
            }
        });
        let res = test_client(server.endpoints()).create_gallery(
            "/api/v2/node/root1",
            "Trips",
            &AtomicBool::new(false),
        );
        let posts = server
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .count();
        assert_eq!(posts, 1);
        res
    };

    // Read-back returns 404 after POST succeeded -> Uncertain (not NotFound), naming URL.
    let err = run_readback(Box::new(|| Reply::text("404 Not Found", "gone"))).unwrap_err();
    match err {
        SmugError::Uncertain(msg) => {
            assert!(msg.contains("https://member.smugmug.com/Trips"), "{msg}")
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
            msg.contains("https://member.smugmug.com/Trips")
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
            && req.target.contains("start=1&")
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
            img2["WebUri"] = json!("https://member.smugmug.com/Alb1/i-KeyB");
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([img1, img2])),
                json!({ "Total": 3, "Start": 1, "Count": 2, "RequestedCount": 200 }),
            )
        } else if req.target.starts_with("/api/v2/album/Alb1!images")
            && req.target.contains("start=3&")
        {
            let mut img3 = image_json("https://photos.smugmug.com/3.jpg", 12, target_md5, "3.jpg");
            img3["Uri"] = json!("/api/v2/album/Alb1/image/KeyC-0");
            img3["ImageKey"] = json!("KeyC");
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([img3])),
                json!({ "Total": 3, "Start": 3, "Count": 1, "RequestedCount": 200 }),
            )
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
        Some("https://member.smugmug.com/Alb1/i-KeyB")
    );
    assert_eq!(found[0].name, "2.jpg");
    assert!(!found[0].processing);
    assert_eq!(found[1].image.uri, "/api/v2/image/KeyC");
    assert_eq!(found[1].image.url, None);
    assert_eq!(found[1].name, "3.jpg");
    assert!(!found[1].processing);
}

#[test]
fn find_and_album_images_skip_videos_keep_names_and_expose_processing() {
    let target_md5 = "0123456789abcdef0123456789abcdef";

    let server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/album/Alb1!images") {
            // 1. Video with matching MD5 -> counts toward Total, omitted from answer.
            let mut video = image_json("https://photos.smugmug.com/3.mp4", 12, target_md5, "3.mp4");
            video["Uri"] = json!("/api/v2/album/Alb1/image/KeyVid-0");
            video["ImageKey"] = json!("KeyVid");
            video["IsVideo"] = json!(true);

            // 2. Valid photo still processing with FileName -> accepted with processing: true.
            let mut proc_img =
                image_json("https://photos.smugmug.com/4.jpg", 12, target_md5, "4.jpg");
            proc_img["Uri"] = json!("/api/v2/album/Alb1/image/KeyProc-0");
            proc_img["ImageKey"] = json!("KeyProc");
            proc_img["Processing"] = json!(true);

            // 3. Valid finished photo without FileName -> accepted with empty name.
            let mut ok_img =
                image_json("https://photos.smugmug.com/5.jpg", 12, target_md5, "5.jpg");
            ok_img["Uri"] = json!("/api/v2/album/Alb1/image/KeyOk-2");
            ok_img["ImageKey"] = json!("KeyOk");
            ok_img.as_object_mut().unwrap().remove("FileName");

            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([video, proc_img, ok_img])),
                json!({ "Total": 3, "Start": 1, "Count": 3, "RequestedCount": 200 }),
            )
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);

    for listed in [
        client.album_images("/api/v2/album/Alb1", &stop).unwrap(),
        client
            .find("/api/v2/album/Alb1", target_md5, &stop)
            .unwrap(),
    ] {
        assert_eq!(
            listed.len(),
            2,
            "only valid non-video album entries returned: {listed:?}"
        );
        assert_eq!(listed[0].image.uri, "/api/v2/image/KeyProc");
        assert_eq!(listed[0].name, "4.jpg");
        assert!(listed[0].processing, "must expose processing=true");
        assert_eq!(listed[1].image.uri, "/api/v2/image/KeyOk");
        assert_eq!(listed[1].name, "");
        assert!(!listed[1].processing);
    }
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

fn assert_safe_listing_error(err: &SmugError) {
    assert!(
        matches!(err, SmugError::Refused(_) | SmugError::Unreachable(_)),
        "expected Refused or Unreachable, got {err:?}"
    );
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn album_image_row(
    album_key: &str,
    image_key: &str,
    md5: &str,
    file_name: Option<&str>,
    is_video: bool,
) -> serde_json::Value {
    let mut row = json!({
        "Uri": format!("/api/v2/album/{album_key}/image/{image_key}-0"),
        "ImageKey": image_key,
        "WebUri": format!("https://member.smugmug.com/{album_key}/i-{image_key}"),
        "ArchivedMD5": md5,
        "Processing": false,
        "IsVideo": is_video
    });
    if let Some(name) = file_name {
        row["FileName"] = json!(name);
    }
    row
}

fn node_row(
    id: &str,
    name: &str,
    node_type: &str,
    privacy: Option<&str>,
    parent: Option<&str>,
    album_uri: Option<&str>,
) -> serde_json::Value {
    let mut uris = serde_json::Map::new();
    // What SmugMug itself answers when it doesn't name the parent.
    let own = format!("/api/v2/node/{id}!parent");
    uris.insert("ParentNode".into(), json!(parent.unwrap_or(&own)));
    if let Some(album) = album_uri {
        uris.insert("Album".into(), json!(album));
    }
    let mut row = json!({
        "Uri": format!("/api/v2/node/{id}"),
        "Name": name,
        "Type": node_type,
        "NodeID": id,
        "WebUri": format!("https://member.smugmug.com/{id}"),
        "IsRoot": false,
        "Uris": uris
    });
    if let Some(privacy) = privacy {
        row["Privacy"] = json!(privacy);
    }
    row
}

fn count_posts(server: &FakeServer) -> usize {
    server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .count()
}

#[test]
fn listing_fails_when_pages_missing_on_nonempty_or_empty_list() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // Non-empty AlbumImage without Pages.
    let s1 = FakeServer::start(move |req| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Uri": req.target,
                "Locator": "AlbumImage",
                "AlbumImage": [album_image_row("Alb1", "ImgA", md5, Some("a.jpg"), false)]
            }
        }))
    });
    let c1 = test_client(s1.endpoints());
    assert_safe_listing_error(&c1.album_images("/api/v2/album/Alb1", &stop).unwrap_err());
    assert_safe_listing_error(&c1.find("/api/v2/album/Alb1", md5, &stop).unwrap_err());

    // Explicit empty AlbumImage array without Pages is not a confirmed empty listing.
    let s2 = FakeServer::start(|req| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Uri": req.target,
                "Locator": "AlbumImage",
                "AlbumImage": []
            }
        }))
    });
    assert_safe_listing_error(
        &test_client(s2.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Missing both list key and Pages is not a confirmed empty listing.
    let s_neither = FakeServer::start(|req| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": { "Uri": req.target, "Locator": "AlbumImage" }
        }))
    });
    assert_safe_listing_error(
        &test_client(s_neither.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Pages object present but missing Total/Start/Count.
    let s3 = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([album_image_row(
                "Alb1",
                "ImgA",
                md5,
                Some("a.jpg"),
                false
            )])),
            json!({}),
        )
    });
    assert_safe_listing_error(
        &test_client(s3.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Non-empty Node list without Pages for children.
    let s4 = FakeServer::start(|req| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Uri": req.target,
                "Locator": "Node",
                "Node": [node_row("N1", "Sub", "Folder", Some("Unlisted"), Some("/api/v2/node/P1"), None)]
            }
        }))
    });
    assert_safe_listing_error(
        &test_client(s4.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_total_changes_between_pages() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    let img_server = FakeServer::start(move |req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false),
                    album_image_row("Alb1", "Img2", md5, Some("2.jpg"), false)
                ])),
                json!({ "Total": 3, "Start": 1, "Count": 2 }),
            )
        } else {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "Img3", md5, Some("3.jpg"), false),
                    album_image_row("Alb1", "Img4", md5, Some("4.jpg"), false)
                ])),
                json!({ "Total": 4, "Start": 3, "Count": 2 }),
            )
        }
    });
    let client = test_client(img_server.endpoints());
    assert_safe_listing_error(
        &client
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );
    assert_safe_listing_error(&client.find("/api/v2/album/Alb1", md5, &stop).unwrap_err());

    let node_server = FakeServer::start(|req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "N1",
                    "One",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/P1"),
                    None
                )])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "N2",
                    "Two",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/P1"),
                    None
                )])),
                json!({ "Total": 3, "Start": 2, "Count": 1 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(node_server.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_page_starts_elsewhere_than_asked() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // First page reports Start: 2 when start=1 was requested.
    let s1 = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([album_image_row(
                "Alb1",
                "Img1",
                md5,
                Some("1.jpg"),
                false
            )])),
            json!({ "Total": 1, "Start": 2, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(s1.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Second page asked start=3, server replies Start: 2.
    let s2 = FakeServer::start(move |req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false),
                    album_image_row("Alb1", "Img2", md5, Some("2.jpg"), false)
                ])),
                json!({ "Total": 3, "Start": 1, "Count": 2 }),
            )
        } else {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "Img3",
                    md5,
                    Some("3.jpg"),
                    false
                )])),
                json!({ "Total": 3, "Start": 2, "Count": 1 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(s2.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_page_comes_back_empty_early() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    for page2 in [
        // Missing AlbumImage entirely.
        json!({ "Uri": "/api/v2/album/Alb1!images?start=3&count=200", "Locator": "AlbumImage", "Pages": { "Total": 3, "Start": 3, "Count": 0 } }),
        // Empty AlbumImage array.
        json!({ "Uri": "/api/v2/album/Alb1!images?start=3&count=200", "Locator": "AlbumImage", "AlbumImage": [], "Pages": { "Total": 3, "Start": 3, "Count": 0 } }),
        // Missing Pages on page 2.
        json!({ "Uri": "/api/v2/album/Alb1!images?start=3&count=200", "Locator": "AlbumImage" }),
    ] {
        let server = FakeServer::start(move |req| {
            if query_param(&req.target, "start") == Some("1") {
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([
                        album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false),
                        album_image_row("Alb1", "Img2", md5, Some("2.jpg"), false)
                    ])),
                    json!({ "Total": 3, "Start": 1, "Count": 2 }),
                )
            } else {
                Reply::json(json!({
                    "Code": 200,
                    "Message": "Ok",
                    "Response": page2
                }))
            }
        });
        assert_safe_listing_error(
            &test_client(server.endpoints())
                .album_images("/api/v2/album/Alb1", &stop)
                .unwrap_err(),
        );
    }

    // Also for children.
    let node_server = FakeServer::start(|req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "N1",
                    "One",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/P1"),
                    None
                )])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                &req.target,
                "Node",
                None,
                json!({ "Total": 2, "Start": 2, "Count": 0 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(node_server.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_same_key_appears_twice() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // Duplicate on the same page.
    let same_page = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([
                album_image_row("Alb1", "DupKey", md5, Some("1.jpg"), false),
                album_image_row("Alb1", "DupKey", md5, Some("2.jpg"), false)
            ])),
            json!({ "Total": 2, "Start": 1, "Count": 2 }),
        )
    });
    assert_safe_listing_error(
        &test_client(same_page.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Duplicate across two pages.
    let across_pages = FakeServer::start(move |req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "DupKey",
                    md5,
                    Some("1.jpg"),
                    false
                )])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "DupKey",
                    md5,
                    Some("1b.jpg"),
                    false
                )])),
                json!({ "Total": 2, "Start": 2, "Count": 1 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(across_pages.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Duplicate child NodeID.
    let dup_child = FakeServer::start(|req| {
        listing_reply(
            &req.target,
            "Node",
            Some(json!([
                node_row(
                    "DupNode",
                    "One",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/P1"),
                    None
                ),
                node_row(
                    "DupNode",
                    "Two",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/P1"),
                    None
                )
            ])),
            json!({ "Total": 2, "Start": 1, "Count": 2 }),
        )
    });
    assert_safe_listing_error(
        &test_client(dup_child.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_row_count_disagrees_with_total() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // Pages.Count says 2, only 1 row returned.
    let short_page = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([album_image_row(
                "Alb1",
                "Img1",
                md5,
                Some("1.jpg"),
                false
            )])),
            json!({ "Total": 2, "Start": 1, "Count": 2 }),
        )
    });
    assert_safe_listing_error(
        &test_client(short_page.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Two pages deliver 4 rows total when Pages.Total is 3.
    let too_many = FakeServer::start(move |req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false),
                    album_image_row("Alb1", "Img2", md5, Some("2.jpg"), false)
                ])),
                json!({ "Total": 3, "Start": 1, "Count": 2 }),
            )
        } else {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "Img3", md5, Some("3.jpg"), false),
                    album_image_row("Alb1", "Img4", md5, Some("4.jpg"), false)
                ])),
                json!({ "Total": 3, "Start": 3, "Count": 2 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(too_many.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Pages.Total is 0 yet a row is present.
    let zero_total_with_row = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([album_image_row(
                "Alb1",
                "Img1",
                md5,
                Some("1.jpg"),
                false
            )])),
            json!({ "Total": 0, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(zero_total_with_row.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_row_cannot_be_read() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // Missing required Processing field on an AlbumImage row.
    let missing_processing = FakeServer::start(move |req| {
        let mut row = album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false);
        row.as_object_mut().unwrap().remove("Processing");
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(missing_processing.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Wrong JSON type for FileName.
    let bad_filename = FakeServer::start(move |req| {
        let mut row = album_image_row("Alb1", "Img1", md5, Some("1.jpg"), false);
        row["FileName"] = json!(42);
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(bad_filename.endpoints())
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );

    // Missing Type on a child Node row.
    let bad_child = FakeServer::start(|req| {
        let mut row = node_row("N1", "Sub", "Folder", Some("Unlisted"), None, None);
        row.as_object_mut().unwrap().remove("Type");
        listing_reply(
            &req.target,
            "Node",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(bad_child.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_fails_when_row_names_another_album_or_mismatched_key() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // AlbumImage names a different album.
    let wrong_album = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([album_image_row(
                "OtherAlb",
                "Img1",
                md5,
                Some("1.jpg"),
                false
            )])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    let c_wrong = test_client(wrong_album.endpoints());
    assert_safe_listing_error(
        &c_wrong
            .album_images("/api/v2/album/Alb1", &stop)
            .unwrap_err(),
    );
    assert_safe_listing_error(&c_wrong.find("/api/v2/album/Alb1", md5, &stop).unwrap_err());

    // AlbumImage ImageKey does not fit its Uri.
    let wrong_key = FakeServer::start(move |req| {
        let mut row = album_image_row("Alb1", "ImgA", md5, Some("1.jpg"), false);
        row["ImageKey"] = json!("ImgB");
        listing_reply(
            &req.target,
            "AlbumImage",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    let c_key = test_client(wrong_key.endpoints());
    assert_safe_listing_error(&c_key.album_images("/api/v2/album/Alb1", &stop).unwrap_err());
    assert_safe_listing_error(&c_key.find("/api/v2/album/Alb1", md5, &stop).unwrap_err());

    // Child NodeID does not fit its Uri.
    let wrong_node_id = FakeServer::start(|req| {
        let mut row = node_row(
            "N1",
            "Sub",
            "Folder",
            Some("Unlisted"),
            Some("/api/v2/node/P1"),
            None,
        );
        row["NodeID"] = json!("N2");
        listing_reply(
            &req.target,
            "Node",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(wrong_node_id.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );

    // Child ParentNode names another folder.
    let wrong_parent = FakeServer::start(|req| {
        let row = node_row(
            "N1",
            "Sub",
            "Folder",
            Some("Unlisted"),
            Some("/api/v2/node/OtherParent"),
            None,
        );
        listing_reply(
            &req.target,
            "Node",
            Some(json!([row])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(wrong_parent.endpoints())
            .children("/api/v2/node/P1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn listing_walks_several_pages_and_counts_videos() {
    let md5_a = "0123456789abcdef0123456789abcdef";
    let md5_b = "fedcba9876543210fedcba9876543210";
    let stop = AtomicBool::new(false);

    let img_server = FakeServer::start(move |req| {
        assert!(req.target.starts_with("/api/v2/album/Alb1!images"));
        assert!(query_param(&req.target, "count").is_some());
        match query_param(&req.target, "start") {
            Some("1") => listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "K1", md5_a, Some("one.jpg"), false),
                    album_image_row("Alb1", "K2", md5_a, Some("clip.mov"), true)
                ])),
                json!({ "Total": 5, "Start": 1, "Count": 2 }),
            ),
            Some("3") => listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "K3", md5_b, None, false),
                    album_image_row("Alb1", "K4", md5_a, Some("four.jpg"), false)
                ])),
                json!({ "Total": 5, "Start": 3, "Count": 2 }),
            ),
            Some("5") => listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "K5",
                    md5_b,
                    Some("five.jpg"),
                    false
                )])),
                json!({ "Total": 5, "Start": 5, "Count": 1 }),
            ),
            other => panic!("unexpected start param: {other:?}"),
        }
    });

    let client = test_client(img_server.endpoints());
    let all = client.album_images("/api/v2/album/Alb1", &stop).unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all[0].image.uri, "/api/v2/image/K1");
    assert_eq!(all[0].name, "one.jpg");
    assert_eq!(all[1].image.uri, "/api/v2/image/K3");
    assert_eq!(all[1].name, "");
    assert_eq!(all[2].image.uri, "/api/v2/image/K4");
    assert_eq!(all[2].name, "four.jpg");
    assert_eq!(all[3].image.uri, "/api/v2/image/K5");
    assert_eq!(all[3].name, "five.jpg");

    let matches = client.find("/api/v2/album/Alb1", md5_a, &stop).unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].image.uri, "/api/v2/image/K1");
    assert_eq!(matches[0].name, "one.jpg");
    assert_eq!(matches[1].image.uri, "/api/v2/image/K4");
    assert_eq!(matches[1].name, "four.jpg");

    // Multi-page children listing across 3 pages.
    let node_server = FakeServer::start(|req| match query_param(&req.target, "start") {
        Some("1") => listing_reply(
            &req.target,
            "Node",
            Some(json!([
                node_row(
                    "N1",
                    "One",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/Root1"),
                    None
                ),
                node_row(
                    "N2",
                    "Two",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/Root1"),
                    None
                )
            ])),
            json!({ "Total": 5, "Start": 1, "Count": 2 }),
        ),
        Some("3") => listing_reply(
            &req.target,
            "Node",
            Some(json!([
                node_row(
                    "N3",
                    "Three",
                    "Album",
                    Some("Public"),
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/A3")
                ),
                node_row("N4", "Four", "Page", None, Some("/api/v2/node/Root1"), None)
            ])),
            json!({ "Total": 5, "Start": 3, "Count": 2 }),
        ),
        Some("5") => listing_reply(
            &req.target,
            "Node",
            Some(json!([node_row(
                "N5",
                "Five",
                "Folder",
                Some("Private"),
                Some("/api/v2/node/Root1"),
                None
            )])),
            json!({ "Total": 5, "Start": 5, "Count": 1 }),
        ),
        other => panic!("unexpected start param: {other:?}"),
    });
    let kids = test_client(node_server.endpoints())
        .children("/api/v2/node/Root1", &stop)
        .unwrap();
    assert_eq!(kids.len(), 5);
    assert_eq!(kids[0].node, "/api/v2/node/N1");
    assert_eq!(kids[4].node, "/api/v2/node/N5");
}

#[test]
fn empty_gallery_and_empty_folder_listings() {
    let stop = AtomicBool::new(false);
    let empty_pages = json!({ "Total": 0, "Start": 1, "Count": 0, "RequestedCount": 200 });

    // 1. No AlbumImage, Pages says Total == 0 -> complete empty listing.
    let ep = empty_pages.clone();
    let s1 =
        FakeServer::start(move |req| listing_reply(&req.target, "AlbumImage", None, ep.clone()));
    assert!(
        test_client(s1.endpoints())
            .album_images("/api/v2/album/Empty1", &stop)
            .unwrap()
            .is_empty()
    );

    // 2. Empty AlbumImage array with Pages Total == 0 -> complete empty listing.
    let ep = empty_pages.clone();
    let s2 = FakeServer::start(move |req| {
        listing_reply(&req.target, "AlbumImage", Some(json!([])), ep.clone())
    });
    assert!(
        test_client(s2.endpoints())
            .album_images("/api/v2/album/Empty2", &stop)
            .unwrap()
            .is_empty()
    );

    // 3. Error status with no list is NOT an empty gallery.
    let s3 = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 404,
            "Message": "Not Found",
            "Response": {}
        }))
    });
    assert!(matches!(
        test_client(s3.endpoints())
            .album_images("/api/v2/album/Gone1", &stop)
            .unwrap_err(),
        SmugError::NotFound(_)
    ));

    // 4. Empty folder in children (no Node, Pages Total == 0).
    let ep = empty_pages.clone();
    let s4 = FakeServer::start(move |req| listing_reply(&req.target, "Node", None, ep.clone()));
    assert!(
        test_client(s4.endpoints())
            .children("/api/v2/node/EmptyDir", &stop)
            .unwrap()
            .is_empty()
    );

    // 5. Empty albums listing (no Album, Pages Total == 0).
    let s5 = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "User": {
                        "Uri": "/api/v2/user/nick",
                        "Uris": { "UserAlbums": "/api/v2/user/nick!albums" }
                    }
                }
            }))
        } else {
            listing_reply(&req.target, "Album", None, empty_pages.clone())
        }
    });
    assert!(
        test_client(s5.endpoints())
            .albums(&stop)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn top_folder_returns_verified_root_node_and_rejects_bad_replies() {
    let stop = AtomicBool::new(false);

    let ok_server = FakeServer::start(|req| {
        if req.target.starts_with("/api/v2!authuser") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "User": {
                        "Uri": "/api/v2/user/member",
                        "Uris": { "Node": "/api/v2/node/Top1" }
                    }
                }
            }))
        } else if req.target.starts_with("/api/v2/node/Top1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": {
                        "Uri": "/api/v2/node/Top1",
                        "Name": "Top",
                        "Type": "Folder",
                        "NodeID": "Top1",
                        "IsRoot": true,
                        "Uris": { "ChildNodes": "/api/v2/node/Top1!children" }
                    }
                }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    assert_eq!(
        test_client(ok_server.endpoints())
            .top_folder(&stop)
            .unwrap(),
        "/api/v2/node/Top1"
    );

    // Stopped before request -> Cancelled.
    assert_eq!(
        test_client(ok_server.endpoints())
            .top_folder(&AtomicBool::new(true))
            .unwrap_err(),
        SmugError::Cancelled
    );

    // Invalid root node URI in authuser reply -> safe error.
    let bad_uri = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": { "User": { "Uris": { "Node": "/api/v2/node/bad!id" } } }
        }))
    });
    assert_safe_listing_error(
        &test_client(bad_uri.endpoints())
            .top_folder(&stop)
            .unwrap_err(),
    );

    // Node says IsRoot: false -> safe error.
    let not_root = FakeServer::start(|req| {
        if req.target.starts_with("/api/v2!authuser") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "User": { "Uris": { "Node": "/api/v2/node/Top1" } } }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": {
                        "Uri": "/api/v2/node/Top1",
                        "Name": "Top",
                        "Type": "Folder",
                        "NodeID": "Top1",
                        "IsRoot": false
                    }
                }
            }))
        }
    });
    assert_safe_listing_error(
        &test_client(not_root.endpoints())
            .top_folder(&stop)
            .unwrap_err(),
    );
}

#[test]
fn children_covers_every_kind_privacy_exact_names_and_rejects_bad_gallery_uri() {
    let stop = AtomicBool::new(false);

    // Invalid node URI is refused before any network request.
    let unused = FakeServer::start(|_| Reply::text("500 Internal Server Error", "should not call"));
    let err = test_client(unused.endpoints())
        .children("/api/v2/node/bad/path", &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
    assert!(unused.requests().is_empty());

    let server = FakeServer::start(|req| {
        listing_reply(
            &req.target,
            "Node",
            Some(json!([
                node_row(
                    "F1",
                    "  Folder With Spaces ",
                    "Folder",
                    Some("Unlisted"),
                    Some("/api/v2/node/Root1"),
                    None
                ),
                node_row(
                    "G1",
                    "Public Gal",
                    "Album",
                    Some("Public"),
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/AlbPub")
                ),
                node_row(
                    "G2",
                    "Unlisted Gal",
                    "Album",
                    Some("Unlisted"),
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/AlbUnl")
                ),
                node_row(
                    "G3",
                    "Private Gal",
                    "Album",
                    Some("Private"),
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/AlbPrv")
                ),
                node_row(
                    "G4",
                    "Odd Privacy Gal",
                    "Album",
                    Some("Custom"),
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/AlbOdd")
                ),
                node_row(
                    "G5",
                    "No Privacy Gal",
                    "Album",
                    None,
                    Some("/api/v2/node/Root1"),
                    Some("/api/v2/album/AlbNone")
                ),
                node_row(
                    "O1",
                    "About",
                    "Page",
                    None,
                    Some("/api/v2/node/Root1"),
                    None
                ),
                node_row(
                    "O2",
                    "Smart",
                    "System Album",
                    None,
                    Some("/api/v2/node/Root1"),
                    None
                )
            ])),
            json!({ "Total": 8, "Start": 1, "Count": 8 }),
        )
    });

    let children = test_client(server.endpoints())
        .children("/api/v2/node/Root1", &stop)
        .unwrap();
    assert_eq!(children.len(), 8);

    // Folder preserves exact untrimmed name.
    assert_eq!(children[0].node, "/api/v2/node/F1");
    assert_eq!(children[0].name, "  Folder With Spaces ");
    assert_eq!(children[0].what, ChildKind::Folder);

    // Every gallery privacy variant.
    let expected = [
        ("G1", "Public Gal", "AlbPub", Privacy::Public),
        ("G2", "Unlisted Gal", "AlbUnl", Privacy::Unlisted),
        ("G3", "Private Gal", "AlbPrv", Privacy::Private),
        ("G4", "Odd Privacy Gal", "AlbOdd", Privacy::Unknown),
        ("G5", "No Privacy Gal", "AlbNone", Privacy::Unknown),
    ];
    for (idx, (nid, name, alb, priv_level)) in expected.into_iter().enumerate() {
        let child = &children[idx + 1];
        assert_eq!(child.node, format!("/api/v2/node/{nid}"));
        assert_eq!(child.name, name);
        match &child.what {
            ChildKind::Gallery { album, privacy } => {
                assert_eq!(album.uri, format!("/api/v2/album/{alb}"));
                assert_eq!(album.name, name);
                assert_eq!(album.url, format!("https://member.smugmug.com/{nid}"));
                assert_eq!(*privacy, priv_level);
            }
            other => panic!("expected Gallery, got {other:?}"),
        }
    }

    // Other kinds.
    assert_eq!(children[6].what, ChildKind::Other);
    assert_eq!(children[6].name, "About");
    assert_eq!(children[7].what, ChildKind::Other);
    assert_eq!(children[7].name, "Smart");

    // Gallery missing Uris.Album -> safe error.
    let missing_album = FakeServer::start(|req| {
        listing_reply(
            &req.target,
            "Node",
            Some(json!([node_row(
                "G9",
                "Broken",
                "Album",
                Some("Unlisted"),
                None,
                None
            )])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(missing_album.endpoints())
            .children("/api/v2/node/Root1", &stop)
            .unwrap_err(),
    );

    // Gallery with invalid Uris.Album -> safe error.
    let invalid_album = FakeServer::start(|req| {
        listing_reply(
            &req.target,
            "Node",
            Some(json!([node_row(
                "G9",
                "Broken",
                "Album",
                Some("Unlisted"),
                None,
                Some("/api/v2/album/bad!key")
            )])),
            json!({ "Total": 1, "Start": 1, "Count": 1 }),
        )
    });
    assert_safe_listing_error(
        &test_client(invalid_album.endpoints())
            .children("/api/v2/node/Root1", &stop)
            .unwrap_err(),
    );
}

#[test]
fn create_gallery_covers_success_refusal_lost_reply_mismatch_privacy_and_stop() {
    let stop = AtomicBool::new(false);

    // Invalid parent node URI & blank name are refused before any request goes out.
    let never_called = FakeServer::start(|_| Reply::text("500 Internal Server Error", "unused"));
    let c_unused = test_client(never_called.endpoints());
    assert!(matches!(
        c_unused.create_gallery("/api/v2/album/Alb1", "Name", &stop),
        Err(SmugError::Refused(_))
    ));
    assert!(matches!(
        c_unused.create_gallery("/api/v2/node/Parent1", "   \t ", &stop),
        Err(SmugError::Refused(_))
    ));
    assert!(never_called.requests().is_empty());

    // Success in a nested folder with trimmed name; exactly one POST.
    let ok_server = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/SubDir1!children") {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["Type"], "Album");
            assert_eq!(body["Name"], "Autumn");
            assert_eq!(body["Privacy"], "Unlisted");
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row(
                        "GalNode1",
                        "Autumn",
                        "Album",
                        Some("Unlisted"),
                        Some("/api/v2/node/SubDir1"),
                        Some("/api/v2/album/AlbNew1")
                    )
                }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/album/AlbNew1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("AlbNew1", "Autumn") }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    let created = test_client(ok_server.endpoints())
        .create_gallery("/api/v2/node/SubDir1", "  Autumn  ", &stop)
        .unwrap();
    assert_eq!(created.uri, "/api/v2/album/AlbNew1");
    assert_eq!(created.name, "Autumn");
    assert_eq!(count_posts(&ok_server), 1);

    // Refusal (HTTP 400 and JSON Code 400) -> Refused, 1 POST.
    for reply in [
        Reply::text("400 Bad Request", "duplicate"),
        Reply::json(json!({ "Code": 400, "Message": "Duplicate name" })),
    ] {
        let reply = Arc::new(Mutex::new(Some(reply)));
        let server = FakeServer::start(move |_| {
            reply
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Reply::text("500 Internal Server Error", "retried"))
        });
        let err = test_client(server.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop)
            .unwrap_err();
        assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
        assert_eq!(count_posts(&server), 1);
    }

    // Lost reply (dropped connection, 503, 500) -> Uncertain, exactly 1 POST.
    let drop_srv = FakeServer::start(|_| Reply::DropAfterBody);
    assert!(matches!(
        test_client(drop_srv.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop)
            .unwrap_err(),
        SmugError::Uncertain(_)
    ));
    assert_eq!(count_posts(&drop_srv), 1);

    for status in ["503 Service Unavailable", "500 Internal Server Error"] {
        let srv = FakeServer::start(move |_| Reply::text(status, "boom"));
        let err = test_client(srv.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop)
            .unwrap_err();
        assert!(matches!(err, SmugError::Uncertain(_)), "{status}: {err:?}");
        assert_eq!(count_posts(&srv), 1, "{status}");
    }

    // Stopped before POST -> Cancelled, 0 POSTs.
    let stop_pre = AtomicBool::new(true);
    let pre_srv = FakeServer::start(|_| Reply::text("500 Internal Server Error", "should not run"));
    assert_eq!(
        test_client(pre_srv.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop_pre)
            .unwrap_err(),
        SmugError::Cancelled
    );
    assert_eq!(count_posts(&pre_srv), 0);

    // Stopped after POST (flipped right when POST completes, before read-back) -> Uncertain, 1 POST.
    let stop_after = Arc::new(AtomicBool::new(false));
    let stop_after_bg = stop_after.clone();
    let after_srv = FakeServer::start(move |req| {
        if req.method == "POST" {
            stop_after_bg.store(true, Ordering::Relaxed);
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row(
                        "GalNode1",
                        "Autumn",
                        "Album",
                        Some("Unlisted"),
                        Some("/api/v2/node/SubDir1"),
                        Some("/api/v2/album/AlbNew1")
                    )
                }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("AlbNew1", "Autumn") }
            }))
        }
    });
    assert!(matches!(
        test_client(after_srv.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop_after)
            .unwrap_err(),
        SmugError::Uncertain(_)
    ));
    assert_eq!(count_posts(&after_srv), 1);

    // Stopped while POST is in flight -> Uncertain.
    let stop_mid = Arc::new(AtomicBool::new(false));
    let stop_mid_bg = stop_mid.clone();
    let release = Arc::new(AtomicBool::new(false));
    let stall_srv = FakeServer::start_stalling(
        16,
        Arc::new(move || stop_mid_bg.store(true, Ordering::Relaxed)),
        release.clone(),
    );
    let err = test_client(stall_srv.endpoints())
        .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop_mid)
        .unwrap_err();
    release.store(true, Ordering::Relaxed);
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");

    // Read-back mismatch (wrong parent reported on created node) -> Uncertain, 1 POST.
    let wrong_parent_srv = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 201,
            "Message": "Created",
            "Response": {
                "Node": node_row(
                    "GalNode1",
                    "Autumn",
                    "Album",
                    Some("Unlisted"),
                    Some("/api/v2/node/WrongParent"),
                    Some("/api/v2/album/AlbNew1")
                )
            }
        }))
    });
    assert!(matches!(
        test_client(wrong_parent_srv.endpoints())
            .create_gallery("/api/v2/node/SubDir1", "Autumn", &stop)
            .unwrap_err(),
        SmugError::Uncertain(_)
    ));
    assert_eq!(count_posts(&wrong_parent_srv), 1);
}

#[test]
fn create_folder_covers_success_refusal_lost_reply_mismatch_privacy_and_stop() {
    let stop = AtomicBool::new(false);

    // Invalid parent node URI & blank name refused before any request goes out.
    let never_called = FakeServer::start(|_| Reply::text("500 Internal Server Error", "unused"));
    let c_unused = test_client(never_called.endpoints());
    assert!(matches!(
        c_unused.create_folder("/api/v2/node/bad!id", "Trips", &stop),
        Err(SmugError::Refused(_))
    ));
    assert!(matches!(
        c_unused.create_folder("/api/v2/node/Parent1", "   ", &stop),
        Err(SmugError::Refused(_))
    ));
    assert!(never_called.requests().is_empty());

    // 1. Success confirmed via read-back ParentNode URI (name trimmed, 1 POST).
    let ok_parent_uri = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent1!children") {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["Type"], "Folder");
            assert_eq!(body["Name"], "Seasons");
            assert_eq!(body["Privacy"], "Unlisted");
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
                }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/DirNew1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
                }
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    let created = test_client(ok_parent_uri.endpoints())
        .create_folder("/api/v2/node/Parent1", "  Seasons  ", &stop)
        .unwrap();
    assert_eq!(created, "/api/v2/node/DirNew1");
    assert_eq!(count_posts(&ok_parent_uri), 1);

    // 2. Success confirmed via parent's !children when read-back omits ParentNode.
    let ok_via_children = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent1!children") {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("DirNew2", "Winter", "Folder", Some("Unlisted"), None, None)
                }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/DirNew2") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("DirNew2", "Winter", "Folder", Some("Unlisted"), None, None)
                }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/Parent1!children") {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "DirNew2",
                    "Winter",
                    "Folder",
                    Some("Unlisted"),
                    None,
                    None
                )])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    let created2 = test_client(ok_via_children.endpoints())
        .create_folder("/api/v2/node/Parent1", "Winter", &stop)
        .unwrap();
    assert_eq!(created2, "/api/v2/node/DirNew2");
    assert_eq!(count_posts(&ok_via_children), 1);

    // 3. Refusal -> Refused, 1 POST.
    for reply in [
        Reply::text("400 Bad Request", "bad name"),
        Reply::json(json!({ "Code": 400, "Message": "Folder already exists" })),
    ] {
        let reply = Arc::new(Mutex::new(Some(reply)));
        let srv = FakeServer::start(move |_| {
            reply
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Reply::text("500 Internal Server Error", "retried"))
        });
        let err = test_client(srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &stop)
            .unwrap_err();
        assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
        assert_eq!(count_posts(&srv), 1);
    }

    // 4. Lost reply (dropped connection, 503, 500) -> Uncertain, 1 POST.
    let drop_srv = FakeServer::start(|_| Reply::DropAfterBody);
    assert!(matches!(
        test_client(drop_srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &stop)
            .unwrap_err(),
        SmugError::Uncertain(_)
    ));
    assert_eq!(count_posts(&drop_srv), 1);

    for status in ["503 Service Unavailable", "500 Internal Server Error"] {
        let srv = FakeServer::start(move |_| Reply::text(status, "boom"));
        assert!(matches!(
            test_client(srv.endpoints())
                .create_folder("/api/v2/node/Parent1", "Seasons", &stop)
                .unwrap_err(),
            SmugError::Uncertain(_)
        ));
        assert_eq!(count_posts(&srv), 1, "{status}");
    }

    // 5. Read-back mismatch & not unlisted scenarios -> all Uncertain, 1 POST.
    let run_readback_case = |readback: Box<dyn Fn(&CapturedRequest) -> Reply + Send + Sync>| {
        let srv = FakeServer::start(move |req| {
            if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent1!children") {
                Reply::json(json!({
                    "Code": 201,
                    "Message": "Created",
                    "Response": {
                        "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
                    }
                }))
            } else {
                readback(req)
            }
        });
        let err = test_client(srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &stop)
            .unwrap_err();
        assert_eq!(count_posts(&srv), 1);
        assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
    };

    // Read-back 404.
    run_readback_case(Box::new(|_| Reply::text("404 Not Found", "gone")));

    // Read-back wrong NodeID / Uri.
    run_readback_case(Box::new(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Node": node_row("OtherDir", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
            }
        }))
    }));

    // Read-back wrong Type (Album instead of Folder).
    run_readback_case(Box::new(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Node": node_row("DirNew1", "Seasons", "Album", Some("Unlisted"), Some("/api/v2/node/Parent1"), Some("/api/v2/album/A1"))
            }
        }))
    }));

    // Read-back wrong ParentNode.
    run_readback_case(Box::new(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/OtherParent"), None)
            }
        }))
    }));

    // Read-back omits ParentNode and parent's !children does not include it.
    run_readback_case(Box::new(|req| {
        if req.target.starts_with("/api/v2/node/DirNew1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), None, None)
                }
            }))
        } else {
            listing_reply(
                &req.target,
                "Node",
                None,
                json!({ "Total": 0, "Start": 1, "Count": 0 }),
            )
        }
    }));

    // Read-back not unlisted (Public and missing Privacy).
    for privacy in [Some("Public"), Some("Private"), None] {
        run_readback_case(Box::new(move |_| {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", privacy, Some("/api/v2/node/Parent1"), None)
                }
            }))
        }));
    }

    // 6. Stopped before POST -> Cancelled, 0 POSTs.
    let pre_srv = FakeServer::start(|_| Reply::text("500 Internal Server Error", "should not run"));
    assert_eq!(
        test_client(pre_srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &AtomicBool::new(true))
            .unwrap_err(),
        SmugError::Cancelled
    );
    assert_eq!(count_posts(&pre_srv), 0);

    // 7. Stopped after POST (flipped as POST finishes, before read-back) -> Uncertain, 1 POST.
    let stop_after = Arc::new(AtomicBool::new(false));
    let stop_after_bg = stop_after.clone();
    let after_srv = FakeServer::start(move |req| {
        if req.method == "POST" {
            stop_after_bg.store(true, Ordering::Relaxed);
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
                }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
                }
            }))
        }
    });
    assert!(matches!(
        test_client(after_srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &stop_after)
            .unwrap_err(),
        SmugError::Uncertain(_)
    ));
    assert_eq!(count_posts(&after_srv), 1);

    // 8. Stopped while POST is in flight -> Uncertain.
    let stop_mid = Arc::new(AtomicBool::new(false));
    let stop_mid_bg = stop_mid.clone();
    let release = Arc::new(AtomicBool::new(false));
    let stall_srv = FakeServer::start_stalling(
        16,
        Arc::new(move || stop_mid_bg.store(true, Ordering::Relaxed)),
        release.clone(),
    );
    let err = test_client(stall_srv.endpoints())
        .create_folder("/api/v2/node/Parent1", "Seasons", &stop_mid)
        .unwrap_err();
    release.store(true, Ordering::Relaxed);
    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
}

#[test]
fn listing_rejects_wrong_uri_locator_or_missing_pages() {
    let md5 = "0123456789abcdef0123456789abcdef";
    let stop = AtomicBool::new(false);

    // Wrong Uri and missing Pages.
    let wrong_empty = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": { "Uri": "/api/v2/album/OTHER!images", "Locator": "AlbumImage" }
        }))
    });
    assert_safe_listing_error(
        &test_client(wrong_empty.endpoints())
            .album_images("/api/v2/album/Trip", &stop)
            .unwrap_err(),
    );

    // Wrong Uri even with valid Locator and Pages (empty listing).
    let wrong_uri = FakeServer::start(|_| {
        listing_reply(
            "/api/v2/album/OTHER!images?start=1&count=200",
            "AlbumImage",
            None,
            json!({ "Total": 0, "Start": 1, "Count": 0 }),
        )
    });
    assert_safe_listing_error(
        &test_client(wrong_uri.endpoints())
            .album_images("/api/v2/album/Trip", &stop)
            .unwrap_err(),
    );

    // Wrong Uri on page 2 of a multi-page listing.
    let wrong_page2_uri = FakeServer::start(move |req| {
        if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Trip",
                    "Img1",
                    md5,
                    Some("1.jpg"),
                    false
                )])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                "/api/v2/album/OTHER!images?start=2&count=200",
                "AlbumImage",
                Some(json!([album_image_row(
                    "Trip",
                    "Img2",
                    md5,
                    Some("2.jpg"),
                    false
                )])),
                json!({ "Total": 2, "Start": 2, "Count": 1 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(wrong_page2_uri.endpoints())
            .album_images("/api/v2/album/Trip", &stop)
            .unwrap_err(),
    );

    // Wrong Locator with valid Uri and Pages.
    let wrong_locator = FakeServer::start(|req| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "Uri": req.target,
                "Locator": "Node",
                "Pages": { "Total": 0, "Start": 1, "Count": 0 }
            }
        }))
    });
    assert_safe_listing_error(
        &test_client(wrong_locator.endpoints())
            .album_images("/api/v2/album/Trip", &stop)
            .unwrap_err(),
    );

    // Missing Uri or missing Locator with valid Pages.
    for resp in [
        json!({ "Locator": "Node", "Pages": { "Total": 0, "Start": 1, "Count": 0 } }),
        json!({ "Uri": "/api/v2/node/P1!children?start=1&count=200", "Pages": { "Total": 0, "Start": 1, "Count": 0 } }),
    ] {
        let srv = FakeServer::start(move |_| {
            Reply::json(json!({ "Code": 200, "Message": "Ok", "Response": resp }))
        });
        assert_safe_listing_error(
            &test_client(srv.endpoints())
                .children("/api/v2/node/P1", &stop)
                .unwrap_err(),
        );
    }
}

#[test]
fn albums_rejects_short_duplicate_or_malformed_listings() {
    let stop = AtomicBool::new(false);
    let authuser_reply = || {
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
    };

    // Short listing reporting Total: 2 with only 1 album.
    let short_raw = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply()
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Album": [album_json("A1", "One")],
                    "Pages": { "Start": 1, "Count": 1, "Total": 2 }
                }
            }))
        }
    });
    assert_safe_listing_error(
        &test_client(short_raw.endpoints())
            .albums(&stop)
            .unwrap_err(),
    );

    // Valid page 1 of 2, then page 2 comes back empty early.
    let short_page2 = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply()
        } else if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A1", "One")])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                &req.target,
                "Album",
                None,
                json!({ "Total": 2, "Start": 2, "Count": 0 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(short_page2.endpoints())
            .albums(&stop)
            .unwrap_err(),
    );

    // Duplicate album across pages.
    let dup_albums = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply()
        } else if query_param(&req.target, "start") == Some("1") {
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A1", "One")])),
                json!({ "Total": 2, "Start": 1, "Count": 1 }),
            )
        } else {
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A1", "One Again")])),
                json!({ "Total": 2, "Start": 2, "Count": 1 }),
            )
        }
    });
    assert_safe_listing_error(
        &test_client(dup_albums.endpoints())
            .albums(&stop)
            .unwrap_err(),
    );

    // Mismatched AlbumKey and invalid album URI.
    let mut wrong_key = album_json("A1", "One");
    wrong_key["AlbumKey"] = json!("Other");
    let mut bad_uri = album_json("A1", "One");
    bad_uri["Uri"] = json!("/api/v2/album/bad!key");
    for bad_album in [wrong_key, bad_uri] {
        let srv = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2!authuser") {
                authuser_reply()
            } else {
                listing_reply(
                    &req.target,
                    "Album",
                    Some(json!([bad_album])),
                    json!({ "Total": 1, "Start": 1, "Count": 1 }),
                )
            }
        });
        assert_safe_listing_error(&test_client(srv.endpoints()).albums(&stop).unwrap_err());
    }

    // Invalid UserAlbums URI in authuser.
    let bad_user_albums = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 200,
            "Message": "Ok",
            "Response": {
                "User": {
                    "Uri": "/api/v2/user/nick",
                    "Uris": { "UserAlbums": "/api/v2/album/not-albums" }
                }
            }
        }))
    });
    assert_safe_listing_error(
        &test_client(bad_user_albums.endpoints())
            .albums(&stop)
            .unwrap_err(),
    );

    // Server 500 during albums() must never be Uncertain.
    let err_srv = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply()
        } else {
            Reply::text("500 Internal Server Error", "boom")
        }
    });
    assert_safe_listing_error(&test_client(err_srv.endpoints()).albums(&stop).unwrap_err());
}

#[test]
fn create_rejects_wrong_name_and_confirms_gallery_parent() {
    let stop = AtomicBool::new(false);

    // Gallery POST reply has a different name than requested -> Uncertain.
    let wrong_gal_post = FakeServer::start(|req| {
        if req.method == "POST" {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("GalNode1", "Wrong", "Album", Some("Unlisted"), None, Some("/api/v2/album/Wrong"))
                }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("Wrong", "Wrong") }
            }))
        }
    });
    assert!(matches!(
        test_client(wrong_gal_post.endpoints()).create_gallery(
            "/api/v2/node/Parent",
            "Autumn",
            &stop
        ),
        Err(SmugError::Uncertain(_))
    ));
    assert_eq!(count_posts(&wrong_gal_post), 1);

    // Gallery album read-back has a different name -> Uncertain.
    let wrong_gal_readback = FakeServer::start(|req| {
        if req.method == "POST" {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/Parent"), Some("/api/v2/album/Alb1"))
                }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("Alb1", "Wrong") }
            }))
        }
    });
    assert!(matches!(
        test_client(wrong_gal_readback.endpoints()).create_gallery(
            "/api/v2/node/Parent",
            "Autumn",
            &stop
        ),
        Err(SmugError::Uncertain(_))
    ));
    assert_eq!(count_posts(&wrong_gal_readback), 1);

    // Gallery reply omits parent (SmugMug's <id>!parent): confirmed via Parent!children.
    let gal_via_children = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent!children") {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("GalNode1", " Autumn ", "Album", Some("Unlisted"), None, Some("/api/v2/album/Alb1"))
                }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/album/Alb1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("Alb1", "Autumn") }
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/Parent!children") {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "GalNode1",
                    "Autumn",
                    "Album",
                    Some("Unlisted"),
                    None,
                    Some("/api/v2/album/Alb1")
                )])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    let created = test_client(gal_via_children.endpoints())
        .create_gallery("/api/v2/node/Parent", "  Autumn ", &stop)
        .unwrap();
    assert_eq!(created.uri, "/api/v2/album/Alb1");
    assert_eq!(count_posts(&gal_via_children), 1);

    // Gallery reply omits parent and Parent!children does not list it -> Uncertain.
    let gal_missing_from_parent = FakeServer::start(|req| {
        if req.method == "POST" {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), None, Some("/api/v2/album/Alb1"))
                }
            }))
        } else if req.target.starts_with("/api/v2/album/Alb1") {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": { "Album": album_json("Alb1", "Autumn") }
            }))
        } else {
            listing_reply(
                &req.target,
                "Node",
                None,
                json!({ "Total": 0, "Start": 1, "Count": 0 }),
            )
        }
    });
    assert!(matches!(
        test_client(gal_missing_from_parent.endpoints()).create_gallery(
            "/api/v2/node/Parent",
            "Autumn",
            &stop
        ),
        Err(SmugError::Uncertain(_))
    ));
    assert_eq!(count_posts(&gal_missing_from_parent), 1);

    // Folder POST reply or read-back has a different name -> Uncertain.
    let wrong_dir_post = FakeServer::start(|_| {
        Reply::json(json!({
            "Code": 201,
            "Message": "Created",
            "Response": {
                "Node": node_row("Dir1", "Wrong", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent"), None)
            }
        }))
    });
    assert!(matches!(
        test_client(wrong_dir_post.endpoints()).create_folder(
            "/api/v2/node/Parent",
            "Seasons",
            &stop
        ),
        Err(SmugError::Uncertain(_))
    ));
    assert_eq!(count_posts(&wrong_dir_post), 1);

    let wrong_dir_readback = FakeServer::start(|req| {
        if req.method == "POST" {
            Reply::json(json!({
                "Code": 201,
                "Message": "Created",
                "Response": {
                    "Node": node_row("Dir1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent"), None)
                }
            }))
        } else {
            Reply::json(json!({
                "Code": 200,
                "Message": "Ok",
                "Response": {
                    "Node": node_row("Dir1", "Wrong", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent"), None)
                }
            }))
        }
    });
    assert!(matches!(
        test_client(wrong_dir_readback.endpoints()).create_folder(
            "/api/v2/node/Parent",
            "Seasons",
            &stop
        ),
        Err(SmugError::Uncertain(_))
    ));
    assert_eq!(count_posts(&wrong_dir_readback), 1);
}
