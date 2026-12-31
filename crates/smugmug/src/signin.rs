use crate::client::{READ_LIMIT, limited};
use crate::errors::map_error;
use crate::{Endpoints, USER_AGENT, build_runtime, run_cancellable};
use contract::{AccessToken, ApiKey, SmugError};
use percent_encoding::percent_decode_str;
use smugmug_api::v2::{
    OAuth1Token, SmugMugError, oauth1_access_token_with_url, oauth1_authorize_url_with_base,
    oauth1_request_token_with_url,
};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const REQUEST_TOKEN_PATH: &str = "/services/oauth/1.0a/getRequestToken/";
const AUTHORIZE_PATH: &str = "/services/oauth/1.0a/authorize/";
const ACCESS_TOKEN_PATH: &str = "/services/oauth/1.0a/getAccessToken/";

const CALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(20);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CALLBACK_REQUEST_BYTES: usize = 8 * 1024;

const OK_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>SmugMug Sign-In</title></head><body><p>Signed in to SmugMug. You can close this tab.</p></body></html>";
const ERR_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>SmugMug Sign-In</title></head><body><p>Sign-in did not succeed. You can close this tab.</p></body></html>";

/// Interactive OAuth 1.0a sign-in session.
///
/// Starts a loopback-only HTTP listener by default so the user authorizes in the browser and
/// is redirected back automatically; if SmugMug refuses loopback callbacks (or if [`Self::start_oob`]
/// is used), falls back to an `oob` verification code entered via [`Self::finish_with_code`].
pub struct SignIn {
    api_key: ApiKey,
    endpoints: Endpoints,
    request_token: OAuth1Token,
    authorize_url: String,
    callback_url: Option<String>,
    listener: Option<TcpListener>,
    read_limit: Duration,
}

impl SignIn {
    /// Starts sign-in against SmugMug's production OAuth endpoints.
    pub fn start(api_key: ApiKey) -> Result<Self, SmugError> {
        Self::start_with_endpoints(api_key, Endpoints::production())
    }

    /// Starts sign-in against injectable endpoints (for testing with a local server).
    ///
    /// Tries a loopback callback on `http://127.0.0.1:<port>/` first; if SmugMug refuses the
    /// loopback callback, falls back to `oob` (`self.is_oob() == true`).
    pub fn start_with_endpoints(api_key: ApiKey, endpoints: Endpoints) -> Result<Self, SmugError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|err| SmugError::Unreachable(format!("binding loopback listener: {err}")))?;
        let port = listener
            .local_addr()
            .map_err(|err| SmugError::Unreachable(format!("reading loopback port: {err}")))?
            .port();
        let callback = format!("http://127.0.0.1:{port}/");

        let runtime = build_runtime()?;
        let req_url = oauth_endpoint(&endpoints.oauth, REQUEST_TOKEN_PATH);

        let token_res = runtime.block_on(limited(
            READ_LIMIT,
            oauth1_request_token_with_url(
                &req_url,
                &api_key.key,
                &api_key.secret,
                &callback,
                Some(USER_AGENT),
            ),
        ));

        match token_res {
            Ok(request_token) => {
                let authorize_url = build_authorize_url(&endpoints.oauth, &request_token)?;
                Ok(Self {
                    api_key,
                    endpoints,
                    request_token,
                    authorize_url,
                    callback_url: Some(callback),
                    listener: Some(listener),
                    read_limit: READ_LIMIT,
                })
            }
            Err(SmugMugError::Auth(_)) => {
                // Loopback callback may have been refused; fall back to out-of-band PIN flow.
                drop(listener);
                let request_token = runtime
                    .block_on(limited(
                        READ_LIMIT,
                        oauth1_request_token_with_url(
                            &req_url,
                            &api_key.key,
                            &api_key.secret,
                            "oob",
                            Some(USER_AGENT),
                        ),
                    ))
                    .map_err(|err| map_error(&err))?;
                let authorize_url = build_authorize_url(&endpoints.oauth, &request_token)?;
                Ok(Self {
                    api_key,
                    endpoints,
                    request_token,
                    authorize_url,
                    callback_url: None,
                    listener: None,
                    read_limit: READ_LIMIT,
                })
            }
            Err(err) => Err(map_error(&err)),
        }
    }

    /// Starts sign-in directly in `oob` (typed 6-digit verification code) mode.
    pub fn start_oob(api_key: ApiKey) -> Result<Self, SmugError> {
        Self::start_oob_with_endpoints(api_key, Endpoints::production())
    }

    /// Starts `oob` sign-in against injectable endpoints.
    pub fn start_oob_with_endpoints(
        api_key: ApiKey,
        endpoints: Endpoints,
    ) -> Result<Self, SmugError> {
        let runtime = build_runtime()?;
        let req_url = oauth_endpoint(&endpoints.oauth, REQUEST_TOKEN_PATH);
        let request_token = runtime
            .block_on(limited(
                READ_LIMIT,
                oauth1_request_token_with_url(
                    &req_url,
                    &api_key.key,
                    &api_key.secret,
                    "oob",
                    Some(USER_AGENT),
                ),
            ))
            .map_err(|err| map_error(&err))?;
        let authorize_url = build_authorize_url(&endpoints.oauth, &request_token)?;
        Ok(Self {
            api_key,
            endpoints,
            request_token,
            authorize_url,
            callback_url: None,
            listener: None,
            read_limit: READ_LIMIT,
        })
    }

    /// Overrides the read limit applied to the OAuth token exchange (useful in tests).
    pub fn with_read_limit(mut self, limit: Duration) -> Self {
        self.read_limit = limit;
        self
    }

    /// URL for the caller to open in the member's browser.
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// `true` when sign-in is using `oob` and the caller should prompt for the 6-digit code
    /// and pass it to [`Self::finish_with_code`].
    pub fn is_oob(&self) -> bool {
        self.listener.is_none()
    }

    /// The loopback callback URL if a local listener is active.
    pub fn callback_url(&self) -> Option<&str> {
        self.callback_url.as_deref()
    }

    /// Waits for the browser callback on loopback, validates `oauth_token`, serves a plain
    /// confirmation page, and exchanges `oauth_verifier` for an [`AccessToken`].
    ///
    /// Stops and closes the listener immediately on `stop` or `timeout`.
    pub fn wait(mut self, stop: &AtomicBool, timeout: Duration) -> Result<AccessToken, SmugError> {
        let listener = self.listener.take().ok_or_else(|| {
            SmugError::Refused("sign-in is in oob mode; call finish_with_code instead".to_string())
        })?;
        listener.set_nonblocking(true).map_err(|err| {
            SmugError::Unreachable(format!("configuring loopback listener: {err}"))
        })?;

        let deadline = Instant::now() + timeout;
        let verifier = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(SmugError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(SmugError::Auth(
                    "timed out waiting for SmugMug sign-in".to_string(),
                ));
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    match handle_callback_connection(stream, &self.request_token.token) {
                        CallbackOutcome::Ignore => continue,
                        CallbackOutcome::Verifier(v) => break v,
                        CallbackOutcome::Failed(err) => return Err(err),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(remaining.min(CALLBACK_POLL_INTERVAL));
                }
                Err(err) => {
                    return Err(SmugError::Unreachable(format!(
                        "accepting sign-in callback: {err}"
                    )));
                }
            }
        };
        drop(listener);

        if stop.load(Ordering::Relaxed) {
            return Err(SmugError::Cancelled);
        }
        self.exchange_verifier(&verifier, stop)
    }

    /// Completes sign-in using a typed verification code (the `oob` 6-digit PIN).
    pub fn finish_with_code(mut self, code: &str) -> Result<AccessToken, SmugError> {
        self.listener.take();
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Err(SmugError::Auth("verification code is empty".to_string()));
        }
        let never_stop = AtomicBool::new(false);
        self.exchange_verifier(trimmed, &never_stop)
    }

    fn exchange_verifier(
        &self,
        verifier: &str,
        stop: &AtomicBool,
    ) -> Result<AccessToken, SmugError> {
        let runtime = build_runtime()?;
        let access_url = oauth_endpoint(&self.endpoints.oauth, ACCESS_TOKEN_PATH);
        let token = runtime.block_on(async {
            let result = run_cancellable(stop, async {
                Ok(limited(
                    self.read_limit,
                    oauth1_access_token_with_url(
                        &access_url,
                        &self.api_key.key,
                        &self.api_key.secret,
                        &self.request_token,
                        verifier,
                        Some(USER_AGENT),
                    ),
                )
                .await)
            })
            .await?;
            result.map_err(|err| map_error(&err))
        })?;
        Ok(AccessToken {
            token: token.token,
            secret: token.secret,
        })
    }
}

