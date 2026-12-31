use base64::prelude::*;
use contract::{AccessToken, ApiKey, ChildKind, Privacy, SmugError, SmugMug};
use md_5::{Digest, Md5};
use serde_json::{Value, json};
use smugmug_client::{Client, Endpoints, SignIn};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MD5_A: &str = "0123456789abcdef0123456789abcdef";
const MD5_B: &str = "fedcba9876543210fedcba9876543210";

type HandlerFn = fn(&CapturedRequest) -> Reply;
type BoxHandler = Box<dyn Fn(&CapturedRequest) -> Reply + Send + Sync>;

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
    fn json(value: Value) -> Self {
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

fn ok_reply(response: Value) -> Reply {
    Reply::json(json!({ "Code": 200, "Message": "Ok", "Response": response }))
}

fn created_reply(response: Value) -> Reply {
    Reply::json(json!({ "Code": 201, "Message": "Created", "Response": response }))
}

fn authuser_reply(node: Option<&str>, user_albums: Option<&str>) -> Reply {
    let mut uris = serde_json::Map::new();
    if let Some(n) = node {
        uris.insert("Node".into(), json!(n));
    }
    if let Some(a) = user_albums {
        uris.insert("UserAlbums".into(), json!(a));
    }
    ok_reply(json!({
        "User": {
            "Uri": "/api/v2/user/nick",
            "Name": "Nicky",
            "NickName": "nick",
            "WebUri": "https://nick.smugmug.com",
            "Uris": uris
        }
    }))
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
        Reply::DropAfterBody => drop(stream),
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

fn md5_hex(data: &[u8]) -> String {
    Md5::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn album_json_with_privacy(key: &str, name: &str, privacy: &str) -> Value {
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

fn album_json(key: &str, name: &str) -> Value {
    album_json_with_privacy(key, name, "Unlisted")
}

fn listing_reply(req_target: &str, locator: &str, items: Option<Value>, pages: Value) -> Reply {
    let mut resp = serde_json::Map::new();
    resp.insert("Uri".into(), json!(req_target));
    resp.insert("Locator".into(), json!(locator));
    resp.insert("LocatorType".into(), json!("Objects"));
    if let Some(items) = items {
        resp.insert(locator.into(), items);
    }
    resp.insert("Pages".into(), pages);
    ok_reply(Value::Object(resp))
}

fn image_json(archived_uri: &str, size: u64, md5: &str, file_name: &str) -> Value {
    json!({
        "Uri": "/api/v2/image/Img1-0",
        "Title": "Original",
        "Altitude": 0,
        "Format": "JPG",
        "FileName": file_name,
        "ImageKey": "Img1",
        "KeywordArray": [],
        "ArchivedUri": archived_uri,
        "ArchivedMD5": md5,
        "ArchivedSize": size,
        "Processing": false,
        "IsVideo": false,
        "Hidden": false,
        "Watermarked": false,
        "DateTimeUploaded": "2026-01-01T00:00:00Z",
        "LastUpdated": "2026-01-01T00:00:00Z"
    })
}

fn album_image_row(
    album_key: &str,
    image_key: &str,
    md5: &str,
    file_name: Option<&str>,
    is_video: bool,
) -> Value {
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
) -> Value {
    let mut uris = serde_json::Map::new();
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

fn assert_safe_listing_error(err: &SmugError, context: &str) {
    assert!(
        matches!(err, SmugError::Refused(_) | SmugError::Unreachable(_)),
        "{context}: expected Refused or Unreachable, got {err:?}"
    );
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn count_posts(server: &FakeServer) -> usize {
    server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .count()
}

// ---- Sign-in ----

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

    let token = sign_in
        .wait(&AtomicBool::new(false), Duration::from_secs(5))
        .unwrap();
    let page = browser.join().unwrap();
    assert!(page.starts_with("HTTP/1.1 200 OK"));
    assert!(page.contains("You can close this tab"));
    assert_eq!(
        (token.token.as_str(), token.secret.as_str()),
        ("finaltok", "finalsec")
    );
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

    let err = sign_in
        .wait(&AtomicBool::new(false), Duration::from_secs(5))
        .err()
        .unwrap();
    assert!(browser.join().unwrap().starts_with("HTTP/1.1 400"));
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
    let start = Instant::now();
    let err = sign_in
        .wait(&AtomicBool::new(false), Duration::from_millis(80))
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
    assert_eq!(
        sign_in2.wait(&stop2, Duration::from_secs(5)).err().unwrap(),
        SmugError::Cancelled
    );
}

#[test]
fn signin_falls_back_to_oob_when_loopback_refused() {
    let server = FakeServer::start(|req| {
        if req.target == "/services/oauth/1.0a/getRequestToken/" {
            if req.headers["authorization"].contains("oauth_callback=\"oob\"") {
                Reply::text(
                    "200 OK",
                    "oauth_token=oobtok&oauth_token_secret=oobsec&oauth_callback_confirmed=true",
                )
            } else {
                Reply::text("400 Bad Request", "oauth_problem=callback_refused")
            }
        } else if req.target == "/services/oauth/1.0a/getAccessToken/" {
            assert!(req.headers["authorization"].contains("oauth_verifier=\"123456\""));
            Reply::text("200 OK", "oauth_token=acc&oauth_token_secret=sec")
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });

    let (api_key, _) = test_keys();
    let sign_in = SignIn::start_with_endpoints(api_key, server.endpoints()).unwrap();
    assert!(sign_in.is_oob());
    let token = sign_in.finish_with_code(" 123456 ").unwrap();
    assert_eq!(
        (token.token.as_str(), token.secret.as_str()),
        ("acc", "sec")
    );
}

#[test]
fn signin_token_exchange_respects_read_limit_and_stop() {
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

// ---- Basic account / album reads ----

#[test]
fn whoami_pagination_and_create_unlisted_album() {
    let server = FakeServer::start(|req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply(Some("/api/v2/node/root1"), Some("/api/v2/user/nick!albums"))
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
                json!({ "Total": 2, "Start": 2, "Count": 1, "RequestedCount": 200 }),
            )
        } else if req.target.starts_with("/api/v2/node/root1!children") && req.method == "POST" {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                (&body["Type"], &body["Name"], &body["Privacy"]),
                (&json!("Album"), &json!("Trips"), &json!("Unlisted"))
            );
            created_reply(json!({
                "Node": node_row("n2", "Trips", "Album", Some("Unlisted"), None, Some("/api/v2/album/NewAlb"))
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
            let mut root = node_row("root1", "Root", "Folder", Some("Public"), None, None);
            root["IsRoot"] = json!(true);
            root["Uris"]["ChildNodes"] = json!("/api/v2/node/root1!children");
            ok_reply(json!({ "Node": root }))
        } else if req.target.starts_with("/api/v2/album/NewAlb") {
            ok_reply(json!({ "Album": album_json("NewAlb", "Trips") }))
        } else {
            Reply::text("404 Not Found", "unknown")
        }
    });

    let client = test_client(server.endpoints());
    let stop = AtomicBool::new(false);
    assert_eq!(client.whoami(&stop).unwrap(), "nick");

    let albums = client.albums(&stop).unwrap();
    assert_eq!(albums.len(), 2);
    assert_eq!(
        (albums[0].uri.as_str(), albums[1].name.as_str()),
        ("/api/v2/album/A1", "Two")
    );
    assert_eq!(
        client.albums(&AtomicBool::new(true)).unwrap_err(),
        SmugError::Cancelled
    );

    let root = client.top_folder(&stop).unwrap();
    assert_eq!(root, "/api/v2/node/root1");

    let created = client.create_gallery(&root, "Trips", &stop).unwrap();
    assert_eq!(
        (created.uri.as_str(), created.name.as_str()),
        ("/api/v2/album/NewAlb", "Trips")
    );
}

// ---- Upload and replace ----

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

    let up = &reqs[0];
    assert_eq!(up.body, data);
    assert_eq!(up.headers["content-md5"], expected_md5);
    assert_eq!(up.headers["content-length"], data.len().to_string());
    assert_eq!(up.headers["x-smug-version"], "v2");
    assert_eq!(up.headers["x-smug-responsetype"], "JSON");
    assert_eq!(up.headers["x-smug-filename"], "export.jpg");
    assert_eq!(up.headers["x-smug-albumuri"], "/api/v2/album/Alb1");
    assert!(up.headers["user-agent"].starts_with("rawmakase-smugmug/"));
    assert!(up.headers["authorization"].starts_with("OAuth "));

    let rep = &reqs[1];
    assert_eq!(rep.headers["x-smug-imageuri"], "/api/v2/image/ImgKey9");
    for absent in [
        "x-smug-albumuri",
        "x-smug-title",
        "x-smug-caption",
        "x-smug-keywords",
        "x-smug-hidden",
    ] {
        assert!(
            !rep.headers.contains_key(absent),
            "unexpected header {absent}"
        );
    }
}

#[test]
fn upload_200_with_failure_stat_maps_to_refused_not_found_and_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, b"bytes").unwrap();
    let stop = AtomicBool::new(false);

    for (case, code, msg, check) in [
        (
            "refused",
            64,
            "unknown file type",
            (|e: &SmugError| matches!(e, SmugError::Refused(_))) as fn(&SmugError) -> bool,
        ),
        ("not_found", 404, "album not found", |e| {
            matches!(e, SmugError::NotFound(_))
        }),
        ("auth", 401, "invalid token", |e| {
            matches!(e, SmugError::Auth(_))
        }),
    ] {
        let srv = FakeServer::start(move |_| {
            Reply::json(json!({ "stat": "fail", "code": code, "message": msg }))
        });
        let err = test_client(srv.endpoints())
            .upload("/api/v2/album/A", &file_path, &stop)
            .unwrap_err();
        assert!(check(&err), "case {case}: {err:?}");
    }
}

#[test]
fn upload_and_replace_send_once_on_drop_503_and_429() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("photo.jpg");
    std::fs::write(&file, vec![0xAB; 128 * 1024]).unwrap();
    let stop = AtomicBool::new(false);

    for (case, status, uncertain) in [
        ("drop_after_body", None, true),
        (
            "503_service_unavailable",
            Some("503 Service Unavailable"),
            true,
        ),
        (
            "429_too_many_requests",
            Some("429 Too Many Requests"),
            false,
        ),
    ] {
        let server = FakeServer::start(move |_| match status {
            None => Reply::DropAfterBody,
            Some(status) => Reply::bytes(
                status,
                vec![("Retry-After".into(), "0".into())],
                b"later".to_vec(),
            ),
        });
        let client = test_client(server.endpoints());
        for (op, sent) in [
            ("upload", client.upload("/api/v2/album/Alb1", &file, &stop)),
            ("replace", client.replace("/api/v2/image/K1", &file, &stop)),
        ] {
            let err = sent.unwrap_err();
            let ok = if uncertain {
                matches!(err, SmugError::Uncertain(_))
            } else {
                matches!(err, SmugError::Unreachable(_))
            };
            assert!(ok, "case {case} ({op}): {err:?}");
        }
        assert_eq!(
            server.requests().len(),
            2,
            "case {case}: must send each op once"
        );
    }
}

#[test]
fn stop_interrupts_upload_mid_transfer() {
    let stop = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let stop_for_server = stop.clone();
    let server = FakeServer::start_stalling(
        4096,
        Arc::new(move || stop_for_server.store(true, Ordering::Relaxed)),
        release.clone(),
    );

    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("big.jpg");
    std::fs::write(&file_path, vec![0x55; 4 * 1024 * 1024]).unwrap();

    let started = Instant::now();
    let err = test_client(server.endpoints())
        .upload("/api/v2/album/A", &file_path, &stop)
        .unwrap_err();
    release.store(true, Ordering::Relaxed);

    assert!(matches!(err, SmugError::Uncertain(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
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
fn upload_and_replace_validate_returned_image_and_album_uris() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("photo.jpg");
    std::fs::write(&file_path, b"jpeg-bytes").unwrap();
    let stop = AtomicBool::new(false);

    let bad_uri_server = FakeServer::start(|_| {
        Reply::json(json!({ "stat": "ok", "Image": { "ImageUri": "/api/v2/image/not_valid!" } }))
    });
    let client = test_client(bad_uri_server.endpoints());
    assert!(matches!(
        client.upload("/api/v2/album/Alb1", &file_path, &stop),
        Err(SmugError::Uncertain(_))
    ));
    assert!(matches!(
        client.replace("/api/v2/image/Img1", &file_path, &stop),
        Err(SmugError::Uncertain(_))
    ));

    let wrong_album_server = FakeServer::start(|_| {
        Reply::json(json!({
            "stat": "ok",
            "Image": {
                "ImageUri": "/api/v2/image/Img1-0",
                "AlbumImageUri": "/api/v2/album/OtherAlb/image/Img1-0"
            }
        }))
    });
    assert!(matches!(
        test_client(wrong_album_server.endpoints()).upload("/api/v2/album/Alb1", &file_path, &stop),
        Err(SmugError::Uncertain(_))
    ));
}

// ---- Downloading originals ----

#[test]
fn save_original_wrong_md5_leaves_no_file_and_good_download_sanitizes_name() {
    let payload = b"true-original-bytes-for-backup".to_vec();
    let good_md5 = md5_hex(&payload);
    let folder = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);

    let payload_bad = payload.clone();
    let bad_server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            let host = &req.headers["host"];
            ok_reply(json!({
                "Image": image_json(
                    &format!("http://{host}/archive.jpg"),
                    payload_bad.len() as u64,
                    "00000000000000000000000000000000",
                    "photo.jpg"
                )
            }))
        } else {
            Reply::bytes("200 OK", vec![], payload_bad.clone())
        }
    });
    let err = test_client(bad_server.endpoints())
        .save_original("/api/v2/image/Img1", folder.path(), &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Uncertain(_)));
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);

    // Good download with hostile FileName + external host (no OAuth sent to external host).
    let payload_ext = payload.clone();
    let ext_server =
        FakeServer::start(move |_| Reply::bytes("200 OK", vec![], payload_ext.clone()));
    let ext_url = format!("{}/original.jpg", ext_server.origin);
    let payload_len = payload.len() as u64;
    let good_md5_bg = good_md5.clone();
    let good_server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            ok_reply(json!({
                "Image": image_json(&ext_url, payload_len, &good_md5_bg, "../../evil/name.jpg")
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

    let second = client
        .save_original("/api/v2/image/Img1", folder.path(), &stop)
        .unwrap();
    assert_ne!(first.path, second.path);
    assert_eq!(second.path.file_name().unwrap(), "name-1.jpg");
    assert_eq!(second.md5, good_md5);

    let ext_reqs = ext_server.requests();
    assert_eq!(ext_reqs.len(), 2);
    assert!(
        ext_reqs
            .iter()
            .all(|r| !r.headers.contains_key("authorization"))
    );
}

#[test]
fn save_original_validates_identity_photo_processing_size_and_md5() {
    let payload = b"valid-photo-bytes".to_vec();
    let good_md5 = md5_hex(&payload);
    let upper_md5 = good_md5.to_ascii_uppercase();
    let stop = AtomicBool::new(false);

    let run_case = |mutate: fn(&mut Value)| {
        let p = payload.clone();
        let md5 = upper_md5.clone();
        let server = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2/image/Img1") {
                let host = &req.headers["host"];
                let mut img = image_json(
                    &format!("http://{host}/orig.jpg"),
                    p.len() as u64,
                    &md5,
                    "photo.jpg",
                );
                mutate(&mut img);
                ok_reply(json!({ "Image": img }))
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

    // Uppercase ArchivedMD5 succeeds and normalizes to lowercase.
    let (ok, count) = run_case(|_| {});
    assert_eq!((ok.unwrap().md5.as_str(), count), (good_md5.as_str(), 1));

    type BadCase = (&'static str, fn(&mut Value));
    let bad_cases: &[BadCase] = &[
        ("wrong_image_key", |img| img["ImageKey"] = json!("OtherKey")),
        ("wrong_canonical_uri", |img| {
            img["Uri"] = json!("/api/v2/image/OtherKey-0")
        }),
        ("is_video", |img| img["IsVideo"] = json!(true)),
        ("processing", |img| img["Processing"] = json!(true)),
        ("missing_archived_size", |img| {
            img.as_object_mut().unwrap().remove("ArchivedSize");
        }),
        ("zero_archived_size", |img| img["ArchivedSize"] = json!(0)),
        ("invalid_archived_md5", |img| {
            img["ArchivedMD5"] = json!("not-a-32-char-md5")
        }),
    ];
    for &(case, mutate) in bad_cases {
        let (res, count) = run_case(mutate);
        assert!(res.is_err(), "case {case} must fail");
        assert_eq!(count, 0, "case {case} must leave no file behind");
    }
}

/// SmugMug can hand out a short file for a while after an update.
#[test]
fn save_original_waits_for_the_whole_file_and_stops_when_asked() {
    let payload = b"the-whole-original".to_vec();
    let md5 = md5_hex(&payload);
    let short_for = |times: usize| {
        let (payload, md5) = (payload.clone(), md5.clone());
        let served = AtomicUsize::new(0);
        FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2/image/Img1") {
                let host = &req.headers["host"];
                ok_reply(
                    json!({ "Image": image_json(&format!("http://{host}/orig.jpg"), payload.len() as u64, &md5, "photo.jpg") }),
                )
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

    let started = Instant::now();
    thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            stop.store(true, Ordering::Relaxed);
        });
        let err = save(&never, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, SmugError::Cancelled), "{err:?}");
    });
    assert!(started.elapsed() < Duration::from_secs(3));
}

