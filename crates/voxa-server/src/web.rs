//! The web admin page: the server's channels, people and settings in a browser, looking
//! like the Voxa client.
//!
//! * Plain HTTP on `web_bind:web_port`; put a reverse proxy (e.g. Nginx Proxy Manager) in
//!   front of it for HTTPS. Behind a proxy on the local network the visitor's address is
//!   taken from `X-Real-IP` / `X-Forwarded-For`.
//! * Sign-in proves ownership of a Voxa identity without sending it: an X25519 key
//!   agreement with a one-time server key, then an HMAC over the challenge and the page's
//!   origin. Either the page computes it (the key is pasted and never leaves the browser)
//!   or the installed Voxa client does (`voxa://web-login` link, after the user agrees),
//!   handing the proof back to that origin in the user's own browser. Binding the origin
//!   means a proof obtained by a look-alike site is useless on the real one, provided the
//!   origin is one this page really has: `web_allowed_origins`, or (1.26.0+) the address
//!   of the first administrator sign-in, remembered in `web_origin.txt`.
//! * A signed-in page is an ordinary session of that identity (shown with platform "Web",
//!   no voice): every action goes through the same handler and permission checks as the
//!   desktop client. Updates are streamed to the page with Server-Sent Events, actions
//!   are POSTed as JSON.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;
use tracing::{debug, info, warn};
use voxa_proto::identity::uid_from_public;
use voxa_proto::*;

use crate::state::{Out, Outbox, Server, MIN_CLIENT_VERSION, OUTBOX_SIZE};

const INDEX: &str = include_str!("web/index.html");
const STYLE: &str = include_str!("web/style.css");
const CRYPTO_JS: &str = include_str!("web/crypto.js");
const APP_JS: &str = include_str!("web/app.js");
const ICON: &str = include_str!("web/icon.svg");

const COOKIE: &str = "voxa_web";
/// A sign-in lasts this long; then the page asks for the identity again.
const LOGIN_LIFETIME: Duration = Duration::from_secs(12 * 3600);
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);
const MAX_CHALLENGES: usize = 2000;
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 512;
/// Failed sign-ins per address before it has to wait (`FAIL_WINDOW`).
const MAX_FAILURES: u32 = 10;
const FAIL_WINDOW: Duration = Duration::from_secs(600);

struct Challenge {
    private: [u8; 32],
    public: Vec<u8>,
    nonce: [u8; 32],
    created: Instant,
}

struct Login {
    uid: String,
    origin: String,
    nickname: String,
    server_password: Option<String>,
    /// Channel path to join (empty = the default channel) and its password.
    channel: String,
    channel_password: Option<String>,
    created: Instant,
    /// The live session of the open page, if any: (client id, its close signal).
    client: Option<(ClientId, Arc<Notify>)>,
}

#[derive(Default)]
struct Web {
    challenges: Mutex<HashMap<String, Challenge>>,
    logins: Mutex<HashMap<String, Login>>,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k == "cookie")
            .flat_map(|(_, v)| v.split(';'))
            .filter_map(|p| p.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    }

    /// A query parameter (percent-decoded).
    fn param(&self, name: &str) -> Option<String> {
        self.query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| percent_decode(v))
    }

    /// The page's origin as the browser sees it (`https://admin.example.com`). Behind a
    /// reverse proxy on this PC / the local network the forwarded scheme and host count.
    fn origins(&self, proxied: bool) -> Vec<String> {
        let scheme = if proxied { self.header("x-forwarded-proto").unwrap_or("http") } else { "http" };
        let scheme = if scheme.eq_ignore_ascii_case("https") { "https" } else { "http" };
        let mut hosts = Vec::new();
        if proxied {
            if let Some(h) = self.header("x-forwarded-host") {
                hosts.push(h.split(',').next().unwrap_or(h).trim());
            }
        }
        if let Some(h) = self.header("host") {
            hosts.push(h);
        }
        hosts.into_iter().filter(|h| !h.is_empty()).map(|h| format!("{scheme}://{}", h.to_ascii_lowercase())).collect()
    }

    /// Requests from the page itself carry this header; other sites cannot add it
    /// without a CORS preflight, which is never answered.
    fn sent_by_page(&self) -> bool {
        self.header("x-voxa") == Some("1")
    }
}

pub async fn run(server: Arc<Server>, listener: TcpListener) {
    let web = Arc::new(Web::default());
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
        let (server, web) = (server.clone(), web.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = connection(server, web, stream, peer).await {
                debug!("web: {peer}: {e}");
            }
        });
    }
}