enum CallbackOutcome {
    Ignore,
    Verifier(String),
    Failed(SmugError),
}

fn handle_callback_connection(mut stream: TcpStream, expected_token: &str) -> CallbackOutcome {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

    let Some(target) = read_request_target(&mut stream) else {
        return CallbackOutcome::Ignore;
    };

    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    if path != "/" {
        write_http_response(&mut stream, "404 Not Found", "Not found");
        return CallbackOutcome::Ignore;
    }

    let mut received_token = None;
    let mut verifier = None;
    for (k, v) in parse_query(query) {
        match k.as_str() {
            "oauth_token" => received_token = Some(v),
            "oauth_verifier" => verifier = Some(v),
            _ => {}
        }
    }

    match received_token.as_deref() {
        Some(tok) if tok == expected_token => {}
        Some(_) => {
            write_http_response(&mut stream, "400 Bad Request", ERR_HTML);
            return CallbackOutcome::Failed(SmugError::Auth(
                "callback oauth_token did not match request token".to_string(),
            ));
        }
        None => {
            write_http_response(&mut stream, "400 Bad Request", ERR_HTML);
            return CallbackOutcome::Failed(SmugError::Auth(
                "callback missing oauth_token".to_string(),
            ));
        }
    }

    match verifier.filter(|v| !v.is_empty()) {
        Some(v) => {
            write_http_response(&mut stream, "200 OK", OK_HTML);
            CallbackOutcome::Verifier(v)
        }
        None => {
            write_http_response(&mut stream, "400 Bad Request", ERR_HTML);
            CallbackOutcome::Failed(SmugError::Auth(
                "callback missing oauth_verifier".to_string(),
            ))
        }
    }
}

fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    while buf.len() < MAX_CALLBACK_REQUEST_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(2).any(|w| w == b"\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let line = std::str::from_utf8(&buf).ok()?.split("\r\n").next()?;
    let mut parts = line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.to_string())
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_form_component(k), decode_form_component(v))
        })
        .collect()
}

fn decode_form_component(input: &str) -> String {
    let plus_as_space = input.replace('+', " ");
    percent_decode_str(&plus_as_space)
        .decode_utf8_lossy()
        .into_owned()
}

fn oauth_endpoint(origin: &str, path: &str) -> String {
    format!("{}{}", origin.trim_end_matches('/'), path)
}

fn build_authorize_url(origin: &str, token: &OAuth1Token) -> Result<String, SmugError> {
    let base = oauth_endpoint(origin, AUTHORIZE_PATH);
    let url = oauth1_authorize_url_with_base(&base, token, "Full", "Modify")
        .map_err(|err| map_error(&err))?;
    Ok(url.into())
}