// ---- Listing, held, find, nodes, and children ----

#[test]
fn held_and_find_work_as_documented() {
    let server = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2/image/Img1") {
            let mut img = image_json(
                "https://photos.smugmug.com/o.jpg",
                12,
                &MD5_A.to_ascii_uppercase(),
                "a.jpg",
            );
            img["Processing"] = json!(true);
            ok_reply(json!({ "Image": img }))
        } else if req.target.starts_with("/api/v2/album/Alb1!images")
            && req.target.contains("start=1&")
        {
            let img1 = album_image_row("Alb1", "KeyA", MD5_B, Some("1.jpg"), false);
            let mut img2 = album_image_row(
                "Alb1",
                "KeyB",
                &MD5_A.to_ascii_uppercase(),
                Some("2.jpg"),
                false,
            );
            img2["Uri"] = json!("/api/v2/album/Alb1/image/KeyB-3");
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([img1, img2])),
                json!({ "Total": 3, "Start": 1, "Count": 2, "RequestedCount": 200 }),
            )
        } else if req.target.starts_with("/api/v2/album/Alb1!images")
            && req.target.contains("start=3&")
        {
            let mut img3 = album_image_row("Alb1", "KeyC", MD5_A, Some("3.jpg"), false);
            img3.as_object_mut().unwrap().remove("WebUri");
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
    assert_eq!((held.md5.as_str(), held.processing), (MD5_A, true));

    let found = client
        .find("/api/v2/album/Alb1", &MD5_A.to_ascii_uppercase(), &stop)
        .unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].image.uri, "/api/v2/image/KeyB");
    assert_eq!(
        found[0].image.url.as_deref(),
        Some("https://member.smugmug.com/Alb1/i-KeyB")
    );
    assert_eq!(
        (found[0].name.as_str(), found[0].processing),
        ("2.jpg", false)
    );
    assert_eq!(
        (
            found[1].image.uri.as_str(),
            found[1].image.url.as_deref(),
            found[1].name.as_str(),
            found[1].processing
        ),
        ("/api/v2/image/KeyC", None, "3.jpg", false)
    );
}