async fn connection(server: Arc<Server>, web: Arc<Web>, mut s: TcpStream, peer: SocketAddr) -> std::io::Result<()> {
    let _ = s.set_nodelay(true);
    let Ok(Some(req)) = timeout(Duration::from_secs(30), read_request(&mut s, &web)).await else {
        return respond(&mut s, "400 Bad Request", "text/plain", &[], b"Bad request").await;
    };
    let ip = client_ip(peer, &req);
    let proxied = from_local_proxy(peer);
    let secure = req.header("x-forwarded-proto").map(|p| p.eq_ignore_ascii_case("https")).unwrap_or(false);
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => static_file(&mut s, "text/html; charset=utf-8", INDEX).await,
        ("GET", "/style.css") => static_file(&mut s, "text/css; charset=utf-8", STYLE).await,
        ("GET", "/crypto.js") => static_file(&mut s, "text/javascript; charset=utf-8", CRYPTO_JS).await,
        ("GET", "/app.js") => static_file(&mut s, "text/javascript; charset=utf-8", APP_JS).await,
        ("GET", "/api/server-icon") if admitted_uid(&server, &web, &req).is_some() => {
            let icon = server.state.lock().server_icon.clone();
            match icon {
                Some(b) => respond(&mut s, "200 OK", if image_kind(&b) == Some("png") { "image/png" } else { "image/jpeg" }, &[], &b).await,
                None => respond(&mut s, "404 Not Found", "text/plain", &[], b"No icon").await,
            }
        }
        ("GET", "/icon.svg") | ("GET", "/favicon.ico") => static_file(&mut s, "image/svg+xml", ICON).await,
        // Languages (1.30.0+): the list (with procedural flag shapes), and each language's
        // translations (Voxa's files).
        ("GET", "/i18n/langs.json") => {
            let list: Vec<serde_json::Value> = voxa_proto::i18n::LANGS
                .iter()
                .map(|l| serde_json::json!({ "code": l.code, "name": l.name, "english": l.english, "rtl": l.rtl, "flag": voxa_proto::flags::flag_json(l.code) }))
                .collect();
            json(&mut s, "200 OK", &[], &serde_json::Value::from(list)).await
        }
        ("GET", p) if p.starts_with("/i18n/") && p.ends_with(".json") => match p.strip_prefix("/i18n/").and_then(|s| s.strip_suffix(".json")).and_then(voxa_proto::i18n::json) {
            Some(body) => static_file(&mut s, "application/json; charset=utf-8", body).await,
            None => respond(&mut s, "404 Not Found", "text/plain", &[], b"Not found").await,
        },
        ("GET", "/api/challenge") => challenge(&server, &web, &mut s).await,
        ("GET", "/api/session") => match signed_in(&web, &req) {
            Some(j) => json(&mut s, "200 OK", &[], &serde_json::json!({ "signed_in": true, "uid": j.uid, "nickname": j.nickname })).await,
            None => json(&mut s, "200 OK", &[], &serde_json::json!({ "signed_in": false })).await,
        },
        ("POST", "/api/login") if req.sent_by_page() => login(&server, &web, &mut s, &req, ip, secure, proxied).await,
        ("GET", "/api/channels") => channels(&server, &mut s).await,
        ("GET" | "POST", "/api/files" | "/api/files/upload" | "/api/files/download")
            if req.sent_by_page() || req.method == "GET" && req.path == "/api/files/download" =>
        {
            web_files(&server, &web, &req, &mut s).await
        }
        ("GET", "/api/prefs") => prefs(&server, &web, &mut s, &req).await,
        ("POST", "/api/prefs") if req.sent_by_page() => save_prefs(&server, &web, &mut s, &req).await,
        ("GET", "/api/avatar") => avatar(&server, &web, &mut s, &req).await,
        ("GET", "/api/stats") => stats(&server, &web, &mut s, &req).await,
        ("POST", "/api/logout") if req.sent_by_page() => logout(&server, &web, &mut s, &req, secure).await,
        ("GET", "/api/events") => events(&server, &web, &mut s, &req, ip).await,
        ("POST", "/api/send") if req.sent_by_page() => send(&server, &web, &mut s, &req).await,
        ("GET", p) if p.starts_with("/api/image/") => image(&server, &web, &mut s, &req, &p["/api/image/".len()..]).await,
        _ => respond(&mut s, "404 Not Found", "text/plain", &[], b"Not found").await,
    }
}

// ------------------------------------------------------------------ sign-in

async fn challenge(server: &Server, web: &Web, s: &mut TcpStream) -> std::io::Result<()> {
    let private: [u8; 32] = crate::secrets::random_bytes();
    let Some(public) = x25519_public(&private) else {
        return json(s, "500 Internal Server Error", &[], &serde_json::json!({ "error": "No key agreement available" })).await;
    };
    let nonce: [u8; 32] = crate::secrets::random_bytes();
    let id = hex(&crate::secrets::random_bytes::<16>());
    let stored = {
        let mut ch = web.challenges.lock();
        ch.retain(|_, c| c.created.elapsed() < CHALLENGE_LIFETIME);
        let room = ch.len() < MAX_CHALLENGES;
        if room {
            ch.insert(id.clone(), Challenge { private, public: public.clone(), nonce, created: Instant::now() });
        }
        room
    };
    if !stored {
        return json(s, "503 Service Unavailable", &[], &serde_json::json!({ "error": "Too many sign-ins at once, try again in a minute" })).await;
    }
    let (name, has_password) = {
        let st = server.state.lock();
        (st.settings.name.clone(), st.settings.password_hash.is_some())
    };
    let b64 = base64::engine::general_purpose::STANDARD;
    let body = serde_json::json!({
        "id": id,
        "server_key": b64.encode(&public),
        "nonce": b64.encode(nonce),
        "name": name,
        "fingerprint": server.fingerprint,
        "has_password": has_password,
        "version": APP_VERSION,
    });
    json(s, "200 OK", &[], &body).await
}

#[derive(Deserialize)]
struct LoginBody {
    id: String,
    public: String,
    proof: String,
    nickname: String,
    #[serde(default)]
    password: Option<String>,
    /// The page's origin the proof was made for (`location.origin`).
    origin: String,
    /// Channel to join: a path such as `Lobby/Games`, "" for the default channel, or
    /// absent to use the one remembered for this identity.
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    channel_password: Option<String>,
}

/// The proof: HMAC-SHA256(X25519(identity, server key), context and the page's origin).
fn expected_proof(shared: &[u8; 32], server_key: &[u8], nonce: &[u8], public: &[u8], origin: &str) -> [u8; 32] {
    voxa_proto::identity::web_login_proof(shared, server_key, nonce, public, origin)
}