#[test]
fn listing_walks_several_pages_skips_videos_and_exposes_processing() {
    let stop = AtomicBool::new(false);

    let img_server = FakeServer::start(move |req| {
        assert!(req.target.starts_with("/api/v2/album/Alb1!images"));
        assert!(query_param(&req.target, "count").is_some());
        match query_param(&req.target, "start") {
            Some("1") => listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "K1", MD5_A, Some("one.jpg"), false),
                    album_image_row("Alb1", "K2", MD5_A, Some("clip.mov"), true),
                ])),
                json!({ "Total": 5, "Start": 1, "Count": 2 }),
            ),
            Some("3") => {
                let mut k4 = album_image_row("Alb1", "K4", MD5_A, Some("four.jpg"), false);
                k4["Processing"] = json!(true);
                k4["Uri"] = json!("/api/v2/album/Alb1/image/K4-2");
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([
                        album_image_row("Alb1", "K3", MD5_B, None, false),
                        k4,
                    ])),
                    json!({ "Total": 5, "Start": 3, "Count": 2 }),
                )
            }
            Some("5") => listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "K5",
                    MD5_B,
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
    let summary: Vec<(&str, &str, bool)> = all
        .iter()
        .map(|f| (f.image.uri.as_str(), f.name.as_str(), f.processing))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("/api/v2/image/K1", "one.jpg", false),
            ("/api/v2/image/K3", "", false),
            ("/api/v2/image/K4", "four.jpg", true),
            ("/api/v2/image/K5", "five.jpg", false),
        ]
    );

    let matches = client.find("/api/v2/album/Alb1", MD5_A, &stop).unwrap();
    let match_summary: Vec<(&str, &str, bool)> = matches
        .iter()
        .map(|f| (f.image.uri.as_str(), f.name.as_str(), f.processing))
        .collect();
    assert_eq!(
        match_summary,
        vec![
            ("/api/v2/image/K1", "one.jpg", false),
            ("/api/v2/image/K4", "four.jpg", true),
        ]
    );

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
                ),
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
                node_row("N4", "Four", "Page", None, Some("/api/v2/node/Root1"), None),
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
    assert_eq!(
        (kids[0].node.as_str(), kids[4].node.as_str()),
        ("/api/v2/node/N1", "/api/v2/node/N5")
    );
}

#[test]
fn empty_gallery_and_empty_folder_listings() {
    let stop = AtomicBool::new(false);
    let empty_pages = json!({ "Total": 0, "Start": 1, "Count": 0, "RequestedCount": 200 });

    for (case, items) in [("missing_key", None), ("empty_array", Some(json!([])))] {
        let ep = empty_pages.clone();
        let srv = FakeServer::start(move |req| {
            listing_reply(&req.target, "AlbumImage", items.clone(), ep.clone())
        });
        assert!(
            test_client(srv.endpoints())
                .album_images("/api/v2/album/Empty", &stop)
                .unwrap()
                .is_empty(),
            "case {case}"
        );
    }

    // Error status with no list is NOT an empty gallery.
    let err_srv = FakeServer::start(|_| {
        Reply::json(json!({ "Code": 404, "Message": "Not Found", "Response": {} }))
    });
    assert!(matches!(
        test_client(err_srv.endpoints())
            .album_images("/api/v2/album/Gone1", &stop)
            .unwrap_err(),
        SmugError::NotFound(_)
    ));

    let ep = empty_pages.clone();
    let dir_srv =
        FakeServer::start(move |req| listing_reply(&req.target, "Node", None, ep.clone()));
    assert!(
        test_client(dir_srv.endpoints())
            .children("/api/v2/node/EmptyDir", &stop)
            .unwrap()
            .is_empty()
    );

    let albums_srv = FakeServer::start(move |req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply(None, Some("/api/v2/user/nick!albums"))
        } else {
            listing_reply(&req.target, "Album", None, empty_pages.clone())
        }
    });
    assert!(
        test_client(albums_srv.endpoints())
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
            authuser_reply(Some("/api/v2/node/Top1"), None)
        } else if req.target.starts_with("/api/v2/node/Top1") {
            let mut root = node_row("Top1", "Top", "Folder", None, None, None);
            root["IsRoot"] = json!(true);
            root["Uris"]["ChildNodes"] = json!("/api/v2/node/Top1!children");
            ok_reply(json!({ "Node": root }))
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
    assert_eq!(
        test_client(ok_server.endpoints())
            .top_folder(&AtomicBool::new(true))
            .unwrap_err(),
        SmugError::Cancelled
    );

    let bad_uri = FakeServer::start(|_| authuser_reply(Some("/api/v2/node/bad!id"), None));
    assert_safe_listing_error(
        &test_client(bad_uri.endpoints())
            .top_folder(&stop)
            .unwrap_err(),
        "bad_uri",
    );

    let not_root = FakeServer::start(|req| {
        if req.target.starts_with("/api/v2!authuser") {
            authuser_reply(Some("/api/v2/node/Top1"), None)
        } else {
            // `Uris` may be missing altogether.
            ok_reply(json!({
                "Node": {
                    "Uri": "/api/v2/node/Top1",
                    "Name": "Top",
                    "Type": "Folder",
                    "NodeID": "Top1",
                    "IsRoot": false
                }
            }))
        }
    });
    assert_safe_listing_error(
        &test_client(not_root.endpoints())
            .top_folder(&stop)
            .unwrap_err(),
        "not_root",
    );
}