#[allow(clippy::too_many_arguments)]
async fn login(server: &Server, web: &Web, s: &mut TcpStream, req: &Request, ip: IpAddr, secure: bool, proxied: bool) -> std::io::Result<()> {
    let refuse = |msg: &str| serde_json::json!({ "error": msg });
    let blocked = {
        let mut f = web.failures.lock();
        f.retain(|_, (_, at)| at.elapsed() < FAIL_WINDOW);
        f.get(&ip).map(|(n, _)| *n >= MAX_FAILURES).unwrap_or(false)
    };
    if blocked {
        return json(s, "429 Too Many Requests", &[], &refuse("Too many failed sign-ins. Wait a few minutes.")).await;
    }
    let Ok(body) = serde_json::from_slice::<LoginBody>(&req.body) else {
        return json(s, "400 Bad Request", &[], &refuse("Bad request")).await;
    };
    let fail = |web: &Web| {
        let mut f = web.failures.lock();
        let e = f.entry(ip).or_insert((0, Instant::now()));
        e.0 += 1;
        e.1 = Instant::now();
    };
    let taken = web.challenges.lock().remove(&body.id);
    let Some(ch) = taken.filter(|c| c.created.elapsed() < CHALLENGE_LIFETIME) else {
        return json(s, "400 Bad Request", &[], &refuse("The sign-in expired, try again")).await;
    };
    let b64 = base64::engine::general_purpose::STANDARD;
    let public = b64.decode(body.public.trim()).ok().filter(|p| p.len() == 32);
    let proof = b64.decode(body.proof.trim()).ok().filter(|p| p.len() == 32);
    // The proof must be for this page's origin (a look-alike site gets a useless proof).
    let origin = body.origin.trim().trim_end_matches('/').to_ascii_lowercase();
    // The request's Host header is chosen by whoever sends it, so on its own it can't
    // stop a look-alike site from replaying a proof made for itself. The address must
    // also be allowed: `web_allowed_origins`, or else the address of the first
    // administrator sign-in, remembered in the data folder (1.26.0+).
    let allowed = &server.cfg.web_allowed_origins;
    let learned = if allowed.is_empty() { learned_origin(server) } else { None };
    let pinned_ok = if !allowed.is_empty() {
        allowed.iter().any(|a| a.trim().trim_end_matches('/').eq_ignore_ascii_case(&origin))
    } else {
        learned.as_deref().map(|l| l == origin).unwrap_or(true)
    };
    if !pinned_ok {
        fail(web);
        warn!("web: sign-in from {ip} for {origin:?}, which is not an allowed address of this web page (add it to web_allowed_origins in server.toml)");
        return json(s, "403 Forbidden", &[], &refuse("This web address is not allowed for this server's web page. An administrator can add it to web_allowed_origins in server.toml.")).await;
    }
    if !req.origins(proxied).contains(&origin) {
        fail(web);
        warn!("web: sign-in from {ip} for origin {origin:?}, but this page is {:?} (a reverse proxy must pass the original Host header)", req.origins(proxied));
        return json(s, "403 Forbidden", &[], &refuse("This sign-in was made for a different web address")).await;
    }
    let ok = match (&public, &proof) {
        (Some(public), Some(proof)) => match x25519(&ch.private, public) {
            Some(shared) => ct_eq(&expected_proof(&shared, &ch.public, &ch.nonce, public, &origin), proof),
            None => false,
        },
        _ => false,
    };
    let Some(public) = public.filter(|_| ok) else {
        fail(web);
        info!("web: failed sign-in from {ip}");
        return json(s, "403 Forbidden", &[], &refuse("That identity key could not be verified")).await;
    };
    let uid = uid_from_public(&public);
    let password = body.password.filter(|p| !p.is_empty());
    let has_password = server.state.lock().settings.password_hash.is_some();
    if has_password {
        let checked = match &password {
            Some(p) => server.check_login_passwords(ip, Some(p), None, None).await,
            None => Err("This server has a password".to_string()),
        };
        if let Err(e) = checked {
            fail(web);
            return json(s, "403 Forbidden", &[], &refuse(&e)).await;
        }
    }
    let already_online = server.state.lock().sessions.values().any(|s| s.web && s.info.uid == uid);
    if already_online {
        return json(s, "409 Conflict", &[], &refuse("This identity is already connected. Disconnect the other session first.")).await;
    }
    if allowed.is_empty() && learned.is_none() && server.identity_is_enough_for_admin(&uid) {
        remember_origin(server, &origin);
    }
    // Nickname and channel: as given, else what this identity used last time.
    let mut prefs = server.store.web_prefs(&uid).ok().flatten().unwrap_or_default();
    let nickname: String = body.nickname.trim().chars().take(30).collect();
    if !nickname.is_empty() {
        prefs.nickname = nickname;
    }
    if let Some(ch) = &body.channel {
        prefs.channel = ch.trim().chars().take(400).collect();
    }
    let token = hex(&crate::secrets::random_bytes::<32>());
    {
        let mut logins = web.logins.lock();
        logins.retain(|_, l| l.created.elapsed() < LOGIN_LIFETIME);
        logins.insert(
            token.clone(),
            Login {
                uid: uid.clone(),
                origin,
                nickname: if prefs.nickname.is_empty() { "Web admin".into() } else { prefs.nickname.clone() },
                server_password: password,
                channel: prefs.channel.clone(),
                channel_password: body.channel_password.filter(|p| !p.is_empty()),
                created: Instant::now(),
                client: None,
            },
        );
    }
    info!("web: identity proved from {ip}");
    let cookie = format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
        LOGIN_LIFETIME.as_secs(),
        if secure { "; Secure" } else { "" }
    );
    json(s, "200 OK", &[("Set-Cookie", cookie)], &serde_json::json!({ "uid": uid })).await
}

async fn logout(server: &Server, web: &Web, s: &mut TcpStream, req: &Request, secure: bool) -> std::io::Result<()> {
    if let Some(l) = req.cookie(COOKIE).and_then(|t| web.logins.lock().remove(&t)) {
        if let Some((id, close)) = l.client {
            close.notify_one();
            end_session(server, id, &close, "Signed out");
        }
    }
    let cookie = format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{}", if secure { "; Secure" } else { "" });
    json(s, "200 OK", &[("Set-Cookie", cookie)], &serde_json::json!({})).await
}

/// What a sign-in joins with.
struct Joining {
    token: String,
    uid: String,
    origin: String,
    expires: Instant,
    nickname: String,
    server_password: Option<String>,
    channel: String,
    channel_password: Option<String>,
}

/// The signed-in login of a request.
fn signed_in(web: &Web, req: &Request) -> Option<Joining> {
    let token = req.cookie(COOKIE)?;
    let logins = web.logins.lock();
    let l = logins.get(&token).filter(|l| l.created.elapsed() < LOGIN_LIFETIME)?;
    Some(Joining {
        token: token.clone(),
        uid: l.uid.clone(),
        origin: l.origin.clone(),
        expires: l.created + LOGIN_LIFETIME,
        nickname: l.nickname.clone(),
        server_password: l.server_password.clone(),
        channel: l.channel.clone(),
        channel_password: l.channel_password.clone(),
    })
}

/// The ID lease stays alive through removal, including cancelled login prompts.
fn end_session(server: &Server, id: ClientId, lease: &Arc<Notify>, reason: &str) {
    if server.owns_login(id, lease) {
        server.remove_session(id, LeaveReason::Disconnected(reason.into()));
    }
}

fn remember_origin(server: &Server, origin: &str) {
    if !server.cfg.web_allowed_origins.is_empty() {
        return;
    }
    // A concurrent first sign-in must not overwrite the established origin.
    use std::io::Write;
    match std::fs::File::create_new(server.data_dir.join(ORIGIN_FILE)) {
        Ok(mut file) => {
            if let Err(e) = file.write_all(origin.as_bytes()) {
                warn!("web: could not save the web page's address: {e}");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => warn!("web: could not save the web page's address: {e}"),
    }
}

// ------------------------------------------------------------------ live session

/// The page's live connection: joins the server as this identity and streams every
/// message to the page until it is closed.
async fn events(server: &Server, web: &Web, s: &mut TcpStream, req: &Request, ip: IpAddr) -> std::io::Result<()> {
    let Some(Joining { token, uid, origin, expires, nickname, server_password: password, channel, channel_password }) = signed_in(web, req) else {
        return json(s, "401 Unauthorized", &[], &serde_json::json!({ "error": "Not signed in" })).await;
    };
    s.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\nConnection: keep-alive\r\n\r\n",
    )
    .await?;
    if server.cfg.web_allowed_origins.is_empty() && learned_origin(server).is_some_and(|p| p != origin) {
        s.write_all(event(&S2C::Refused("This web address is not allowed for this server's web page".into())).as_bytes()).await?;
        return Ok(());
    }
    let saved_channel = channel.clone();
    // "?invisible=1": join appearing offline (kept on the page like the client's status).
    let channel = if req.param("invisible").as_deref() == Some("1") {
        let (no_channel, _, path) = join::parse(&channel);
        join::build(no_channel, true, path)
    } else {
        channel
    };
    let channel = (!channel.is_empty()).then_some(channel);
    if let Err(e) = server.check_login_passwords(ip, password.as_deref(), channel.as_deref(), channel_password.as_deref()).await {
        s.write_all(event(&S2C::Refused(e)).as_bytes()).await?;
        return Ok(());
    }
    let (tx, mut rx) = mpsc::channel::<Out>(OUTBOX_SIZE);
    let close = Arc::new(Notify::new());
    let hello = C2S::Hello {
        protocol: PROTOCOL_VERSION,
        // Web pages understand every message of this server version.
        version: MIN_CLIENT_VERSION.into(),
        platform: "Web".into(),
        nickname: nickname.clone(),
        server_password: password,
        default_channel: channel,
        default_channel_password: channel_password,
    };
    // Claim this cookie's one event stream atomically. Opening another tab, or
    // proving the same identity with a different cookie, never kicks a live page.
    let joined = {
        let mut logins = web.logins.lock();
        match logins.get_mut(&token) {
            None => Err("Sign in first".to_string()),
            Some(l) if l.client.is_some() => Err("This identity is already connected. Disconnect the other session first.".to_string()),
            Some(l) => server.login(uid.clone(), ip, hello, Outbox { tx, close: close.clone() }, close.clone(), true)
                .inspect(|&id| l.client = Some((id, close.clone()))),
        }
    };
    let id = match joined {
        Ok(id) => id,
        Err(e) => {
            let _ = s.write_all(event(&S2C::Refused(e)).as_bytes()).await;
            return Ok(());
        }
    };
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    let expiry = tokio::time::sleep_until(expires.into());
    tokio::pin!(expiry);
    let mut eof = [0u8; 1];
    let reason = loop {
        tokio::select! {
            o = rx.recv() => match o {
                Some(Out::Msg(m)) => {
                    if matches!(m, S2C::Welcome { .. }) {
                        let st = server.state.lock();
                        if let Some(session) = st.sessions.get(&id) {
                            if st.server_perms(session) & perm::SERVER_EDIT != 0 {
                                remember_origin(server, &origin);
                            }
                            let mut prefs = server.store.web_prefs(&uid).ok().flatten().unwrap_or_default();
                            prefs.nickname = nickname.clone();
                            prefs.channel = saved_channel.clone();
                            let _ = server.store.save_web_prefs(&uid, &prefs);
                        }
                    }
                    if s.write_all(event(&m).as_bytes()).await.is_err() {
                        break "Closed the web page";
                    }
                }
                Some(Out::Close) | None => break "Disconnected",
            },
            _ = close.notified() => break "Disconnected",
            // An expired cookie must not keep a read-only stream (and the only
            // live web slot for this identity) open indefinitely.
            _ = &mut expiry => break "Web sign-in expired",
            // EventSource sends no further bytes. Notice a closed tab immediately
            // so a normal reload need not wait for the next keepalive.
            _ = s.read(&mut eof) => break "Closed the web page",
            _ = ping.tick() => {
                if s.write_all(b": ping\n\n").await.is_err() {
                    break "Closed the web page";
                }
            }
        }
    };
    // Whatever was queued last (e.g. why the session was kicked).
    while let Ok(Out::Msg(m)) = rx.try_recv() {
        let _ = s.write_all(event(&m).as_bytes()).await;
    }
    if let Some(l) = web.logins.lock().get_mut(&token) {
        if l.client.as_ref().map(|(_, c)| Arc::ptr_eq(c, &close)).unwrap_or(false) {
            l.client = None;
        }
    }
    end_session(server, id, &close, reason);
    Ok(())
}

/// One Server-Sent Event. Secrets meant for the voice and bulk connections are left out.
fn event(m: &S2C) -> String {
    let json = match m {
        S2C::ServerIcon(icon) => serde_json::json!({"ServerIcon": icon.as_ref().map(|b|avatar_hash(b).to_string())}).to_string(),
        S2C::Welcome { your_id, your_uid, server, channels, clients, groups, .. } => serde_json::json!({ "Welcome": {
            "your_id": your_id, "your_uid": your_uid, "server": server, "channels": channels, "clients": clients, "groups": groups,
        } })
        .to_string(),
        // The page loads pictures from /api/avatar instead.
        S2C::AvatarImage { uid, image, .. } => serde_json::json!({ "AvatarImage": { "uid": uid, "image": image } }).to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
    };
    format!("data: {json}\n\n")
}

async fn send(server: &Server, web: &Web, s: &mut TcpStream, req: &Request) -> std::io::Result<()> {
    let Some((id, _lease)) = live_session(web, req) else {
        return json(s, "409 Conflict", &[], &serde_json::json!({ "error": "Not connected" })).await;
    };
    let msg = match parse_c2s(&req.body) {
        Ok(m) => m,
        Err(e) => return json(s, "400 Bad Request", &[], &serde_json::json!({ "error": format!("Bad message: {e}") })).await,
    };
    // The page is an administration tool: no voice, capture, live media or game status.
    if matches!(
        msg,
        C2S::Hello { .. }
            | C2S::AttachBulk(_)
            | C2S::Disconnect(_)
            | C2S::StartStream(_)
            | C2S::StopStream
            | C2S::WatchStream { .. }
            | C2S::StartCamera(_)
            | C2S::StopCamera
            | C2S::OfferMedia { .. }
            | C2S::AnswerMedia { .. }
            | C2S::SetGame(_)
            | C2S::SaveEventWithInvites { .. }
            | C2S::InviteToEvent { .. }
            | C2S::DismissEventInvite { .. }
            | C2S::CreatePoll { .. }
            | C2S::InviteToPoll { .. }
            | C2S::DismissPollInvite { .. }
    ) {
        return json(s, "400 Bad Request", &[], &serde_json::json!({ "error": "Not available on the web page" })).await;
    }
    if let Err(e) = server.prepare(id, &msg).await {
        server.state.lock().send(id, S2C::Error(e));
    } else {
        server.handle(id, msg);
    }
    respond(s, "204 No Content", "text/plain", &[], b"").await
}

/// A message from the page. `UpdateSelf` is read by hand: in JSON a missing field means
/// "unchanged" and an explicit `null` means "clear" (e.g. back from away), which serde
/// cannot tell apart for `Option<Option<_>>`.
fn parse_c2s(body: &[u8]) -> Result<C2S, serde_json::Error> {
    let v: serde_json::Value = serde_json::from_slice(body)?;
    if let Some(u) = v.get("UpdateSelf").and_then(|u| u.as_object()) {
        let text = |k: &str| u.get(k).and_then(|x| x.as_str()).map(String::from);
        let clearable = |k: &str| u.get(k).map(|x| x.as_str().map(String::from));
        let flag = |k: &str| u.get(k).and_then(|x| x.as_bool());
        return Ok(C2S::UpdateSelf(SelfUpdate {
            nickname: text("nickname"),
            description: text("description"),
            away: clearable("away"),
            input_muted: flag("input_muted"),
            output_muted: flag("output_muted"),
            talk_request: clearable("talk_request"),
            commander: flag("commander"),
        }));
    }
    serde_json::from_value(v)
}

/// Channels to pick from on the sign-in page (paths like `Lobby/Games`). Only for servers
/// without a password: there anyone can connect and see them anyway.
async fn channels(server: &Server, s: &mut TcpStream) -> std::io::Result<()> {
    let list: Vec<serde_json::Value> = {
        let st = server.state.lock();
        if st.settings.password_hash.is_some() {
            Vec::new()
        } else {
            let path = |mut id: ChannelId| {
                let mut parts = Vec::new();
                while let Some(c) = st.channels.get(&id) {
                    parts.push(c.info.name.clone());
                    match c.info.parent {
                        Some(p) if parts.len() < 32 => id = p,
                        _ => break,
                    }
                }
                parts.reverse();
                parts.join("/")
            };
            let mut v: Vec<(i64, String, bool, bool)> = st
                .channels
                .values()
                // Anyone can read this list: only channels a Guest may see (1.25.0+).
                .filter(|c| !is_spacer(&c.info.name) && st.channel_visible_to(&[crate::state::GROUP_GUEST], st.groups.get(&crate::state::GROUP_GUEST).map(|g| g.perms).unwrap_or(0), c.info.id))
                .map(|c| (c.info.sort, path(c.info.id), c.info.has_password, c.info.is_default))
                .collect();
            v.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
            v.into_iter().map(|(_, p, pw, d)| serde_json::json!({ "path": p, "password": pw, "default": d })).collect()
        }
    };
    json(s, "200 OK", &[], &serde_json::json!({ "channels": list })).await
}

/// The client's themes (`style.css` has their colours).
const THEMES: [&str; 26] = [
    "dark", "light", "sakura", "layette", "crimson", "midnight", "celadon", "mustard", "slate", "obsidian", "citrus", "candyfloss", "spearmint", "lofi", "dune",
    "raincloud", "afterglow", "bloodmoon", "nightshade", "twilight", "synthwave", "pinklemonade", "aurora", "woodland",
    "vicecity", "ownpicture",
];

/// What this identity's web page remembers (theme, nickname, channel).
async fn prefs(server: &Server, web: &Web, s: &mut TcpStream, req: &Request) -> std::io::Result<()> {
    let Some(uid) = admitted_uid(server, web, req) else {
        return json(s, "401 Unauthorized", &[], &serde_json::json!({ "error": "Not signed in" })).await;
    };
    let p = server.store.web_prefs(&uid).ok().flatten().unwrap_or_default();
    json(s, "200 OK", &[], &serde_json::json!({ "theme": p.theme, "nickname": p.nickname, "channel": p.channel })).await
}

#[derive(Deserialize)]
struct PrefsBody {
    theme: Option<String>,
    nickname: Option<String>,
    channel: Option<String>,
}

async fn save_prefs(server: &Server, web: &Web, s: &mut TcpStream, req: &Request) -> std::io::Result<()> {
    let Some(uid) = admitted_uid(server, web, req) else {
        return json(s, "401 Unauthorized", &[], &serde_json::json!({ "error": "Not signed in" })).await;
    };
    let Ok(body) = serde_json::from_slice::<PrefsBody>(&req.body) else {
        return json(s, "400 Bad Request", &[], &serde_json::json!({ "error": "Bad request" })).await;
    };
    let mut p = server.store.web_prefs(&uid).ok().flatten().unwrap_or_default();
    if let Some(t) = body.theme.filter(|t| THEMES.contains(&t.as_str())) {
        p.theme = t;
    }
    if let Some(n) = body.nickname {
        p.nickname = n.trim().chars().take(30).collect();
    }
    if let Some(c) = body.channel {
        p.channel = c.trim().chars().take(400).collect();
    }
    let _ = server.store.save_web_prefs(&uid, &p);
    respond(s, "204 No Content", "text/plain", &[], b"").await
}

/// The server's statistics (traffic since it started), for administrators.
async fn stats(server: &Server, web: &Web, s: &mut TcpStream, req: &Request) -> std::io::Result<()> {
    let allowed = live_session(web, req)
        .map(|(id, _lease)| {
            let st = server.state.lock();
            st.sessions.get(&id).map(|x| st.server_perms(x) & perm::SERVER_EDIT != 0).unwrap_or(false)
        })
        .unwrap_or(false);
    if !allowed {
        return json(s, "403 Forbidden", &[], &serde_json::json!({ "error": "Only administrators can see the server statistics" })).await;
    }
    let (online, channels) = {
        let st = server.state.lock();
        (st.sessions.len(), st.channels.len())
    };
    let body = serde_json::json!({
        "traffic": voxa_proto::traffic::TRAFFIC.snapshot(),
        "online": online,
        "channels": channels,
        "started": server.started,
        "version": APP_VERSION,
    });
    json(s, "200 OK", &[], &body).await
}

/// Someone's avatar picture (signed-in pages only).
async fn avatar(server: &Server, web: &Web, s: &mut TcpStream, req: &Request) -> std::io::Result<()> {
    let uid = req.param("uid").unwrap_or_default();
    if admitted_uid(server, web, req).is_none() || uid.len() > 64 {
        return respond(s, "404 Not Found", "text/plain", &[], b"Not found").await;
    }
    match server.store.avatar(&uid).ok().flatten().filter(|a| !a.image.is_empty()) {
        Some(a) => {
            let ctype = if image_kind(&a.image) == Some("png") { "image/png" } else { "image/jpeg" };
            respond(s, "200 OK", ctype, &[("Cache-Control", "private, max-age=86400".into())], &a.image).await
        }
        None => respond(s, "404 Not Found", "text/plain", &[], b"Not found").await,
    }
}

/// A cookie can have a pending ID for /api/send before account sign-in. Only
/// Welcome gives that ID a live Session and access to the other endpoints.
fn admitted_uid(server: &Server, web: &Web, req: &Request) -> Option<String> {
    let (id, lease) = live_session(web, req)?;
    let st = server.state.lock();
    st.sessions.get(&id).filter(|s| Arc::ptr_eq(&s.close, &lease)).map(|s| s.info.uid.clone())
}
fn live_session(web: &Web, req: &Request) -> Option<(ClientId, Arc<Notify>)> {
    let token = req.cookie(COOKIE)?;
    let logins = web.logins.lock();
    logins.get(&token).filter(|l| l.created.elapsed() < LOGIN_LIFETIME)?.client.clone()
}

async fn image(server: &Server, web: &Web, s: &mut TcpStream, req: &Request, id: &str) -> std::io::Result<()> {
    let (Some((me, _lease)), Ok(image)) = (live_session(web, req), id.parse::<u64>()) else {
        return respond(s, "404 Not Found", "text/plain", &[], b"Not found").await;
    };
    match server.chat_image(me, image) {
        Ok(data) => {
            let ctype = match image_kind(&data) {
                Some("png") => "image/png",
                Some("jpg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                Some("bmp") => "image/bmp",
                _ => return respond(s, "415 Unsupported Media Type", "text/plain", &[], b"Not an image").await,
            };
            respond(s, "200 OK", ctype, &[("Cache-Control", "private, max-age=3600".into())], &data).await
        }
        Err(e) => respond(s, "403 Forbidden", "text/plain; charset=utf-8", &[], e.as_bytes()).await,
    }
}

// ------------------------------------------------------------------ HTTP

async fn web_files(server: &Arc<Server>, web: &Web, req: &Request, s: &mut TcpStream) -> std::io::Result<()> {
    let Some((me, _lease)) = live_session(web, req) else { return respond(s, "403 Forbidden", "text/plain", &[], b"Sign in first").await };
    let channel = req.param("channel").and_then(|p| p.parse().ok()).unwrap_or(0);
    let path = req.param("path").unwrap_or_default();
    let fail = |e: String| std::io::Error::other(e);
    if req.path == "/api/files/upload" && req.method == "POST" {
        let result = async {
            let size = req.header("content-length").and_then(|n| n.parse::<u64>().ok()).ok_or("File length required")?;
            let mut u = crate::net::begin_upload(server, me, channel, &path, size, false).await?;
            u.chunk(server, me, &req.body).await?;
            let mut left = size - req.body.len() as u64;
            let mut buf = [0u8; 16 * 1024];
            while left > 0 {
                let count = left.min(buf.len() as u64) as usize;
                let n =
                    timeout(Duration::from_secs(30), s.read(&mut buf[..count])).await.map_err(|_| "Upload timed out")?.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("Upload incomplete".into());
                }
                u.chunk(server, me, &buf[..n]).await?;
                left -= n as u64;
            }
            u.finish(server, me).await
        }
        .await;
        return match result {
            Ok(()) => respond(s, "204 No Content", "text/plain", &[], b"").await,
            Err(e) => respond(s, "400 Bad Request", "text/plain", &[], e.as_bytes()).await,
        };
    }
    let download = req.path == "/api/files/download";
    if req.method != "GET" || (!download && req.path != "/api/files") {
        return respond(s, "404 Not Found", "text/plain", &[], b"Not found").await;
    }
    if let Err(e) = server.file_perm(me, channel, if download { perm::FILE_DOWNLOAD } else { perm::FILE_BROWSE }) {
        return respond(s, "403 Forbidden", "text/plain", &[], e.as_bytes()).await;
    }
    if !download {
        return match crate::files::list(&server.data_dir, channel, &path) {
            Ok(list) => json(s, "200 OK", &[], &serde_json::json!(list)).await,
            Err(e) => respond(s, "400 Bad Request", "text/plain", &[], e.as_bytes()).await,
        };
    }
    let _slot = match server.transfer_slot(me, false) {
        Ok(slot) => slot,
        Err(e) => return respond(s, "429 Too Many Requests", "text/plain", &[], e.as_bytes()).await,
    };
    let file = match crate::files::resolve(&server.data_dir, channel, &path) {
        Ok(p) => p,
        Err(e) => return respond(s, "400 Bad Request", "text/plain", &[], e.as_bytes()).await,
    };
    let mut f = match tokio::fs::File::open(file).await {
        Ok(f) => f,
        Err(_) => return respond(s, "404 Not Found", "text/plain", &[], b"File not found").await,
    };
    let local = server.state.lock().sessions.get(&me).map(|x| x.download_rate.clone()).ok_or_else(|| fail("Disconnected".into()))?;
    let mut left = f.metadata().await?.len();
    let name: String = path
        .rsplit('/')
        .next()
        .unwrap_or("file")
        .bytes()
        .map(|c| if c.is_ascii_alphanumeric() { (c as char).to_string() } else { format!("%{c:02X}") })
        .collect();
    let header=format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename*=UTF-8''{name}\r\nContent-Length: {left}\r\nCache-Control: no-store\r\nConnection: close\r\n{SECURITY_HEADERS}\r\n");
    s.write_all(header.as_bytes()).await?;
    let mut buf = vec![0; FILE_CHUNK];
    while left > 0 {
        let count = server.download_rate.chunk().min(local.chunk()).min(left.min(FILE_CHUNK as u64) as usize);
        let n = f.read(&mut buf[..count]).await?;
        if n == 0 {
            break;
        }
        tokio::join!(server.download_rate.pace(n), local.pace(n));
        server.file_perm(me, channel, perm::FILE_DOWNLOAD).map_err(fail)?;
        timeout(Duration::from_secs(30), s.write_all(&buf[..n])).await??;
        left -= n as u64;
    }
    Ok(())
}

async fn read_request(s: &mut TcpStream, web: &Web) -> Option<Request> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_string(), query.to_string());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    if headers.iter().any(|(k, _)| k == "transfer-encoding") {
        return None;
    }
    let len: usize = headers.iter().find(|(k, _)| k == "content-length").map(|(_, v)| v.parse().ok()).unwrap_or(Some(0))?;
    let req = Request { method, path, query, headers, body: Vec::new() };
    // File uploads are streamed into the same quota-reserved temp files as TCP
    // uploads. Never buffer an entire file as an HTTP request body.
    if req.path == "/api/files/upload" && req.method == "POST" && req.sent_by_page() && live_session(web, &req).is_some() {
        let mut body = buf.split_off(head_end + 4);
        body.truncate(len);
        return Some(Request { body, ..req });
    }
    if len > MAX_BODY {
        return None;
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Some(Request { body, ..req })
}