#[test]
fn children_covers_every_kind_privacy_exact_names_and_rejects_bad_gallery_uri() {
    let stop = AtomicBool::new(false);

    let unused = FakeServer::start(|_| Reply::text("500 Internal Server Error", "should not call"));
    let err = test_client(unused.endpoints())
        .children("/api/v2/node/bad/path", &stop)
        .unwrap_err();
    assert!(matches!(err, SmugError::Refused(_)), "{err:?}");
    assert!(unused.requests().is_empty());

    let p = Some("/api/v2/node/Root1");
    let server = FakeServer::start(move |req| {
        listing_reply(
            &req.target,
            "Node",
            Some(json!([
                node_row(
                    "F1",
                    "  Folder With Spaces ",
                    "Folder",
                    Some("Unlisted"),
                    p,
                    None
                ),
                node_row(
                    "G1",
                    "Public Gal",
                    "Album",
                    Some("Public"),
                    p,
                    Some("/api/v2/album/AlbPub")
                ),
                node_row(
                    "G2",
                    "Unlisted Gal",
                    "Album",
                    Some("Unlisted"),
                    p,
                    Some("/api/v2/album/AlbUnl")
                ),
                node_row(
                    "G3",
                    "Private Gal",
                    "Album",
                    Some("Private"),
                    p,
                    Some("/api/v2/album/AlbPrv")
                ),
                node_row(
                    "G4",
                    "Odd Privacy Gal",
                    "Album",
                    Some("Custom"),
                    p,
                    Some("/api/v2/album/AlbOdd")
                ),
                node_row(
                    "G5",
                    "No Privacy Gal",
                    "Album",
                    None,
                    p,
                    Some("/api/v2/album/AlbNone")
                ),
                node_row("O1", "About", "Page", None, p, None),
                node_row("O2", "Smart", "System Album", None, p, None),
            ])),
            json!({ "Total": 8, "Start": 1, "Count": 8 }),
        )
    });

    let children = test_client(server.endpoints())
        .children("/api/v2/node/Root1", &stop)
        .unwrap();
    assert_eq!(children.len(), 8);
    assert_eq!(
        (&children[0].node, &children[0].name, &children[0].what),
        (
            &"/api/v2/node/F1".to_string(),
            &"  Folder With Spaces ".to_string(),
            &ChildKind::Folder
        )
    );

    for (idx, (nid, name, alb, priv_level)) in [
        ("G1", "Public Gal", "AlbPub", Privacy::Public),
        ("G2", "Unlisted Gal", "AlbUnl", Privacy::Unlisted),
        ("G3", "Private Gal", "AlbPrv", Privacy::Private),
        ("G4", "Odd Privacy Gal", "AlbOdd", Privacy::Unknown),
        ("G5", "No Privacy Gal", "AlbNone", Privacy::Unknown),
    ]
    .into_iter()
    .enumerate()
    {
        let child = &children[idx + 1];
        assert_eq!(
            (child.node.as_str(), child.name.as_str()),
            (format!("/api/v2/node/{nid}").as_str(), name)
        );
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
    assert_eq!(
        (&children[6].what, children[6].name.as_str()),
        (&ChildKind::Other, "About")
    );
    assert_eq!(
        (&children[7].what, children[7].name.as_str()),
        (&ChildKind::Other, "Smart")
    );

    for (case, album_uri) in [
        ("missing_album_uri", None),
        ("invalid_album_uri", Some("/api/v2/album/bad!key")),
    ] {
        let srv = FakeServer::start(move |req| {
            listing_reply(
                &req.target,
                "Node",
                Some(json!([node_row(
                    "G9",
                    "Broken",
                    "Album",
                    Some("Unlisted"),
                    None,
                    album_uri
                )])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        });
        assert_safe_listing_error(
            &test_client(srv.endpoints())
                .children("/api/v2/node/Root1", &stop)
                .unwrap_err(),
            case,
        );
    }
}

// ---- Listing error validation tables ----

#[derive(Copy, Clone)]
enum ListOp {
    AlbumImages,
    AlbumImagesAndFind,
    Children,
}

fn assert_listing_fails(
    case: &str,
    op: ListOp,
    handler: impl Fn(&CapturedRequest) -> Reply + Send + Sync + 'static,
) {
    let srv = FakeServer::start(handler);
    let client = test_client(srv.endpoints());
    let stop = AtomicBool::new(false);
    match op {
        ListOp::AlbumImages => {
            assert_safe_listing_error(
                &client
                    .album_images("/api/v2/album/Alb1", &stop)
                    .unwrap_err(),
                case,
            );
        }
        ListOp::AlbumImagesAndFind => {
            assert_safe_listing_error(
                &client
                    .album_images("/api/v2/album/Alb1", &stop)
                    .unwrap_err(),
                case,
            );
            assert_safe_listing_error(
                &client.find("/api/v2/album/Alb1", MD5_A, &stop).unwrap_err(),
                case,
            );
        }
        ListOp::Children => {
            assert_safe_listing_error(
                &client.children("/api/v2/node/P1", &stop).unwrap_err(),
                case,
            );
        }
    }
}

#[test]
fn listing_rejects_invalid_envelope_or_missing_pages() {
    type Case = (&'static str, ListOp, fn(&CapturedRequest) -> Reply);
    let cases: &[Case] = &[
        (
            "nonempty_album_missing_pages",
            ListOp::AlbumImagesAndFind,
            |req| {
                ok_reply(json!({
                    "Uri": req.target,
                    "Locator": "AlbumImage",
                    "AlbumImage": [album_image_row("Alb1", "ImgA", MD5_A, Some("a.jpg"), false)]
                }))
            },
        ),
        (
            "empty_album_array_missing_pages",
            ListOp::AlbumImages,
            |req| ok_reply(json!({ "Uri": req.target, "Locator": "AlbumImage", "AlbumImage": [] })),
        ),
        ("album_missing_list_and_pages", ListOp::AlbumImages, |req| {
            ok_reply(json!({ "Uri": req.target, "Locator": "AlbumImage" }))
        }),
        ("album_empty_pages_object", ListOp::AlbumImages, |req| {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "ImgA",
                    MD5_A,
                    Some("a.jpg"),
                    false
                )])),
                json!({}),
            )
        }),
        ("nonempty_children_missing_pages", ListOp::Children, |req| {
            ok_reply(json!({
                "Uri": req.target,
                "Locator": "Node",
                "Node": [node_row("N1", "Sub", "Folder", Some("Unlisted"), Some("/api/v2/node/P1"), None)]
            }))
        }),
        ("wrong_uri_missing_pages", ListOp::AlbumImages, |_| {
            ok_reply(json!({ "Uri": "/api/v2/album/OTHER!images", "Locator": "AlbumImage" }))
        }),
        ("wrong_uri_empty_listing", ListOp::AlbumImages, |_| {
            listing_reply(
                "/api/v2/album/OTHER!images?start=1&count=200",
                "AlbumImage",
                None,
                json!({ "Total": 0, "Start": 1, "Count": 0 }),
            )
        }),
        ("wrong_uri_on_page2", ListOp::AlbumImages, |req| {
            if query_param(&req.target, "start") == Some("1") {
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([album_image_row(
                        "Alb1",
                        "Img1",
                        MD5_A,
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
                        "Alb1",
                        "Img2",
                        MD5_A,
                        Some("2.jpg"),
                        false
                    )])),
                    json!({ "Total": 2, "Start": 2, "Count": 1 }),
                )
            }
        }),
        ("wrong_locator", ListOp::AlbumImages, |req| {
            ok_reply(json!({
                "Uri": req.target,
                "Locator": "Node",
                "Pages": { "Total": 0, "Start": 1, "Count": 0 }
            }))
        }),
        ("missing_uri_children", ListOp::Children, |_| {
            ok_reply(json!({ "Locator": "Node", "Pages": { "Total": 0, "Start": 1, "Count": 0 } }))
        }),
        ("missing_locator_children", ListOp::Children, |_| {
            ok_reply(json!({
                "Uri": "/api/v2/node/P1!children?start=1&count=200",
                "Pages": { "Total": 0, "Start": 1, "Count": 0 }
            }))
        }),
    ];
    for &(case, op, handler) in cases {
        assert_listing_fails(case, op, handler);
    }
}

#[test]
fn listing_rejects_broken_pagination() {
    let page1_two = |target: &str, total: u64| {
        listing_reply(
            target,
            "AlbumImage",
            Some(json!([
                album_image_row("Alb1", "Img1", MD5_A, Some("1.jpg"), false),
                album_image_row("Alb1", "Img2", MD5_A, Some("2.jpg"), false),
            ])),
            json!({ "Total": total, "Start": 1, "Count": 2 }),
        )
    };
    let cases: Vec<(&str, ListOp, BoxHandler)> = vec![
        (
            "album_total_changes",
            ListOp::AlbumImagesAndFind,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    listing_reply(
                        &req.target,
                        "AlbumImage",
                        Some(json!([
                            album_image_row("Alb1", "Img3", MD5_A, Some("3.jpg"), false),
                            album_image_row("Alb1", "Img4", MD5_A, Some("4.jpg"), false),
                        ])),
                        json!({ "Total": 4, "Start": 3, "Count": 2 }),
                    )
                }
            }),
        ),
        (
            "children_total_changes",
            ListOp::Children,
            Box::new(|req| {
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
            }),
        ),
        (
            "first_page_wrong_start",
            ListOp::AlbumImages,
            Box::new(|req| {
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([album_image_row(
                        "Alb1",
                        "Img1",
                        MD5_A,
                        Some("1.jpg"),
                        false
                    )])),
                    json!({ "Total": 1, "Start": 2, "Count": 1 }),
                )
            }),
        ),
        (
            "second_page_wrong_start",
            ListOp::AlbumImages,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    listing_reply(
                        &req.target,
                        "AlbumImage",
                        Some(json!([album_image_row(
                            "Alb1",
                            "Img3",
                            MD5_A,
                            Some("3.jpg"),
                            false
                        )])),
                        json!({ "Total": 3, "Start": 2, "Count": 1 }),
                    )
                }
            }),
        ),
        (
            "page2_missing_list_key",
            ListOp::AlbumImages,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    listing_reply(
                        &req.target,
                        "AlbumImage",
                        None,
                        json!({ "Total": 3, "Start": 3, "Count": 0 }),
                    )
                }
            }),
        ),
        (
            "page2_empty_array",
            ListOp::AlbumImages,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    listing_reply(
                        &req.target,
                        "AlbumImage",
                        Some(json!([])),
                        json!({ "Total": 3, "Start": 3, "Count": 0 }),
                    )
                }
            }),
        ),
        (
            "page2_missing_pages",
            ListOp::AlbumImages,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    ok_reply(json!({ "Uri": req.target, "Locator": "AlbumImage" }))
                }
            }),
        ),
        (
            "children_page2_empty",
            ListOp::Children,
            Box::new(|req| {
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
            }),
        ),
        (
            "pages_count_disagrees_with_rows",
            ListOp::AlbumImages,
            Box::new(|req| {
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([album_image_row(
                        "Alb1",
                        "Img1",
                        MD5_A,
                        Some("1.jpg"),
                        false
                    )])),
                    json!({ "Total": 2, "Start": 1, "Count": 2 }),
                )
            }),
        ),
        (
            "total_rows_exceed_total",
            ListOp::AlbumImages,
            Box::new(move |req| {
                if query_param(&req.target, "start") == Some("1") {
                    page1_two(&req.target, 3)
                } else {
                    listing_reply(
                        &req.target,
                        "AlbumImage",
                        Some(json!([
                            album_image_row("Alb1", "Img3", MD5_A, Some("3.jpg"), false),
                            album_image_row("Alb1", "Img4", MD5_A, Some("4.jpg"), false),
                        ])),
                        json!({ "Total": 3, "Start": 3, "Count": 2 }),
                    )
                }
            }),
        ),
        (
            "zero_total_with_row",
            ListOp::AlbumImages,
            Box::new(|req| {
                listing_reply(
                    &req.target,
                    "AlbumImage",
                    Some(json!([album_image_row(
                        "Alb1",
                        "Img1",
                        MD5_A,
                        Some("1.jpg"),
                        false
                    )])),
                    json!({ "Total": 0, "Start": 1, "Count": 1 }),
                )
            }),
        ),
    ];
    for (case, op, handler) in cases {
        assert_listing_fails(case, op, move |req| handler(req));
    }
}

#[test]
fn listing_rejects_bad_or_duplicate_rows() {
    type Case = (&'static str, ListOp, fn(&CapturedRequest) -> Reply);
    let cases: &[Case] = &[
        ("dup_image_same_page", ListOp::AlbumImages, |req| {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([
                    album_image_row("Alb1", "DupKey", MD5_A, Some("1.jpg"), false),
                    album_image_row("Alb1", "DupKey", MD5_A, Some("2.jpg"), false),
                ])),
                json!({ "Total": 2, "Start": 1, "Count": 2 }),
            )
        }),
        ("dup_image_across_pages", ListOp::AlbumImages, |req| {
            let (start, name) = if query_param(&req.target, "start") == Some("1") {
                (1, "1.jpg")
            } else {
                (2, "1b.jpg")
            };
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "Alb1",
                    "DupKey",
                    MD5_A,
                    Some(name),
                    false
                )])),
                json!({ "Total": 2, "Start": start, "Count": 1 }),
            )
        }),
        ("dup_child_node", ListOp::Children, |req| {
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
                    ),
                ])),
                json!({ "Total": 2, "Start": 1, "Count": 2 }),
            )
        }),
        ("missing_processing_field", ListOp::AlbumImages, |req| {
            let mut row = album_image_row("Alb1", "Img1", MD5_A, Some("1.jpg"), false);
            row.as_object_mut().unwrap().remove("Processing");
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([row])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("bad_filename_type", ListOp::AlbumImages, |req| {
            let mut row = album_image_row("Alb1", "Img1", MD5_A, Some("1.jpg"), false);
            row["FileName"] = json!(42);
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([row])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("missing_child_type", ListOp::Children, |req| {
            let mut row = node_row("N1", "Sub", "Folder", Some("Unlisted"), None, None);
            row.as_object_mut().unwrap().remove("Type");
            listing_reply(
                &req.target,
                "Node",
                Some(json!([row])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("wrong_album_uri", ListOp::AlbumImagesAndFind, |req| {
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([album_image_row(
                    "OtherAlb",
                    "Img1",
                    MD5_A,
                    Some("1.jpg"),
                    false
                )])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("mismatched_image_key", ListOp::AlbumImagesAndFind, |req| {
            let mut row = album_image_row("Alb1", "ImgA", MD5_A, Some("1.jpg"), false);
            row["ImageKey"] = json!("ImgB");
            listing_reply(
                &req.target,
                "AlbumImage",
                Some(json!([row])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("mismatched_node_id", ListOp::Children, |req| {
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
        }),
        ("wrong_parent_node", ListOp::Children, |req| {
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
        }),
    ];
    for &(case, op, handler) in cases {
        assert_listing_fails(case, op, handler);
    }
}

#[test]
fn albums_rejects_short_duplicate_or_malformed_listings() {
    let stop = AtomicBool::new(false);
    let auth = || authuser_reply(Some("/api/v2/node/root1"), Some("/api/v2/user/nick!albums"));

    let cases: &[(&str, HandlerFn)] = &[
        ("short_missing_uri_locator", |_| {
            ok_reply(json!({
                "Album": [album_json("A1", "One")],
                "Pages": { "Start": 1, "Count": 1, "Total": 2 }
            }))
        }),
        ("page2_empty_early", |req| {
            if query_param(&req.target, "start") == Some("1") {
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
        }),
        ("duplicate_across_pages", |req| {
            let (start, name) = if query_param(&req.target, "start") == Some("1") {
                (1, "One")
            } else {
                (2, "One Again")
            };
            listing_reply(
                &req.target,
                "Album",
                Some(json!([album_json("A1", name)])),
                json!({ "Total": 2, "Start": start, "Count": 1 }),
            )
        }),
        ("mismatched_album_key", |req| {
            let mut alb = album_json("A1", "One");
            alb["AlbumKey"] = json!("Other");
            listing_reply(
                &req.target,
                "Album",
                Some(json!([alb])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("invalid_album_uri", |req| {
            let mut alb = album_json("A1", "One");
            alb["Uri"] = json!("/api/v2/album/bad!key");
            listing_reply(
                &req.target,
                "Album",
                Some(json!([alb])),
                json!({ "Total": 1, "Start": 1, "Count": 1 }),
            )
        }),
        ("server_500", |_| {
            Reply::text("500 Internal Server Error", "boom")
        }),
        ("invalid_user_albums_uri", |_| {
            Reply::text("404 Not Found", "unused")
        }),
    ];

    for &(case, albums_handler) in cases {
        let srv = FakeServer::start(move |req| {
            if req.target.starts_with("/api/v2!authuser") {
                if case == "invalid_user_albums_uri" {
                    authuser_reply(None, Some("/api/v2/album/not-albums"))
                } else {
                    auth()
                }
            } else {
                albums_handler(req)
            }
        });
        assert_safe_listing_error(
            &test_client(srv.endpoints()).albums(&stop).unwrap_err(),
            case,
        );
    }
}

// ---- Create gallery & create folder ----

fn assert_create_common_behavior<T: std::fmt::Debug>(
    kind: &str,
    bad_parent: &str,
    call: impl Fn(&Client, &str, &str, &AtomicBool) -> Result<T, SmugError>,
    post_ok_reply: impl Fn() -> Reply + Send + Sync + Clone + 'static,
    readback_ok_reply: impl Fn() -> Reply + Send + Sync + Clone + 'static,
) {
    let stop = AtomicBool::new(false);

    // Invalid parent URI & blank name refused before any network request.
    let unused = FakeServer::start(|_| Reply::text("500 Internal Server Error", "unused"));
    let c = test_client(unused.endpoints());
    assert!(
        matches!(
            call(&c, bad_parent, "Name", &stop),
            Err(SmugError::Refused(_))
        ),
        "{kind}: bad parent"
    );
    assert!(
        matches!(
            call(&c, "/api/v2/node/Parent1", "   \t ", &stop),
            Err(SmugError::Refused(_))
        ),
        "{kind}: blank name"
    );
    assert!(
        unused.requests().is_empty(),
        "{kind}: pre-validation must send 0 requests"
    );

    // Refusal (HTTP 400 and JSON Code 400) -> Refused, 1 POST.
    for (case, reply) in [
        ("http_400", Reply::text("400 Bad Request", "duplicate")),
        (
            "json_400",
            Reply::json(json!({ "Code": 400, "Message": "Duplicate name" })),
        ),
    ] {
        let reply = Arc::new(Mutex::new(Some(reply)));
        let srv = FakeServer::start(move |_| {
            reply
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Reply::text("500 Internal Server Error", "retried"))
        });
        let err = call(
            &test_client(srv.endpoints()),
            "/api/v2/node/Parent1",
            "Name",
            &stop,
        )
        .unwrap_err();
        assert!(
            matches!(err, SmugError::Refused(_)),
            "{kind}/{case}: {err:?}"
        );
        assert_eq!(count_posts(&srv), 1, "{kind}/{case}");
    }

    // Lost reply (DropAfterBody, 503, 500) -> Uncertain, 1 POST.
    for (case, status) in [
        ("drop_after_body", None),
        ("503", Some("503 Service Unavailable")),
        ("500", Some("500 Internal Server Error")),
    ] {
        let srv = FakeServer::start(move |_| match status {
            None => Reply::DropAfterBody,
            Some(s) => Reply::text(s, "boom"),
        });
        let err = call(
            &test_client(srv.endpoints()),
            "/api/v2/node/Parent1",
            "Name",
            &stop,
        )
        .unwrap_err();
        assert!(
            matches!(err, SmugError::Uncertain(_)),
            "{kind}/{case}: {err:?}"
        );
        assert_eq!(count_posts(&srv), 1, "{kind}/{case}");
    }

    // Stopped before POST -> Cancelled, 0 POSTs.
    let pre_srv = FakeServer::start(|_| Reply::text("500 Internal Server Error", "should not run"));
    assert_eq!(
        call(
            &test_client(pre_srv.endpoints()),
            "/api/v2/node/Parent1",
            "Name",
            &AtomicBool::new(true)
        )
        .unwrap_err(),
        SmugError::Cancelled,
        "{kind}: stop_before_post"
    );
    assert_eq!(count_posts(&pre_srv), 0, "{kind}: stop_before_post");

    // Stopped after POST (before readback) -> Uncertain, 1 POST.
    let stop_after = Arc::new(AtomicBool::new(false));
    let stop_after_bg = stop_after.clone();
    let after_srv = FakeServer::start(move |req| {
        if req.method == "POST" {
            stop_after_bg.store(true, Ordering::Relaxed);
            post_ok_reply()
        } else {
            readback_ok_reply()
        }
    });
    let err = call(
        &test_client(after_srv.endpoints()),
        "/api/v2/node/Parent1",
        "Name",
        &stop_after,
    )
    .unwrap_err();
    assert!(
        matches!(err, SmugError::Uncertain(_)),
        "{kind}: stop_after_post: {err:?}"
    );
    assert_eq!(count_posts(&after_srv), 1, "{kind}: stop_after_post");

    // Stopped mid-POST -> Uncertain.
    let stop_mid = Arc::new(AtomicBool::new(false));
    let stop_mid_bg = stop_mid.clone();
    let release = Arc::new(AtomicBool::new(false));
    let stall_srv = FakeServer::start_stalling(
        16,
        Arc::new(move || stop_mid_bg.store(true, Ordering::Relaxed)),
        release.clone(),
    );
    let err = call(
        &test_client(stall_srv.endpoints()),
        "/api/v2/node/Parent1",
        "Name",
        &stop_mid,
    )
    .unwrap_err();
    release.store(true, Ordering::Relaxed);
    assert!(
        matches!(err, SmugError::Uncertain(_)),
        "{kind}: stop_mid_post: {err:?}"
    );
}

#[test]
fn create_gallery_lifecycle_validation_and_stop() {
    let stop = AtomicBool::new(false);

    assert_create_common_behavior(
        "gallery",
        "/api/v2/album/Alb1",
        |c, p, n, s| c.create_gallery(p, n, s),
        || {
            created_reply(
                json!({ "Node": node_row("GalNode1", "Name", "Album", Some("Unlisted"), Some("/api/v2/node/Parent1"), Some("/api/v2/album/AlbNew1")) }),
            )
        },
        || ok_reply(json!({ "Album": album_json("AlbNew1", "Name") })),
    );

    // 1. Success in a nested folder with trimmed name, confirmed via ParentNode.
    let ok_parent = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/SubDir1!children") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                (&body["Type"], &body["Name"], &body["Privacy"]),
                (&json!("Album"), &json!("Autumn"), &json!("Unlisted"))
            );
            created_reply(json!({
                "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/SubDir1"), Some("/api/v2/album/AlbNew1"))
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/album/AlbNew1") {
            ok_reply(json!({ "Album": album_json("AlbNew1", "Autumn") }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    let created = test_client(ok_parent.endpoints())
        .create_gallery("/api/v2/node/SubDir1", "  Autumn  ", &stop)
        .unwrap();
    assert_eq!(
        (created.uri.as_str(), created.name.as_str()),
        ("/api/v2/album/AlbNew1", "Autumn")
    );
    assert_eq!(count_posts(&ok_parent), 1);

    // 2. Success when reply omits ParentNode: confirmed via Parent!children.
    let ok_children = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent!children") {
            created_reply(json!({
                "Node": node_row("GalNode1", " Autumn ", "Album", Some("Unlisted"), None, Some("/api/v2/album/Alb1"))
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/album/Alb1") {
            ok_reply(json!({ "Album": album_json("Alb1", "Autumn") }))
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
    let created2 = test_client(ok_children.endpoints())
        .create_gallery("/api/v2/node/Parent", "  Autumn ", &stop)
        .unwrap();
    assert_eq!(created2.uri, "/api/v2/album/Alb1");
    assert_eq!(count_posts(&ok_children), 1);

    // 3. Mismatched POST / read-back replies -> Uncertain (1 POST), naming URL when present.
    type Case = (
        &'static str,
        fn(&CapturedRequest) -> Reply,
        Option<&'static str>,
    );
    let bad_cases: &[Case] = &[
        (
            "wrong_parent_on_post",
            |_| {
                created_reply(json!({
                    "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/WrongParent"), Some("/api/v2/album/Alb1"))
                }))
            },
            None,
        ),
        (
            "wrong_name_on_post",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Wrong", "Album", Some("Unlisted"), None, Some("/api/v2/album/Wrong"))
                    }))
                } else {
                    ok_reply(json!({ "Album": album_json("Wrong", "Wrong") }))
                }
            },
            None,
        ),
        (
            "readback_404",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/Parent"), Some("/api/v2/album/Alb1"))
                    }))
                } else {
                    Reply::text("404 Not Found", "gone")
                }
            },
            Some("https://member.smugmug.com/GalNode1"),
        ),
        (
            "readback_public",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/Parent"), Some("/api/v2/album/Alb1"))
                    }))
                } else {
                    ok_reply(
                        json!({ "Album": album_json_with_privacy("Alb1", "Autumn", "Public") }),
                    )
                }
            },
            Some("https://member.smugmug.com/Alb1"),
        ),
        (
            "readback_wrong_album",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/Parent"), Some("/api/v2/album/Alb1"))
                    }))
                } else {
                    ok_reply(json!({ "Album": album_json("OtherAlb", "Autumn") }))
                }
            },
            Some("https://member.smugmug.com/"),
        ),
        (
            "readback_wrong_name",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), Some("/api/v2/node/Parent"), Some("/api/v2/album/Alb1"))
                    }))
                } else {
                    ok_reply(json!({ "Album": album_json("Alb1", "Wrong") }))
                }
            },
            None,
        ),
        (
            "missing_from_parent_children",
            |req| {
                if req.method == "POST" {
                    created_reply(json!({
                        "Node": node_row("GalNode1", "Autumn", "Album", Some("Unlisted"), None, Some("/api/v2/album/Alb1"))
                    }))
                } else if req.target.starts_with("/api/v2/album/Alb1") {
                    ok_reply(json!({ "Album": album_json("Alb1", "Autumn") }))
                } else {
                    listing_reply(
                        &req.target,
                        "Node",
                        None,
                        json!({ "Total": 0, "Start": 1, "Count": 0 }),
                    )
                }
            },
            None,
        ),
    ];

    for &(case, handler, expected_url) in bad_cases {
        let srv = FakeServer::start(handler);
        let err = test_client(srv.endpoints())
            .create_gallery("/api/v2/node/Parent", "Autumn", &stop)
            .unwrap_err();
        assert_eq!(count_posts(&srv), 1, "case {case}");
        match err {
            SmugError::Uncertain(msg) => {
                if let Some(url) = expected_url {
                    assert!(msg.contains(url), "case {case}: expected {url} in {msg}");
                }
            }
            other => panic!("case {case}: expected Uncertain, got {other:?}"),
        }
    }
}