/// Where the web page's address is remembered when `web_allowed_origins` is empty.
/// Delete the file to let the next administrator sign-in set it again.
const ORIGIN_FILE: &str = "web_origin.txt";

fn learned_origin(server: &Server) -> Option<String> {
    let s = std::fs::read_to_string(server.data_dir.join(ORIGIN_FILE)).ok()?;
    let s = s.trim().trim_end_matches('/').to_ascii_lowercase();
    (!s.is_empty()).then_some(s)
}

/// The visitor's address. Behind a reverse proxy on this PC or the local network the
/// proxy's `X-Real-IP` / `X-Forwarded-For` is used (bans and logs need the real address).
fn client_ip(peer: SocketAddr, req: &Request) -> IpAddr {
    let p = peer.ip();
    if !from_local_proxy(peer) {
        return p;
    }
    let forwarded = req.header("x-real-ip").or_else(|| req.header("x-forwarded-for").and_then(|v| v.split(',').next()));
    forwarded.and_then(|v| v.trim().parse().ok()).unwrap_or(p)
}

/// Connections from this PC or the local network may be a reverse proxy, whose
/// forwarded headers (visitor address, scheme, host) are then believed.
fn from_local_proxy(peer: SocketAddr) -> bool {
    match peer.ip() {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00 || a.to_ipv4_mapped().map(|v| v.is_private() || v.is_loopback()).unwrap_or(false),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                Err(_) => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            x => out.push(x),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const SECURITY_HEADERS: &str = "X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
Content-Security-Policy: default-src 'self'; img-src 'self' data: blob:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n";

async fn respond(s: &mut TcpStream, status: &str, ctype: &str, extra: &[(&str, String)], body: &[u8]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n{SECURITY_HEADERS}", body.len());
    if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
        head.push_str("Cache-Control: no-store\r\n");
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).await?;
    s.write_all(body).await?;
    s.flush().await
}

async fn static_file(s: &mut TcpStream, ctype: &str, body: &str) -> std::io::Result<()> {
    // Revalidated every time so an updated server never serves an old page.
    respond(s, "200 OK", ctype, &[("Cache-Control", "no-cache".into())], body.as_bytes()).await
}

async fn json(s: &mut TcpStream, status: &str, extra: &[(&str, String)], v: &serde_json::Value) -> std::io::Result<()> {
    respond(s, status, "application/json", extra, v.to_string().as_bytes()).await
}

// ------------------------------------------------------------------ crypto

fn x25519_public(private: &[u8; 32]) -> Option<Vec<u8>> {
    voxa_proto::identity::public_key(private)
}

fn x25519(private: &[u8; 32], public: &[u8]) -> Option<[u8; 32]> {
    voxa_proto::identity::agree(private, public)
}

#[cfg(test)]
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    voxa_proto::identity::hmac_sha256(key, parts)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Starts the web admin page if it is enabled in server.toml.
pub async fn start(server: Arc<Server>) {
    let cfg = &server.cfg;
    if !cfg.web_enabled || cfg.web_port == 0 {
        info!("web admin page is off (web_enabled = false in server.toml)");
        return;
    }
    let bind = format!("{}:{}", cfg.web_bind, cfg.web_port);
    match TcpListener::bind(&bind).await {
        Ok(l) => {
            info!("web admin page on http://{bind}/ (put an HTTPS reverse proxy in front of it for access over the internet)");
            run(server, l).await;
        }
        Err(e) => warn!("web admin page could not listen on {bind}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HMAC-SHA256 test vector (RFC 4231, case 2).
    #[test]
    fn hmac_matches_rfc4231() {
        let mac = hmac_sha256(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(hex(&mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    /// Both sides of the sign-in agree, and a wrong identity gives a different proof.
    #[test]
    fn key_agreement_and_proof() {
        let server: [u8; 32] = crate::secrets::random_bytes();
        let server_pub = x25519_public(&server).unwrap();
        let id = voxa_proto::identity::KeyPair::generate();
        let id_priv: [u8; 32] = id.private.clone().try_into().unwrap();
        let a = x25519(&server, &id.public).unwrap();
        let b = x25519(&id_priv, &server_pub).unwrap();
        assert_eq!(a, b);
        let nonce = [7u8; 32];
        let other = voxa_proto::identity::KeyPair::generate();
        let other_priv: [u8; 32] = other.private.clone().try_into().unwrap();
        let wrong = x25519(&other_priv, &server_pub).unwrap();
        let origin = "https://admin.example.com";
        assert_ne!(expected_proof(&a, &server_pub, &nonce, &id.public, origin), expected_proof(&wrong, &server_pub, &nonce, &id.public, origin));
        // The same key on another origin gives another proof.
        assert_ne!(expected_proof(&a, &server_pub, &nonce, &id.public, origin), expected_proof(&a, &server_pub, &nonce, &id.public, "https://evil.example"));
        // A low-order public key is refused.
        assert!(x25519(&server, &[0u8; 32]).is_none());
    }

    #[test]
    fn query_decoding_and_origins() {
        assert_eq!(percent_decode("a%2Bb%3D%3D+c"), "a+b== c");
        assert_eq!(percent_decode("bad%zz%"), "bad%zz%");
        assert_eq!(percent_decode("%"), "%");
        let req = |h: &[(&str, &str)]| Request {
            method: "POST".into(),
            path: "/".into(),
            query: String::new(),
            headers: h.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Vec::new(),
        };
        let direct = req(&[("host", "192.168.1.35:9980"), ("x-forwarded-proto", "https"), ("x-forwarded-host", "evil.example")]);
        // Directly (not from a local proxy) forwarded headers are ignored.
        assert_eq!(direct.origins(false), vec!["http://192.168.1.35:9980"]);
        let proxied = req(&[("host", "Voxa.Example.org"), ("x-forwarded-proto", "https")]);
        assert_eq!(proxied.origins(true), vec!["https://voxa.example.org"]);
    }

    /// RFC 7748 section 6.1 test vector (the JavaScript side is checked against the same).
    #[test]
    fn x25519_rfc7748() {
        let unhex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let alice: [u8; 32] = unhex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").try_into().unwrap();
        let bob_pub = unhex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        assert_eq!(hex(&x25519_public(&alice).unwrap()), "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        assert_eq!(hex(&x25519(&alice, &bob_pub).unwrap()), "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    }
}