#[test]
fn create_folder_lifecycle_validation_and_stop() {
    let stop = AtomicBool::new(false);

    assert_create_common_behavior(
        "folder",
        "/api/v2/node/bad!id",
        |c, p, n, s| c.create_folder(p, n, s),
        || {
            created_reply(
                json!({ "Node": node_row("DirNew1", "Name", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None) }),
            )
        },
        || {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Name", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None) }),
            )
        },
    );

    // 1. Success confirmed via read-back ParentNode URI (name trimmed, 1 POST).
    let ok_parent = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent1!children") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                (&body["Type"], &body["Name"], &body["Privacy"]),
                (&json!("Folder"), &json!("Seasons"), &json!("Unlisted"))
            );
            created_reply(json!({
                "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
            }))
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/DirNew1") {
            ok_reply(json!({
                "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
            }))
        } else {
            Reply::text("404 Not Found", "nope")
        }
    });
    assert_eq!(
        test_client(ok_parent.endpoints())
            .create_folder("/api/v2/node/Parent1", "  Seasons  ", &stop)
            .unwrap(),
        "/api/v2/node/DirNew1"
    );
    assert_eq!(count_posts(&ok_parent), 1);

    // 2. Success confirmed via parent's !children when read-back omits ParentNode.
    let ok_children = FakeServer::start(|req| {
        if req.method == "POST" && req.target.starts_with("/api/v2/node/Parent1!children") {
            created_reply(
                json!({ "Node": node_row("DirNew2", "Winter", "Folder", Some("Unlisted"), None, None) }),
            )
        } else if req.method == "GET" && req.target.starts_with("/api/v2/node/DirNew2") {
            ok_reply(
                json!({ "Node": node_row("DirNew2", "Winter", "Folder", Some("Unlisted"), None, None) }),
            )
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
    assert_eq!(
        test_client(ok_children.endpoints())
            .create_folder("/api/v2/node/Parent1", "Winter", &stop)
            .unwrap(),
        "/api/v2/node/DirNew2"
    );
    assert_eq!(count_posts(&ok_children), 1);

    // 3. Mismatched POST / read-back replies -> all Uncertain, 1 POST.
    let post_ok = || {
        created_reply(json!({
            "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
        }))
    };
    let bad_cases: &[(&str, HandlerFn)] = &[
        ("wrong_name_on_post", |_| {
            created_reply(json!({
                "Node": node_row("DirNew1", "Wrong", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None)
            }))
        }),
        ("readback_404", |_| Reply::text("404 Not Found", "gone")),
        ("readback_wrong_node_id", |_| {
            ok_reply(
                json!({ "Node": node_row("OtherDir", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None) }),
            )
        }),
        ("readback_wrong_type_album", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Seasons", "Album", Some("Unlisted"), Some("/api/v2/node/Parent1"), Some("/api/v2/album/A1")) }),
            )
        }),
        ("readback_wrong_parent", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), Some("/api/v2/node/OtherParent"), None) }),
            )
        }),
        ("readback_wrong_name", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Wrong", "Folder", Some("Unlisted"), Some("/api/v2/node/Parent1"), None) }),
            )
        }),
        ("missing_from_parent_children", |req| {
            if req.target.starts_with("/api/v2/node/DirNew1") {
                ok_reply(
                    json!({ "Node": node_row("DirNew1", "Seasons", "Folder", Some("Unlisted"), None, None) }),
                )
            } else {
                listing_reply(
                    &req.target,
                    "Node",
                    None,
                    json!({ "Total": 0, "Start": 1, "Count": 0 }),
                )
            }
        }),
        ("readback_privacy_public", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Seasons", "Folder", Some("Public"), Some("/api/v2/node/Parent1"), None) }),
            )
        }),
        ("readback_privacy_private", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Seasons", "Folder", Some("Private"), Some("/api/v2/node/Parent1"), None) }),
            )
        }),
        ("readback_privacy_none", |_| {
            ok_reply(
                json!({ "Node": node_row("DirNew1", "Seasons", "Folder", None, Some("/api/v2/node/Parent1"), None) }),
            )
        }),
    ];

    for &(case, handler) in bad_cases {
        let srv = FakeServer::start(move |req| {
            if case != "wrong_name_on_post" && req.method == "POST" {
                post_ok()
            } else {
                handler(req)
            }
        });
        let err = test_client(srv.endpoints())
            .create_folder("/api/v2/node/Parent1", "Seasons", &stop)
            .unwrap_err();
        assert_eq!(count_posts(&srv), 1, "case {case}");
        assert!(
            matches!(err, SmugError::Uncertain(_)),
            "case {case}: {err:?}"
        );
    }
}
