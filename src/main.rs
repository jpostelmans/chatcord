use argon2::{
    password_hash::{rand_core::{OsRng, RngCore}, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::{
    body::Bytes,
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;

const MAX_FILE: usize = 25 << 20;
const SESSION_SECS: i64 = 30 * 24 * 3600;

fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 }

// state lives in memory and is written through to sqlite on every change (voice presence is not saved)
struct Inner {
    db: Connection,
    log: Vec<Value>,
    channels: Vec<Value>,
    events: Vec<Value>,
    voice: HashMap<String, Vec<String>>,
    vsince: HashMap<String, i64>, // channel -> when it went from empty to occupied (stale entries are overwritten on the next first join)
    flags: HashMap<String, (bool, bool)>, // user -> (muted, deafened), only while in a voice channel
    online: HashMap<String, usize>,       // user -> open connections
    status: HashMap<String, bool>,        // user -> true = invisible, false = away (online users are simply absent)
    next: u64,
}

impl Inner {
    fn exec(&self, sql: &str, p: impl rusqlite::Params) {
        if let Err(e) = self.db.execute(sql, p) { eprintln!("db error: {e}"); }
    }
    fn save_meta(&self) {
        for (k, v) in [("channels", json!(self.channels)), ("events", json!(self.events)), ("next", json!(self.next))] {
            self.exec("REPLACE INTO meta VALUES (?1, ?2)", (k, v.to_string()));
        }
    }
    fn save_msg(&self, i: usize) {
        self.exec("REPLACE INTO msgs VALUES (?1, ?2)", (i as i64, self.log[i].to_string()));
    }
    // ---- servers: each has an owner and members (table smem); a channel belongs to one (its "sid"). Nobody is in any server until they create one or join with its invite code.
    fn sid_of(&self, ch: &str) -> Option<i64> { self.channels.iter().find(|c| c["id"].as_str() == Some(ch))?["sid"].as_i64() }
    fn smembers(&self, sid: i64) -> Vec<String> {
        let Ok(mut q) = self.db.prepare("SELECT name FROM smem WHERE sid=?1 ORDER BY rowid") else { return vec![] };
        q.query_map([sid], |r| r.get::<_, String>(0)).map(|r| r.filter_map(|x| x.ok()).collect()).unwrap_or_default()
    }
    fn in_srv(&self, sid: i64, u: &str) -> bool { self.db.query_row("SELECT 1 FROM smem WHERE sid=?1 AND name=?2", rusqlite::params![sid, u], |_| Ok(())).is_ok() }
    fn srv_owner(&self, sid: i64) -> Option<String> { self.db.query_row("SELECT owner FROM servers WHERE id=?1", [sid], |r| r.get(0)).ok() }
    fn my_srvs(&self, u: &str) -> Vec<i64> {
        let Ok(mut q) = self.db.prepare("SELECT sid FROM smem WHERE name=?1 ORDER BY rowid") else { return vec![] };
        q.query_map([u], |r| r.get::<_, i64>(0)).map(|r| r.filter_map(|x| x.ok()).collect()).unwrap_or_default()
    }
    // the lowercase members of the server a channel belongs to, if `user` is one of them
    fn chan_to(&self, ch: &str, user: &str) -> Option<Vec<String>> {
        let sid = self.sid_of(ch)?;
        self.in_srv(sid, user).then(|| self.smembers(sid).iter().map(|u| u.to_lowercase()).collect())
    }
    fn chan_owner(&self, ch: &str, user: &str) -> bool { self.sid_of(ch).and_then(|sid| self.srv_owner(sid)).is_some_and(|o| o.eq_ignore_ascii_case(user)) }
    // everyone `u` may know exists: themselves, their servers' members, friends, pending requests, group co-members (lowercase)
    fn known(&self, u: &str) -> std::collections::HashSet<String> {
        let mut k: std::collections::HashSet<String> = [u.to_lowercase()].into();
        for sid in self.my_srvs(u) { k.extend(self.smembers(sid).iter().map(|x| x.to_lowercase())); }
        for sql in ["SELECT CASE WHEN a=?1 THEN b ELSE a END FROM friends WHERE a=?1 OR b=?1", "SELECT from_u FROM freq WHERE to_u=?1", "SELECT to_u FROM freq WHERE from_u=?1",
                    "SELECT name FROM gm WHERE gid IN (SELECT gid FROM gm WHERE name=?1)"] { k.extend(self.names(sql, u).iter().map(|x| x.to_lowercase())); }
        k
    }
    fn users(&self) -> Vec<String> {
        let mut q = self.db.prepare("SELECT name FROM users ORDER BY name COLLATE NOCASE").unwrap();
        q.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).collect()
    }
    fn user_exists(&self, lower: &str) -> bool {
        self.db.query_row("SELECT 1 FROM users WHERE name=?1", [lower], |_| Ok(())).is_ok()
    }
    // the stored spelling of a username, if it exists
    fn canon(&self, n: &str) -> Option<String> {
        self.db.query_row("SELECT name FROM users WHERE name=?1", [n], |r| r.get(0)).ok()
    }
    fn are_friends(&self, a: &str, b: &str) -> bool {
        self.db.query_row("SELECT 1 FROM friends WHERE (a=?1 AND b=?2) OR (a=?2 AND b=?1)", [a, b], |_| Ok(())).is_ok()
    }
    fn blocked(&self, a: &str, b: &str) -> bool { // either direction
        self.db.query_row("SELECT 1 FROM blocks WHERE (by_u=?1 AND who=?2) OR (by_u=?2 AND who=?1)", [a, b], |_| Ok(())).is_ok()
    }
    fn has_block(&self, by: &str, who: &str) -> bool {
        self.db.query_row("SELECT 1 FROM blocks WHERE by_u=?1 AND who=?2", [by, who], |_| Ok(())).is_ok()
    }
    // group DMs: channel "g:<id>", members live in `gm`
    fn gmembers(&self, g: i64) -> Vec<String> {
        let mut q = self.db.prepare("SELECT name FROM gm WHERE gid=?1 ORDER BY rowid").unwrap();
        q.query_map([g], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).collect()
    }
    fn in_group(&self, g: i64, u: &str) -> bool {
        self.db.query_row("SELECT 1 FROM gm WHERE gid=?1 AND name=?2", rusqlite::params![g, u], |_| Ok(())).is_ok()
    }
    fn glow(&self, g: i64) -> Vec<String> { self.gmembers(g).iter().map(|u| u.to_lowercase()).collect() }
    fn groups_json(&self, u: &str) -> String {
        let mut q = self.db.prepare("SELECT g.id, g.name FROM gdm g JOIN gm ON gm.gid=g.id WHERE gm.name=?1 ORDER BY g.id").unwrap();
        let gs: Vec<Value> = q.query_map([u], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap()
            .filter_map(|r| r.ok()).map(|(id, name)| json!({"id": id, "name": name, "members": self.gmembers(id)})).collect();
        json!({"type": "groups", "groups": gs}).to_string()
    }
    // who may be in a private call: a group's members, or the two friends of a 1:1 DM
    fn call_members(&self, key: &str) -> Option<Vec<String>> {
        if let Some(g) = gid(key) { let m = self.gmembers(g); return if m.is_empty() { None } else { Some(m) }; }
        let (a, b) = dm_parts(key)?;
        if a >= b { return None; }
        let (a, b) = (self.canon(&a)?, self.canon(&b)?);
        if self.are_friends(&a, &b) { Some(vec![a, b]) } else { None }
    }
    fn calls_json(&self, u: &str) -> Vec<String> {
        self.voice.iter().filter(|(k, _)| is_call(k) && self.call_members(k).is_some_and(|m| m.iter().any(|x| x.eq_ignore_ascii_case(u))))
            .map(|(k, l)| json!({"type": "cvoice", "key": k, "users": l}).to_string()).collect()
    }
    fn has_req(&self, from: &str, to: &str) -> bool {
        self.db.query_row("SELECT 1 FROM freq WHERE from_u=?1 AND to_u=?2", [from, to], |_| Ok(())).is_ok()
    }
    fn befriend(&self, x: &str, y: &str) {
        self.exec("DELETE FROM freq WHERE (from_u=?1 AND to_u=?2) OR (from_u=?2 AND to_u=?1)", [x, y]);
        let (a, b) = if x.to_lowercase() < y.to_lowercase() { (x, y) } else { (y, x) };
        self.exec("INSERT OR IGNORE INTO friends VALUES (?1, ?2)", [a, b]);
    }
    fn names(&self, sql: &str, u: &str) -> Vec<String> {
        let mut q = self.db.prepare(sql).unwrap();
        q.query_map([u], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).collect()
    }
    // one user's private view: friends, requests they received, requests they sent
    fn friends_json(&self, u: &str) -> String {
        json!({"type": "friends",
               "friends": self.names("SELECT CASE WHEN a=?1 THEN b ELSE a END FROM friends WHERE a=?1 OR b=?1 ORDER BY 1 COLLATE NOCASE", u),
               "incoming": self.names("SELECT from_u FROM freq WHERE to_u=?1", u),
               "outgoing": self.names("SELECT to_u FROM freq WHERE from_u=?1", u),
               "blocked": self.names("SELECT who FROM blocks WHERE by_u=?1 ORDER BY 1 COLLATE NOCASE", u)}).to_string()
    }
    fn user_of(&self, token: &str) -> Option<String> {
        self.db.query_row("SELECT name FROM sessions WHERE token=?1 AND created>?2", (token, now() - SESSION_SECS), |r| r.get(0)).ok()
    }
    fn purge_sessions(&self) {
        self.exec("DELETE FROM sessions WHERE created<=?1", [now() - SESSION_SECS]);
    }
    fn avatars(&self) -> serde_json::Map<String, Value> { self.name_map("SELECT lower(name), fid FROM avatars") } // lowercase name -> file id of their profile picture
    fn name_map(&self, sql: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        if let Ok(mut q) = self.db.prepare(sql) {
            for r in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).into_iter().flatten().flatten() { m.insert(r.0, r.1.into()); }
        }
        m
    }
    // one user's view: only their servers' channels / events / voice, and only the people they may know about
    fn state_for(&self, u: &str) -> String {
        let sids = self.my_srvs(u);
        let servers: Vec<Value> = sids.iter().filter_map(|&id| self.db.query_row("SELECT name, owner, code, icon, banner, descr, created FROM servers WHERE id=?1", [id],
            |r| Ok(json!({"id": id, "name": r.get::<_, String>(0)?, "owner": r.get::<_, String>(1)?, "code": r.get::<_, String>(2)?, "icon": r.get::<_, String>(3)?, "banner": r.get::<_, i64>(4)?, "desc": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)?, "members": self.smembers(id)}))).ok()).collect();
        let mine = |v: &Value| v["sid"].as_i64().is_some_and(|s| sids.contains(&s));
        let channels: Vec<&Value> = self.channels.iter().filter(|c| mine(c)).collect();
        let events: Vec<&Value> = self.events.iter().filter(|e| mine(e)).collect();
        let known = self.known(u);
        let kn = |n: &str| known.contains(&n.to_lowercase());
        let mut online: Vec<&String> = self.online.keys().filter(|n| self.status.get(*n) != Some(&true) && kn(n)).collect();
        online.sort();
        let away: Vec<&String> = online.iter().copied().filter(|n| self.status.get(*n) == Some(&false)).collect();
        let voice: HashMap<&String, &Vec<String>> = self.voice.iter().filter(|(k, _)| !is_call(k) && channels.iter().any(|c| c["id"].as_str() == Some(k.as_str()))).collect();
        let flags: serde_json::Map<String, Value> = self.flags.iter().filter(|(n, _)| kn(n)).map(|(n, (m, d))| (n.clone(), json!({"m": m, "d": d}))).collect();
        let avatars: serde_json::Map<String, Value> = self.avatars().into_iter().filter(|(n, _)| known.contains(n)).collect();
        let colors: serde_json::Map<String, Value> = self.name_map("SELECT lower(name), c FROM ncolors").into_iter().filter(|(n, _)| known.contains(n)).collect();
        let vago: HashMap<&String, i64> = voice.keys().filter_map(|k| self.vsince.get(*k).map(|t| (*k, (now() - t).max(0)))).collect(); // seconds, so client clock skew doesn't matter
        json!({"type": "state", "servers": servers, "channels": channels, "events": events, "voice": voice, "vago": vago, "flags": flags,
               "users": self.users().into_iter().filter(|n| kn(n)).collect::<Vec<_>>(), "online": online, "away": away, "avatars": avatars, "colors": colors,
               "gifkey": std::env::var("CHATCORD_GIPHY_KEY").ok().filter(|k| !k.trim().is_empty())}).to_string()
    }
}
// everyone online gets their own view (the views differ per person, so there is no single state to broadcast)
fn push_state(a: &App, s: &Inner) { for u in s.online.keys() { let _ = a.tx.send(Out::only(vec![u.to_lowercase()], s.state_for(u))); } }

// what goes through the broadcast channel: `to` = lowercase usernames allowed to receive it, None = everyone
#[derive(Clone)]
struct Out { to: Option<Vec<String>>, body: String }
impl Out {
    fn all(body: String) -> Out { Out { to: None, body } }
    fn only(to: Vec<String>, body: String) -> Out { Out { to: Some(to), body } }
}

// ponytail: in-memory attempt counters keyed by string, reset on restart; behind a reverse proxy every client shares the proxy's IP
#[derive(Default)]
struct Limiter(Mutex<HashMap<String, Vec<Instant>>>);
impl Limiter {
    // Err(seconds until allowed) when `k` already has `max` hits inside `win`
    fn check(&self, k: &str, max: usize, win: Duration) -> Result<(), u64> {
        let mut m = self.0.lock().unwrap();
        let t = Instant::now();
        let v = m.entry(k.to_string()).or_default();
        v.retain(|h| t.duration_since(*h) < win);
        if v.len() >= max { return Err((win - t.duration_since(v[0])).as_secs() + 1); }
        if v.is_empty() { m.remove(k); }
        Ok(())
    }
    fn hit(&self, k: &str) { self.0.lock().unwrap().entry(k.to_string()).or_default().push(Instant::now()); }
    fn clear(&self, k: &str) { self.0.lock().unwrap().remove(k); }
}

#[derive(Clone)]
struct App { tx: broadcast::Sender<Out>, s: Arc<Mutex<Inner>>, lim: Arc<Limiter> }

#[derive(Deserialize)]
struct In { channel: String, text: String, reply: Option<Reply>, #[serde(default)] files: Vec<String> }
#[derive(Deserialize)]
struct Reply { user: String, text: String, #[serde(default)] id: Option<u64> }
#[derive(Deserialize)]
struct Cred { username: String, password: String, #[serde(default)] invite: String }

#[tokio::main]
async fn main() {
    let db = Connection::open(std::env::var("CHATCORD_DB").unwrap_or("chatcord.db".into())).expect("open db");
    db.execute_batch("CREATE TABLE IF NOT EXISTS msgs(id INTEGER PRIMARY KEY, json TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS users(name TEXT PRIMARY KEY COLLATE NOCASE, hash TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS sessions(token TEXT PRIMARY KEY, name TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS friends(a TEXT COLLATE NOCASE, b TEXT COLLATE NOCASE, PRIMARY KEY(a, b));
                      CREATE TABLE IF NOT EXISTS blocks(by_u TEXT COLLATE NOCASE, who TEXT COLLATE NOCASE, PRIMARY KEY(by_u, who));
                      CREATE TABLE IF NOT EXISTS gdm(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL DEFAULT '');
                      CREATE TABLE IF NOT EXISTS gm(gid INTEGER, name TEXT COLLATE NOCASE, PRIMARY KEY(gid, name));
                      CREATE TABLE IF NOT EXISTS files(id TEXT PRIMARY KEY, name TEXT NOT NULL, mime TEXT NOT NULL, owner TEXT NOT NULL, ts INTEGER NOT NULL, used INTEGER NOT NULL DEFAULT 0, data BLOB NOT NULL);
                      CREATE TABLE IF NOT EXISTS keys(name TEXT PRIMARY KEY COLLATE NOCASE, jwk TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS prefs(name TEXT PRIMARY KEY COLLATE NOCASE, v TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS avatars(name TEXT PRIMARY KEY COLLATE NOCASE, fid TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS ncolors(name TEXT PRIMARY KEY COLLATE NOCASE, c TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS ckshare(channel TEXT, to_u TEXT COLLATE NOCASE, from_u TEXT, blob TEXT, PRIMARY KEY(channel, to_u));
                      CREATE TABLE IF NOT EXISTS freq(from_u TEXT COLLATE NOCASE, to_u TEXT COLLATE NOCASE, PRIMARY KEY(from_u, to_u));
                      CREATE TABLE IF NOT EXISTS servers(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, owner TEXT NOT NULL COLLATE NOCASE, code TEXT NOT NULL);
                      CREATE TABLE IF NOT EXISTS smem(sid INTEGER, name TEXT COLLATE NOCASE, PRIMARY KEY(sid, name));").expect("init db");
    // sessions made before expiry existed get a fresh 30 days
    let _ = db.execute("ALTER TABLE servers ADD COLUMN icon TEXT NOT NULL DEFAULT ''", []);
    for c in ["banner INTEGER NOT NULL DEFAULT 0", "descr TEXT NOT NULL DEFAULT ''", "created INTEGER NOT NULL DEFAULT 0"] { let _ = db.execute(&format!("ALTER TABLE servers ADD COLUMN {c}"), []); }
    let _ = db.execute("ALTER TABLE sessions ADD COLUMN created INTEGER NOT NULL DEFAULT 0", []);
    let _ = db.execute("UPDATE sessions SET created=?1 WHERE created=0", [now()]);
    let meta = |k: &str| -> Option<Value> {
        let v: String = db.query_row("SELECT v FROM meta WHERE k=?1", [k], |r| r.get(0)).ok()?;
        serde_json::from_str(&v).ok()
    };
    let mut channels = meta("channels").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let mut events = meta("events").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    // an install from before servers existed: its channels become server 1 "Chatcord", owned by jordyk (or the first account), with every current account as a member
    if db.query_row("SELECT 1 FROM servers", [], |_| Ok(())).is_err() && !channels.is_empty() {
        let owner: Option<String> = db.query_row("SELECT name FROM users WHERE name='jordyk'", [], |r| r.get(0)).or_else(|_| db.query_row("SELECT name FROM users ORDER BY rowid LIMIT 1", [], |r| r.get(0))).ok();
        if let Some(o) = owner {
            let _ = db.execute("INSERT INTO servers(id, name, owner, code) VALUES(1, 'Chatcord', ?1, ?2)", (&o, rand_hex(6)));
            let _ = db.execute("INSERT OR IGNORE INTO smem SELECT 1, name FROM users", []);
            for c in channels.iter_mut().chain(events.iter_mut()) { c["sid"] = 1.into(); }
        }
    }
    let next = meta("next").and_then(|v| v.as_u64()).unwrap_or(0);
    let log: Vec<Value> = db.prepare("SELECT json FROM msgs ORDER BY id").unwrap()
        .query_map([], |r| r.get::<_, String>(0)).unwrap()
        .filter_map(|r| r.ok()).filter_map(|j| serde_json::from_str(&j).ok()).collect();
    let inner = Inner { db, log, channels, events, voice: HashMap::new(), vsince: HashMap::new(), flags: HashMap::new(), online: HashMap::new(), status: HashMap::new(), next };
    inner.save_meta();
    inner.purge_sessions();
    inner.exec("DELETE FROM files WHERE used=0 AND ts<?1", [now() - 86400]); // uploaded but never sent
    let app = App { tx: broadcast::channel(256).0, s: Arc::new(Mutex::new(inner)), lim: Arc::new(Limiter::default()) };
    let router = Router::new()
        .route("/", get(page))
        .route("/api/info", get(|| async { Json(json!({"invite": invite_code().is_some()})) }))
        .route("/api/register", post(register))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/delete_account", post(delete_account))
        .route("/api/upload", post(upload).layer(DefaultBodyLimit::max(MAX_FILE + 4096)))
        .route("/files/:id/:name", get(file))
        .route("/ws", get(|u: WebSocketUpgrade, State(a): State<App>, h: HeaderMap| async move {
            // ponytail: no Origin check; the SameSite=Strict cookie is what stops other sites from opening this socket as you
            let who = cookie_tok(&h).and_then(|t| a.s.lock().unwrap().user_of(&t));
            u.on_upgrade(move |s| conn(s, a, who)).into_response()
        }))
        .with_state(app.clone())
        .layer(middleware::from_fn(sec_headers));
    // daily database backups (kept: the newest 14)
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        loop {
            let a2 = app.clone();
            let _ = tokio::task::spawn_blocking(move || backup(&a2)).await;
            tokio::time::sleep(Duration::from_secs(6 * 3600)).await; // checks 4x a day, only writes when today's file is missing
        }
    });
    // HTTPS next to plain HTTP: browsers only allow mic / screen sharing on localhost or https, so other devices need :3443
    let https = router.clone().layer(middleware::from_fn(|mut r: Request, n: Next| async move { r.headers_mut().insert("x-forwarded-proto", HeaderValue::from_static("https")); n.run(r).await }));
    #[allow(deprecated)] // the replacement pulls in aws-lc (needs cmake on Windows)
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tls = tls_config().await;
    let port: u16 = std::env::var("CHATCORD_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(3000); // the tests run on another port so they can never touch a real server
    tokio::spawn(async move {
        axum_server::bind_rustls(SocketAddr::from(([0, 0, 0, 0], port + 443)), tls)
            .serve(https.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    let l = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await.expect("port in use: is chatcord already running?");
    println!("http://localhost:{port}   https://localhost:{}", port + 443);
    axum::serve(l, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
}

// CHATCORD_CERT + CHATCORD_KEY point at your own PEM files (a real cert = no browser warning). Otherwise a self-signed cert
// is made (cert.pem / key.pem next to the db) for localhost, this PC's LAN ip and anything in CHATCORD_HOST (comma list: ip or domain).
async fn tls_config() -> axum_server::tls_rustls::RustlsConfig {
    use axum_server::tls_rustls::RustlsConfig;
    if let (Ok(c), Ok(k)) = (std::env::var("CHATCORD_CERT"), std::env::var("CHATCORD_KEY")) {
        return RustlsConfig::from_pem_file(c, k).await.expect("CHATCORD_CERT / CHATCORD_KEY not readable");
    }
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    if let Ok(u) = std::net::UdpSocket::bind("0.0.0.0:0") { // connecting a UDP socket sends nothing, it just picks the LAN interface
        if u.connect("8.8.8.8:80").is_ok() { if let Ok(a) = u.local_addr() { names.push(a.ip().to_string()); } }
    }
    names.extend(std::env::var("CHATCORD_HOST").unwrap_or_default().split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()));
    let want = names.join(",");
    if std::fs::read_to_string("cert.names").ok().as_deref() != Some(want.as_str()) || !std::path::Path::new("cert.pem").exists() {
        let c = rcgen::generate_simple_self_signed(names).expect("cert");
        std::fs::write("cert.pem", c.serialize_pem().unwrap()).unwrap();
        std::fs::write("key.pem", c.serialize_private_key_pem()).unwrap();
        std::fs::write("cert.names", &want).unwrap();
    }
    RustlsConfig::from_pem_file("cert.pem", "key.pem").await.expect("cert.pem / key.pem")
}

fn pubkey_norm(j: &Value) -> Option<String> { // only a well-formed P-256 public JWK is stored
    let ok = |k: &str| j[k].as_str().filter(|s| (40..=48).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    if j["kty"] != "EC" || j["crv"] != "P-256" { return None; }
    Some(json!({"crv": "P-256", "kty": "EC", "x": ok("x")?, "y": ok("y")?}).to_string())
}

// ---- accounts
// CHATCORD_INVITE=<code> makes sign-up require that code (unset = open registration)
fn invite_code() -> Option<String> { std::env::var("CHATCORD_INVITE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) }
fn same(a: &[u8], b: &[u8]) -> bool { // no early exit, so timing doesn't leak how much of the code matched
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}
type Res = Response;
fn err(c: StatusCode, m: &str) -> Res { (c, Json(json!({"error": m}))).into_response() }
// the session lives in an HttpOnly cookie, so page scripts can never read it
fn cookie_tok(h: &HeaderMap) -> Option<String> {
    h.get(header::COOKIE)?.to_str().ok()?.split(';').find_map(|p| p.trim().strip_prefix("cc_session=").map(String::from))
}
fn set_cookie(h: &HeaderMap, tok: &str, max: i64) -> String { // Secure only when the request came in over https (Cloudflare / our own :3443), so plain-http local use still works
    let secure = h.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) == Some("https");
    format!("cc_session={tok}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max}{}", if secure { "; Secure" } else { "" })
}
// the real visitor behind the Cloudflare tunnel: only believed when the connection itself comes from this machine or the LAN (the tunnel), never from the open internet
fn client_ip(addr: &SocketAddr, h: &HeaderMap) -> String {
    let ip = addr.ip();
    let local = match ip { IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(), IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 };
    if local { if let Some(c) = h.get("cf-connecting-ip").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<IpAddr>().ok()) { return c.to_string(); } }
    ip.to_string()
}
async fn sec_headers(req: Request, next: Next) -> Response {
    let mut r = next.run(req).await;
    for (k, v) in [("x-content-type-options", "nosniff"), ("referrer-policy", "no-referrer"), ("x-frame-options", "DENY"),
        ("permissions-policy", "camera=(self), microphone=(self), display-capture=(self), geolocation=(), payment=()"), ("strict-transport-security", "max-age=31536000")] {
        r.headers_mut().entry(HeaderName::from_static(k)).or_insert(HeaderValue::from_static(v));
    }
    r
}
// the page itself: scripts only run with this response's one-time nonce, so injected markup can't execute
async fn page() -> Response {
    let nonce = rand_hex(16);
    let html = include_str!("index.html").replacen("<script>", &format!("<script nonce=\"{nonce}\">"), 1);
    let csp = format!("default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src 'self' data: blob: https:; media-src 'self' blob:; worker-src blob:; font-src 'self' data:; \
        connect-src 'self' ws: wss: https://api.giphy.com https://ccshare.localhost ipc: http://ipc.localhost https://ipc.localhost; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'");
    ([(header::CONTENT_SECURITY_POLICY, csp), (header::CACHE_CONTROL, "no-cache".to_string())], Html(html)).into_response()
}
fn too_many(secs: u64) -> Res {
    err(StatusCode::TOO_MANY_REQUESTS, &format!("Too many attempts. Try again in {} min.", (secs + 59) / 60))
}

fn session(s: &Inner, name: &str, h: &HeaderMap) -> Res {
    s.purge_sessions();
    let mut b = [0u8; 32];
    OsRng.fill_bytes(&mut b);
    let tok: String = b.iter().map(|x| format!("{x:02x}")).collect();
    s.exec("INSERT INTO sessions(token, name, created) VALUES (?1, ?2, ?3)", (&tok, name, now()));
    ([(header::SET_COOKIE, set_cookie(h, &tok, SESSION_SECS))], Json(json!({"user": name}))).into_response()
}

async fn register(State(a): State<App>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(c): Json<Cred>) -> Res {
    let k = format!("reg:{}", client_ip(&addr, &headers));
    if let Err(w) = a.lim.check(&k, 10, Duration::from_secs(3600)) { return too_many(w); }
    a.lim.hit(&k); // every attempt counts, so the invite code can't be brute-forced (10 per IP per hour)
    if let Some(code) = invite_code() {
        if !same(code.as_bytes(), c.invite.trim().as_bytes()) { return err(StatusCode::FORBIDDEN, "That invite code isn't valid"); }
    }
    let name = c.username.trim().to_string();
    let valid = (2..=32).contains(&name.chars().count()) && name.chars().all(|ch| ch.is_alphanumeric() || "_.-".contains(ch));
    if !valid { return err(StatusCode::BAD_REQUEST, "Username must be 2-32 characters: letters, numbers, _ . -"); }
    if !(8..=128).contains(&c.password.len()) { return err(StatusCode::BAD_REQUEST, "Password must be 8-128 characters"); }
    let pw = c.password;
    let hash = tokio::task::spawn_blocking(move || {
        Argon2::default().hash_password(pw.as_bytes(), &SaltString::generate(&mut OsRng)).map(|h| h.to_string())
    }).await;
    let Ok(Ok(hash)) = hash else { return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not hash password"); };
    let s = a.s.lock().unwrap();
    match s.db.execute("INSERT INTO users(name, hash) VALUES (?1, ?2)", (&name, &hash)) {
        Ok(_) => session(&s, &name, &headers),
        Err(_) => err(StatusCode::CONFLICT, "That username is already taken"),
    }
}

async fn login(State(a): State<App>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(c): Json<Cred>) -> Res {
    let win = Duration::from_secs(15 * 60);
    let (ik, uk) = (format!("login:{}", client_ip(&addr, &headers)), format!("loginu:{}", c.username.trim().to_lowercase()));
    // only failures count; 20 per IP and 8 per username per 15 minutes
    if let Err(w) = a.lim.check(&ik, 20, win).and(a.lim.check(&uk, 8, win)) { return too_many(w); }
    let row: Option<(String, String)> = {
        let s = a.s.lock().unwrap();
        s.db.query_row("SELECT name, hash FROM users WHERE name=?1", [c.username.trim()], |r| Ok((r.get(0)?, r.get(1)?))).ok()
    };
    let pw = c.password;
    let good = match row {
        Some((name, hash)) => tokio::task::spawn_blocking(move || {
            PasswordHash::new(&hash).map(|p| Argon2::default().verify_password(pw.as_bytes(), &p).is_ok()).unwrap_or(false)
        }).await.unwrap_or(false).then_some(name),
        None => None,
    };
    match good {
        Some(name) => { a.lim.clear(&uk); let s = a.s.lock().unwrap(); session(&s, &name, &headers) }
        None => {
            a.lim.hit(&ik);
            a.lim.hit(&uk);
            tokio::time::sleep(Duration::from_millis(400)).await;
            err(StatusCode::UNAUTHORIZED, "Invalid username or password")
        }
    }
}

#[derive(Deserialize)]
struct Del { password: String }
// Erases the account: password check first, then profile, keys, friends, group memberships, uploads and every message they wrote.
// ponytail: quoted replies inside other people's messages keep the old text; the server owner can't be deleted (nobody would own the server)
async fn delete_account(State(a): State<App>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(d): Json<Del>) -> Res {
    let k = format!("del:{}", client_ip(&addr, &headers));
    if let Err(w) = a.lim.check(&k, 10, Duration::from_secs(900)) { return too_many(w); }
    let row: Option<(String, String, bool)> = {
        let s = a.s.lock().unwrap();
        s.user_of(&cookie_tok(&headers).unwrap_or_default()).and_then(|n| s.db.query_row("SELECT name, hash FROM users WHERE name=?1", [&n], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok())
            .map(|(n, h)| { let own = s.db.query_row("SELECT 1 FROM servers WHERE owner=?1", [&n], |_| Ok(())).is_ok(); (n, h, own) })
    };
    let Some((name, hash, is_owner)) = row else { return err(StatusCode::UNAUTHORIZED, "You're not logged in"); };
    if is_owner { return err(StatusCode::FORBIDDEN, "You own a server. Delete it first (server menu) before deleting your account"); }
    let pw = d.password;
    let good = tokio::task::spawn_blocking(move || PasswordHash::new(&hash).map(|p| Argon2::default().verify_password(pw.as_bytes(), &p).is_ok()).unwrap_or(false)).await.unwrap_or(false);
    if !good { a.lim.hit(&k); tokio::time::sleep(Duration::from_millis(400)).await; return err(StatusCode::UNAUTHORIZED, "That password isn't right"); }
    let mut s = a.s.lock().unwrap();
    erase_user(&a, &mut s, &name);
    (StatusCode::OK, Json(json!({"ok": true}))).into_response()
}
fn erase_user(a: &App, s: &mut Inner, name: &str) {
    let gs: Vec<i64> = { let mut q = s.db.prepare("SELECT gid FROM gm WHERE name=?1").unwrap(); q.query_map([name], |r| r.get(0)).unwrap().filter_map(|r| r.ok()).collect() };
    for g in gs { remove_member(a, s, g, name, &format!("{name} deleted their account.")); }
    let contacts: Vec<String> = s.names("SELECT CASE WHEN a=?1 THEN b ELSE a END FROM friends WHERE a=?1 OR b=?1", name).into_iter()
        .chain(s.names("SELECT from_u FROM freq WHERE to_u=?1", name)).chain(s.names("SELECT to_u FROM freq WHERE from_u=?1", name)).collect();
    for i in 0..s.log.len() {
        let mine = s.log[i]["user"].as_str().is_some_and(|u| u.eq_ignore_ascii_case(name));
        if mine && s.log[i]["del"] != true && s.log[i]["sys"] != true {
            let m = &mut s.log[i];
            m["files"] = json!([]); m["del"] = true.into(); m["text"] = "".into(); m["reactions"] = json!({}); m["reply"] = Value::Null; m["pinned"] = false.into();
            s.save_msg(i);
            let _ = a.tx.send(Out::all(json!({"type": "md", "id": i}).to_string()));
        } else if let Some(r) = s.log[i]["reactions"].as_object_mut() { // their reactions on other people's messages
            let mut hit = false;
            for l in r.values_mut() { if let Some(l) = l.as_array_mut() { let n = l.len(); l.retain(|u| !u.as_str().is_some_and(|u| u.eq_ignore_ascii_case(name))); hit |= l.len() != n; } }
            r.retain(|_, l| l.as_array().is_none_or(|l| !l.is_empty()));
            if hit { s.save_msg(i); } // not broadcast (it would leak private-chat reactions); others see it on their next load
        }
    }
    for q in ["DELETE FROM files WHERE owner=?1", "DELETE FROM friends WHERE a=?1 OR b=?1", "DELETE FROM freq WHERE from_u=?1 OR to_u=?1",
              "DELETE FROM blocks WHERE by_u=?1 OR who=?1", "DELETE FROM keys WHERE name=?1", "DELETE FROM avatars WHERE name=?1", "DELETE FROM ncolors WHERE name=?1", "DELETE FROM ckshare WHERE to_u=?1 OR from_u=?1", "DELETE FROM sessions WHERE name=?1", "DELETE FROM smem WHERE name=?1", "DELETE FROM users WHERE name=?1"] { s.exec(q, [name]); }
    s.voice.values_mut().for_each(|l| l.retain(|u| !u.eq_ignore_ascii_case(name)));
    s.voice.retain(|_, l| !l.is_empty());
    s.flags.remove(name);
    push_state(a, s);
    for u in contacts { let _ = a.tx.send(Out::only(vec![u.to_lowercase()], s.friends_json(&u))); }
}

async fn logout(State(a): State<App>, headers: HeaderMap) -> Response {
    if let Some(t) = cookie_tok(&headers) { a.s.lock().unwrap().exec("DELETE FROM sessions WHERE token=?1", [&t]); }
    ([(header::SET_COOKIE, set_cookie(&headers, "", 0))], StatusCode::OK).into_response()
}

// ---- websocket
fn is_call(k: &str) -> bool { k.starts_with("g:") || k.starts_with("dm:") }
fn gid(ch: &str) -> Option<i64> { ch.strip_prefix("g:")?.parse().ok() }
fn visible(s: &Inner, m: &Value, me: &str, sids: &std::collections::HashSet<i64>) -> bool {
    let ch = m["channel"].as_str().unwrap_or("");
    if let Some(g) = gid(ch) { return s.in_group(g, me); }
    if let Some((a, b)) = dm_parts(ch) { return a == me || b == me; }
    s.sid_of(ch).is_some_and(|sid| sids.contains(&sid)) // a server channel: only its members (and nobody once the channel is gone)
}

// ---- history paging: on connect each chat sends only its newest messages (plus anything pinned); the page asks for older ones with {type:"hist"}.
// CHATCORD_PAGE changes the size (the tests use a tiny one). `lo` in "ready" and in every "hist" reply = lowest id of the messages the client now holds contiguously, absent when it holds the beginning.
fn page_size() -> usize { std::env::var("CHATCORD_PAGE").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(50) }
fn recent(s: &Inner, me: &str) -> (Vec<String>, serde_json::Map<String, Value>) {
    let page = page_size();
    let sids: std::collections::HashSet<i64> = s.my_srvs(me).into_iter().collect();
    let (mut cnt, mut lo, mut more): (HashMap<&str, usize>, HashMap<&str, usize>, std::collections::HashSet<&str>) = Default::default();
    let mut out = vec![];
    for (i, m) in s.log.iter().enumerate().rev() { // ids are log positions
        if m["del"] == true || !visible(s, m, me, &sids) { continue; }
        let ch = m["channel"].as_str().unwrap_or("");
        let c = cnt.entry(ch).or_default();
        if *c < page { *c += 1; lo.insert(ch, i); out.push(m.to_string()); }
        else { more.insert(ch); if m["pinned"] == true { out.push(m.to_string()); } } // pinned ones are always available for the pins panel, but sit outside the window
    }
    out.reverse();
    (out, more.into_iter().map(|ch| (ch.to_string(), json!(lo[ch]))).collect())
}
// {type:"hist", channel, before, limit | until}: messages of one chat older than `before`, oldest first. `until` = everything back to that id (capped), used by search and reply jumps.
fn history(s: &Inner, me: &str, v: &Value) -> Option<Out> {
    let ch = v["channel"].as_str()?;
    let before = (v["before"].as_u64()? as usize).min(s.log.len());
    let (limit, until) = ((v["limit"].as_u64().unwrap_or(50).min(100)) as usize, v["until"].as_u64());
    let mut got: Vec<&Value> = vec![];
    let mut more = false;
    let sids: std::collections::HashSet<i64> = s.my_srvs(me).into_iter().collect();
    for m in s.log[..before].iter().rev() {
        if m["channel"].as_str() != Some(ch) || m["del"] == true || !visible(s, m, me, &sids) { continue; }
        let id = m["id"].as_u64().unwrap_or(0);
        if match until { Some(u) => id >= u && got.len() < 5000, None => got.len() < limit } { got.push(m); } else { more = true; break; }
    }
    got.reverse();
    let lo = if more { got.first().and_then(|m| m["id"].as_u64()) } else { None };
    Some(Out::only(vec![me.to_string()], json!({"type": "hist", "channel": ch, "msgs": got, "lo": lo}).to_string()))
}

async fn conn(sock: WebSocket, a: App, who: Option<String>) { // who: decided at the upgrade from the session cookie
    let (mut out, mut inp) = sock.split();
    let Some(user) = who else {
        let _ = out.send(Message::Text(json!({"type": "autherr"}).to_string())).await;
        return;
    };
    let me = user.to_lowercase();
    let mut rx = a.tx.subscribe();
    let init: Vec<String> = {
        let mut s = a.s.lock().unwrap();
        *s.online.entry(user.clone()).or_default() += 1;
        push_state(&a, &s); // tell everyone this user is online
        let (hist, lo) = recent(&s, &me);
        [json!({"type": "hello", "user": user}).to_string(), s.state_for(&user)].into_iter()
            .chain(hist)
            .chain(s.calls_json(&user))
            .chain([s.friends_json(&user), s.groups_json(&user), json!({"type": "ready", "lo": lo}).to_string()]) // history is done; later messages are live
            .collect()
    };
    for m in init {
        if out.send(Message::Text(m)).await.is_err() { return; }
    }
    let vu = Arc::new(Mutex::new(Vec::<String>::new())); // who this connection put in a voice channel
    let (a2, vu2, user2) = (a.clone(), vu.clone(), user.clone());
    let mut send = tokio::spawn(async move {
        while let Ok(m) = rx.recv().await {
            if m.to.as_ref().is_some_and(|t| !t.contains(&me)) { continue; }
            if out.send(Message::Text(m.body)).await.is_err() { break; }
        }
    });
    let mut recv = tokio::spawn(async move {
        let mut recent: VecDeque<Instant> = VecDeque::new();
        while let Some(Ok(msg)) = inp.next().await {
            let Message::Text(t) = msg else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
            if v["type"] != "rtc" { // webrtc signalling bursts legitimately; everything else: 20 per 5s
                let t = Instant::now();
                while recent.front().is_some_and(|h| t.duration_since(*h) > Duration::from_secs(5)) { recent.pop_front(); }
                if recent.len() >= 20 { continue; }
                recent.push_back(t);
            }
            if let Some(o) = handle(&a2, &vu2, &user2, v) { let _ = a2.tx.send(o); }
        }
    });
    tokio::select! { _ = &mut send => recv.abort(), _ = &mut recv => send.abort() }
    let gone = std::mem::take(&mut *vu.lock().unwrap());
    let mut s = a.s.lock().unwrap();
    for u in &gone { leave_all(&a, &mut s, u); }
    match s.online.get_mut(&user) { Some(n) if *n > 1 => *n -= 1, _ => { s.online.remove(&user); } }
    push_state(&a, &s);
}

fn cut(s: &str, n: usize) -> String { s.chars().take(n).collect() }
fn field(v: &Value, k: &str, n: usize) -> String { cut(v[k].as_str().unwrap_or("").trim(), n) }
fn slug(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join("-")
}
fn leave(s: &mut Inner, user: &str) {
    for l in s.voice.values_mut() { l.retain(|u| u != user); }
    s.voice.retain(|_, l| !l.is_empty());
    s.flags.remove(user);
}
fn find<'a>(s: &'a mut Inner, id: &str) -> Option<&'a mut Value> {
    s.channels.iter_mut().find(|c| c["id"].as_str() == Some(id))
}
// "dm:alice:bob" (lowercase names, sorted) -> (alice, bob)
fn dm_parts(ch: &str) -> Option<(String, String)> {
    let (a, b) = ch.strip_prefix("dm:")?.split_once(':')?;
    Some((a.to_string(), b.to_string()))
}

// returns what to broadcast, if anything changed. `user` is the authenticated sender, never taken from the payload
fn handle(a: &App, vu: &Mutex<Vec<String>>, user: &str, v: Value) -> Option<Out> {
    let mut s = a.s.lock().unwrap();
    let st = |s: &Inner| -> Option<Out> { push_state(a, s); None };
    let me_only = |body: Value| Some(Out::only(vec![user.to_lowercase()], body.to_string()));
    match v["type"].as_str().unwrap_or("") {
        "chan_ren" | "chan_del" | "chan_enc" if !s.chan_owner(&field(&v, "id", 32), user) => None, // only the owner of the channel's server
        // ---- servers
        "server_new" => {
            let name = field(&v, "name", 32);
            let owned: i64 = s.db.query_row("SELECT count(*) FROM servers WHERE owner=?1", [user], |r| r.get(0)).unwrap_or(0);
            if name.is_empty() || owned >= 10 { return None; }
            s.exec("INSERT INTO servers(name, owner, code, created) VALUES(?1, ?2, ?3, ?4)", (&name, user, rand_hex(6), now()));
            let sid = s.db.last_insert_rowid();
            s.exec("INSERT INTO smem VALUES(?1, ?2)", rusqlite::params![sid, user]);
            for (n, k) in [("general", "text"), ("General", "voice")] { s.next += 1; let id = format!("c{}", s.next); s.channels.push(json!({"id": id, "name": n, "kind": k, "sid": sid})); }
            s.save_meta();
            push_state(a, &s);
            me_only(json!({"type": "sjoined", "id": sid}))
        }
        "server_join" => {
            let code = field(&v, "code", 16).to_lowercase();
            // ponytail: 48-bit random codes + the per-connection message limit make guessing pointless; no per-code rate limit
            match s.db.query_row("SELECT id FROM servers WHERE code=?1", [&code], |r| r.get::<_, i64>(0)) {
                Ok(sid) => { s.exec("INSERT OR IGNORE INTO smem VALUES(?1, ?2)", rusqlite::params![sid, user]); push_state(a, &s); me_only(json!({"type": "sjoined", "id": sid})) }
                Err(_) => me_only(json!({"type": "serr", "msg": "That invite code isn't valid."})),
            }
        }
        "server_leave" => {
            let sid = v["id"].as_i64()?;
            if s.srv_owner(sid).is_some_and(|o| o.eq_ignore_ascii_case(user)) { return me_only(json!({"type": "serr", "msg": "Owners can't leave their own server. Delete it instead."})); }
            s.exec("DELETE FROM smem WHERE sid=?1 AND name=?2", rusqlite::params![sid, user]);
            leave_all(a, &mut s, user); vu.lock().unwrap().retain(|u| u != user);
            st(&s)
        }
        "server_kick" => { // the owner removes a member (they can come back with the invite code, so the owner resets it to keep them out)
            let sid = v["id"].as_i64()?;
            let owner = s.srv_owner(sid).filter(|o| o.eq_ignore_ascii_case(user))?;
            let t = s.canon(&field(&v, "name", 32))?;
            if t.eq_ignore_ascii_case(&owner) || !s.in_srv(sid, &t) { return None; }
            s.exec("DELETE FROM smem WHERE sid=?1 AND name=?2", rusqlite::params![sid, t]);
            leave_all(a, &mut s, &t);
            push_state(a, &s);
            let n: String = s.db.query_row("SELECT name FROM servers WHERE id=?1", [sid], |r| r.get(0)).unwrap_or_default();
            Some(Out::only(vec![t.to_lowercase()], json!({"type": "serr", "msg": format!("You were removed from {n}.")}).to_string()))
        }
        "server_ren" | "server_prof" | "server_code" | "server_icon" | "server_del" => {
            let sid = v["id"].as_i64()?;
            if !s.srv_owner(sid).is_some_and(|o| o.eq_ignore_ascii_case(user)) { return None; }
            match v["type"].as_str().unwrap_or("") {
                "server_ren" => { let n = field(&v, "name", 32); if n.is_empty() { return None; } s.exec("UPDATE servers SET name=?2 WHERE id=?1", rusqlite::params![sid, n]); }
                "server_prof" => { // the Server Profile page saves name, banner and description together
                    let n = field(&v, "name", 32); if n.is_empty() { return None; }
                    let b = v["banner"].as_i64().filter(|b| (0..10).contains(b)).unwrap_or(0);
                    s.exec("UPDATE servers SET name=?2, banner=?3, descr=?4 WHERE id=?1", rusqlite::params![sid, n, b, field(&v, "desc", 200)]);
                }
                "server_icon" => { // the picture was uploaded through /api/upload; "" removes it
                    let id = v["icon"].as_str().unwrap_or("");
                    let old: String = s.db.query_row("SELECT icon FROM servers WHERE id=?1", [sid], |r| r.get(0)).unwrap_or_default();
                    if !id.is_empty() {
                        let ok: Option<i64> = s.db.query_row("SELECT length(data) FROM files WHERE id=?1 AND owner=?2 AND used=0 AND mime IN ('image/png','image/jpeg','image/webp','image/gif')", rusqlite::params![id, user], |r| r.get(0)).ok();
                        if ok? > 2_000_000 { return None; }
                        s.exec("UPDATE files SET used=1 WHERE id=?1", [id]);
                    }
                    s.exec("UPDATE servers SET icon=?2 WHERE id=?1", rusqlite::params![sid, id]);
                    if !old.is_empty() && old != id { s.exec("DELETE FROM files WHERE id=?1", [old]); }
                }
                "server_code" => s.exec("UPDATE servers SET code=?2 WHERE id=?1", rusqlite::params![sid, rand_hex(6)]),
                _ => {
                    let ids: Vec<String> = s.channels.iter().filter(|c| c["sid"].as_i64() == Some(sid)).filter_map(|c| c["id"].as_str().map(String::from)).collect();
                    for i in 0..s.log.len() { // the server's messages (and their files) go with it
                        if s.log[i]["channel"].as_str().is_some_and(|c| ids.iter().any(|x| x == c)) && s.log[i]["del"] != true {
                            for f in s.log[i]["files"].as_array().cloned().unwrap_or_default() { s.exec("DELETE FROM files WHERE id=?1", [f["id"].as_str().unwrap_or("")]); }
                            let m = &mut s.log[i];
                            m["files"] = json!([]); m["del"] = true.into(); m["text"] = "".into(); m["reactions"] = json!({}); m["reply"] = Value::Null; m["pinned"] = false.into();
                            s.save_msg(i);
                        }
                    }
                    for id in &ids { s.exec("DELETE FROM ckshare WHERE channel=?1", [id]); s.voice.remove(id); }
                    s.channels.retain(|c| c["sid"].as_i64() != Some(sid));
                    s.events.retain(|e| e["sid"].as_i64() != Some(sid));
                    s.exec("DELETE FROM smem WHERE sid=?1", [sid]);
                    let old: String = s.db.query_row("SELECT icon FROM servers WHERE id=?1", [sid], |r| r.get(0)).unwrap_or_default();
                    if !old.is_empty() { s.exec("DELETE FROM files WHERE id=?1", [old]); }
                    s.exec("DELETE FROM servers WHERE id=?1", [sid]);
                    s.save_meta();
                }
            }
            st(&s)
        }
        "react" => react(&mut s, &v, user),
        "pubkey_set" => { // public half of the user's end-to-end identity key; the private half never leaves their browser
            let k = pubkey_norm(&v["jwk"])?;
            let old: Option<String> = s.db.query_row("SELECT jwk FROM keys WHERE name=?1", [user.to_lowercase()], |r| r.get(0)).ok();
            if old.as_deref().is_some_and(|o| o != k) { eprintln!("KEYCHANGE {user} replaced their encryption key (set from a client that chose New Key or had no key)"); } // so "why did X's key change" can be answered from the journal
            s.exec("INSERT INTO keys(name, jwk) VALUES(?1, ?2) ON CONFLICT(name) DO UPDATE SET jwk=?2", rusqlite::params![user.to_lowercase(), k]);
            None
        }
        "status" => { // online / away / invisible (offline counts as invisible): kept in memory, the client re-sends it on every connect
            match v["value"].as_str()? { "online" => { s.status.remove(user); } "away" => { s.status.insert(user.to_string(), false); } "invisible" | "offline" => { s.status.insert(user.to_string(), true); } _ => return None }
            st(&s)
        }
        "color_set" => { // the colour of your name for everyone: "#rrggbb", or "" for the default
            let c = v["color"].as_str().unwrap_or("");
            if c.is_empty() { s.exec("DELETE FROM ncolors WHERE name=?1", [user]); }
            else if c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit()) {
                s.exec("INSERT INTO ncolors(name, c) VALUES(?1, ?2) ON CONFLICT(name) DO UPDATE SET c=?2", rusqlite::params![user, c.to_lowercase()]);
            } else { return None; }
            st(&s)
        }
        "avatar_set" => { // the picture itself was uploaded through /api/upload; "" removes it
            let id = v["id"].as_str().unwrap_or("");
            let old: Option<String> = s.db.query_row("SELECT fid FROM avatars WHERE name=?1", [user], |r| r.get(0)).ok();
            if id.is_empty() { s.exec("DELETE FROM avatars WHERE name=?1", [user]); }
            else {
                let ok: Option<i64> = s.db.query_row("SELECT length(data) FROM files WHERE id=?1 AND owner=?2 AND used=0 AND mime IN ('image/png','image/jpeg','image/webp','image/gif')", rusqlite::params![id, user], |r| r.get(0)).ok();
                if ok? > 2_000_000 { return None; }
                s.exec("UPDATE files SET used=1 WHERE id=?1", [id]);
                s.exec("INSERT INTO avatars(name, fid) VALUES(?1, ?2) ON CONFLICT(name) DO UPDATE SET fid=?2", rusqlite::params![user, id]);
            }
            if let Some(o) = old.filter(|o| o != id) { s.exec("DELETE FROM files WHERE id=?1", [o]); }
            st(&s)
        }
        "prefs_set" => { // voice/audio settings follow the account, so they survive a cleared or unflushed browser profile
            let p = v["prefs"].as_object().filter(|o| o.len() < 40)?;
            let p = serde_json::to_string(p).ok().filter(|p| p.len() < 4000)?;
            s.exec("INSERT INTO prefs(name, v) VALUES(?1, ?2) ON CONFLICT(name) DO UPDATE SET v=?2", rusqlite::params![user.to_lowercase(), p]);
            None
        }
        "prefs_get" => {
            let p: Option<String> = s.db.query_row("SELECT v FROM prefs WHERE name=?1", [user.to_lowercase()], |r| r.get(0)).ok();
            Some(Out::only(vec![user.to_lowercase()], json!({"type": "prefs", "prefs": p.and_then(|p| serde_json::from_str::<Value>(&p).ok())}).to_string()))
        }
        "hist" => history(&s, &user.to_lowercase(), &v),
        "pubkey_get" => {
            let mut keys = serde_json::Map::new();
            for n in v["names"].as_array()?.iter().take(40) {
                let n = n.as_str()?.to_lowercase();
                let j: Option<String> = s.db.query_row("SELECT jwk FROM keys WHERE name=?1", [&n], |r| r.get(0)).ok();
                keys.insert(n, j.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or(Value::Null));
            }
            Some(Out::only(vec![user.to_lowercase()], json!({"type": "pubkeys", "rid": v["rid"], "keys": keys}).to_string()))
        }
        "msg_edit" | "msg_del" | "msg_pin" => msg_mod(&mut s, user, &v),
        "block" => { // blocking also pulls you (or them, if you own it) out of groups you share
            let o = friend(a, &s, user, &v);
            if let Some(x) = s.canon(&field(&v, "name", 32)) { if !x.eq_ignore_ascii_case(user) { shared_groups(a, &mut s, user, &x); } }
            o
        }
        "friend_add" | "friend_accept" | "friend_cancel" | "friend_remove" | "unblock" => friend(a, &s, user, &v),
        "group_new" | "group_add" | "group_leave" | "group_kick" | "group_rename" => group(a, &mut s, user, &v),
        "chan_add" => {
            let name = slug(&field(&v, "name", 32));
            let sid = v["sid"].as_i64()?;
            if name.is_empty() || !s.srv_owner(sid).is_some_and(|o| o.eq_ignore_ascii_case(user)) { return None; }
            let kind = if v["kind"] == "voice" { "voice" } else { "text" };
            s.next += 1;
            let id = format!("c{}", s.next);
            s.channels.push(json!({"id": id, "name": name, "kind": kind, "sid": sid}));
            s.save_meta();
            st(&s)
        }
        // end-to-end encryption for a text channel. Every key (enable, rotate) adds a version: the server keeps only a hash of each (kh) so clients can tell a right key from a wrong one and which version it is.
        "chan_enc" => {
            let id = field(&v, "id", 32);
            let on = v["on"].as_bool()?;
            let kc: String = field(&v, "kc", 32).chars().filter(|c| c.is_ascii_hexdigit()).collect();
            let c = find(&mut s, &id)?;
            if c["kind"] != "text" { return None; }
            if on {
                let mut kh = c["kh"].as_array().cloned().unwrap_or_default();
                if kc.len() != 32 || kh.len() >= 100 { return None; }
                if kh.last().and_then(|x| x.as_str()) != Some(&kc) { kh.push(kc.into()); }
                c["kh"] = kh.into();
                c["enc"] = true.into();
            } else if let Some(o) = c.as_object_mut() { o.remove("enc"); }
            s.save_meta();
            st(&s)
        }
        // a member hands a channel's keys to another member: the blob is locked to that person's own encryption key, the server just holds it until they collect it
        "ck_share" => {
            let ch = field(&v, "channel", 32);
            let to = s.canon(&field(&v, "to", 32))?;
            if !s.channels.iter().any(|c| c["id"].as_str() == Some(&ch) && c["enc"] == true) { return None; }
            // any member can pass a key on to another member of the same server (the blob is locked to the receiver; the server can't read it)
            let sid = s.sid_of(&ch)?;
            if !s.in_srv(sid, user) || !s.in_srv(sid, &to) { return None; }
            let blob = v["blob"].as_str().filter(|b| b.len() < 8000)?.to_string();
            s.exec("REPLACE INTO ckshare VALUES(?1, ?2, ?3, ?4)", rusqlite::params![ch, to, user, blob]);
            Some(Out::only(vec![to.to_lowercase()], json!({"type": "ck", "list": [{"channel": ch, "from": user, "blob": blob}]}).to_string()))
        }
        "ck_get" => {
            let list: Vec<Value> = {
                let mut q = s.db.prepare("SELECT channel, from_u, blob FROM ckshare WHERE to_u=?1").unwrap();
                q.query_map([user], |r| Ok(json!({"channel": r.get::<_, String>(0)?, "from": r.get::<_, String>(1)?, "blob": r.get::<_, String>(2)?}))).unwrap().filter_map(|r| r.ok()).collect()
            };
            Some(Out::only(vec![user.to_lowercase()], json!({"type": "ck", "list": list}).to_string()))
        }
        "chan_ren" => {
            let name = slug(&field(&v, "name", 32));
            if name.is_empty() { return None; }
            find(&mut s, &field(&v, "id", 32))?["name"] = name.into();
            s.save_meta();
            st(&s)
        }
        "chan_del" => {
            let id = field(&v, "id", 32);
            let is_text = find(&mut s, &id)?["kind"] == "text";
            let sid = s.sid_of(&id);
            let texts = s.channels.iter().filter(|c| c["kind"] == "text" && c["sid"].as_i64() == sid).count();
            if is_text && texts <= 1 { return None; } // always keep one text channel per server
            s.channels.retain(|c| c["id"].as_str() != Some(&id));
            s.exec("DELETE FROM ckshare WHERE channel=?1", [&id]);
            s.voice.remove(&id);
            s.save_meta();
            st(&s)
        }
        "event_add" => {
            let (title, when) = (field(&v, "title", 60), field(&v, "when", 40));
            if title.is_empty() || when.is_empty() { return None; }
            s.next += 1;
            let sid = v["sid"].as_i64()?;
            if !s.in_srv(sid, user) { return None; }
            let e = json!({"id": s.next, "title": title, "when": when, "desc": field(&v, "desc", 300), "user": user, "sid": sid});
            s.events.push(e);
            s.save_meta();
            st(&s)
        }
        "event_del" => {
            let id = v["id"].as_u64()?;
            s.events.retain(|e| !(e["id"].as_u64() == Some(id) && e["user"].as_str() == Some(user))); // creator only
            s.save_meta();
            st(&s)
        }
        "voice" => {
            leave_all(a, &mut s, user);
            vu.lock().unwrap().retain(|u| u != user);
            if let Some(ch) = v["channel"].as_str() {
                let call = is_call(ch).then(|| s.call_members(ch)).flatten();
                let ok = s.channels.iter().any(|c| c["id"].as_str() == Some(ch) && c["kind"] == "voice" && c["sid"].as_i64().is_some_and(|sid| s.in_srv(sid, user)))
                    || call.as_ref().is_some_and(|m| m.iter().any(|u| u.eq_ignore_ascii_case(user)));
                if ok {
                    if s.voice.get(ch).map_or(true, |l| l.is_empty()) { s.vsince.insert(ch.to_string(), now()); }
                    s.voice.entry(ch.to_string()).or_default().push(user.to_string());
                    vu.lock().unwrap().push(user.to_string());
                    if let Some(m) = call { push_call(a, &s, ch, &m); }
                }
            }
            st(&s)
        }
        "vstate" => {
            if !s.voice.values().any(|l| l.iter().any(|u| u == user)) { return None; }
            s.flags.insert(user.to_string(), (v["m"] == true, v["d"] == true));
            st(&s)
        }
        // webrtc signalling goes only to the addressed user
        "rtc" => {
            if v["data"].to_string().len() > 20000 { return None; }
            let to = field(&v, "to", 32);
            // only between two people in the same call
            if !s.voice.values().any(|l| l.iter().any(|u| u == user) && l.iter().any(|u| u.eq_ignore_ascii_case(&to))) { return None; }
            Some(Out::only(vec![to.to_lowercase()], json!({"type": "rtc", "from": user, "to": to, "data": v["data"]}).to_string()))
        }
        // ringing: tell the other people of a DM / group call that you are calling (or stopped / declined); nothing is stored
        t @ ("ring" | "unring") => {
            let ch = field(&v, "channel", 64);
            let m = s.call_members(&ch).filter(|m| is_call(&ch) && m.iter().any(|u| u.eq_ignore_ascii_case(user)))?;
            let to: Vec<String> = m.iter().filter(|u| !u.eq_ignore_ascii_case(user)).map(|u| u.to_lowercase()).collect();
            Some(Out::only(to, json!({"type": t, "channel": ch, "from": user, "decline": v["decline"] == true}).to_string()))
        }
        // "X is typing": relayed, never stored. DM / group: to the other members; server channel: to everyone (each page only shows its own channel)
        "typing" => {
            let ch = field(&v, "channel", 64);
            let body = json!({"type": "typing", "channel": ch, "from": user}).to_string();
            if is_call(&ch) {
                let m = s.call_members(&ch).filter(|m| m.iter().any(|u| u.eq_ignore_ascii_case(user)))?;
                Some(Out::only(m.iter().filter(|u| !u.eq_ignore_ascii_case(user)).map(|u| u.to_lowercase()).collect(), body))
            } else { s.chan_to(&ch, user).map(|m| Out::only(m, body)) }
        }
        "ping" => v["t"].as_u64().map(|t| Out::only(vec![user.to_lowercase()], json!({"type": "pong", "t": t}).to_string())), // heartbeat; with a timestamp it is also answered so the page can show its latency to the server
        _ => add_msg(&mut s, user, v),
    }
}

fn add_msg(s: &mut Inner, user: &str, v: Value) -> Option<Out> {
    let m: In = serde_json::from_value(v).ok()?;
    let mut encch = false; // an end-to-end encrypted channel: the server only relays the "e2e1:" envelope
    let mut private = true; // a DM or group (a server channel sets this false below)
    let to = match dm_parts(&m.channel) {
        Some((a, b)) => {
            // a direct message: sender must be one side, the other side must exist, names in canonical order
            let me = user.to_lowercase();
            let other = if a == me { &b } else if b == me { &a } else { return None };
            if a >= b || !s.user_exists(other) || !s.are_friends(&me, other) { return None; } // friends only
            Some(vec![a, b])
        }
        None => if let Some(g) = gid(&m.channel) {
            if !s.in_group(g, user) { return None; }
            Some(s.glow(g))
        } else {
            let c = s.channels.iter().find(|c| c["id"].as_str() == Some(&m.channel) && c["kind"] == "text")?;
            encch = c["enc"] == true;
            private = false;
            Some(s.chan_to(&m.channel, user)?) // members only; everyone else can't post (or hear) here
        }
    };
    // DMs and group DMs are end-to-end encrypted: the server only ever stores and relays the "e2e1:" envelope, never plaintext
    let text = if private || encch {
        let t = m.text.trim();
        if !t.starts_with("e2e1:") || t.chars().count() > 30000 { return None; }
        t.to_string()
    } else { cut(m.text.trim(), 2000) };
    // attachments must be the sender's own, not yet used, uploads
    let mut fl: Vec<Value> = vec![];
    for id in m.files.iter().take(5) {
        if fl.iter().any(|f| f["id"] == *id) { continue; }
        let r = s.db.query_row("SELECT name, mime, length(data) FROM files WHERE id=?1 AND owner=?2 AND used=0", rusqlite::params![id, user],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)));
        if let Ok((name, mime, size)) = r { fl.push(json!({"id": id, "name": name, "size": size, "img": mime.starts_with("image/"), "vid": mime.starts_with("video/"), "aud": mime.starts_with("audio/")})); }
    }
    if text.is_empty() && fl.is_empty() { return None; }
    for f in &fl { s.exec("UPDATE files SET used=1 WHERE id=?1", [f["id"].as_str().unwrap_or("")]); }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let out = json!({
        "id": s.log.len(), "channel": m.channel, "user": user, "text": text, "ts": ts,
        "reactions": {}, "files": fl,
        "reply": m.reply.filter(|_| !private && !encch).map(|r| json!({"user": cut(&r.user, 32), "text": cut(&r.text, 120), "id": r.id}))
    });
    s.log.push(out.clone());
    s.save_msg(s.log.len() - 1);
    Some(Out { to, body: out.to_string() })
}

// toggles user's reaction; returns the broadcast event (only to the DM participants for a DM)
fn react(s: &mut Inner, v: &Value, user: &str) -> Option<Out> {
    let id = v["id"].as_u64()? as usize;
    let emoji = cut(v["emoji"].as_str()?, 16);
    if emoji.is_empty() || emoji.chars().any(|c| c.is_ascii_alphanumeric() || c.is_whitespace() || c.is_control()) { return None; }
    let ch = s.log.get(id)?["channel"].as_str()?.to_string();
    let to = match dm_parts(&ch) {
        Some((a, b)) => {
            let me = user.to_lowercase();
            if a != me && b != me { return None; }
            Some(vec![a, b])
        }
        None => match gid(&ch) {
            Some(g) => if s.in_group(g, user) { Some(s.glow(g)) } else { return None },
            None => Some(s.chan_to(&ch, user)?),
        },
    };
    let r = s.log.get_mut(id)?["reactions"].as_object_mut()?;
    let arr = r.entry(emoji.clone()).or_insert_with(|| json!([])).as_array_mut()?;
    match arr.iter().position(|u| u == user) {
        Some(i) => { arr.remove(i); }
        None => arr.push(user.into()),
    }
    if arr.is_empty() { r.remove(&emoji); }
    let r = r.clone();
    s.save_msg(id);
    Some(Out { to, body: json!({"type": "rx", "id": id, "reactions": r}).to_string() })
}

// friend requests. Both sides get their own fresh friends view; the sender also gets a ferr/fok message back
fn friend(a: &App, s: &Inner, user: &str, v: &Value) -> Option<Out> {
    let reply = |k: &str, m: &str| Some(Out::only(vec![user.to_lowercase()], json!({"type": k, "msg": m}).to_string()));
    let Some(other) = s.canon(&field(v, "name", 32)) else { return reply("ferr", "No user with that username exists."); };
    if other.to_lowercase() == user.to_lowercase() { return reply("ferr", "You can't add yourself as a friend."); }
    let mut ok = String::new();
    match v["type"].as_str().unwrap_or("") {
        "friend_add" => {
            if s.blocked(user, &other) {
                return reply("ferr", if s.has_block(user, &other) { "Unblock this user first to send a friend request." } else { "Unable to send a friend request to this user." });
            }
            if s.are_friends(user, &other) { return reply("ferr", &format!("You're already friends with {other}.")); }
            if s.has_req(user, &other) { return reply("ferr", "You already sent that user a friend request."); }
            if s.has_req(&other, user) { // they already asked us: that's a yes
                s.befriend(user, &other);
                ok = format!("You and {other} are now friends!");
            } else {
                s.exec("INSERT INTO freq VALUES (?1, ?2)", [user, other.as_str()]);
                ok = format!("Success! Your friend request to {other} was sent.");
            }
        }
        "friend_accept" => {
            if !s.has_req(&other, user) { return None; }
            s.befriend(user, &other);
        }
        "block" => { // block = unfriend + drop requests both ways + refuse future ones
            s.exec("DELETE FROM friends WHERE (a=?1 AND b=?2) OR (a=?2 AND b=?1)", [user, other.as_str()]);
            s.exec("DELETE FROM freq WHERE (from_u=?1 AND to_u=?2) OR (from_u=?2 AND to_u=?1)", [user, other.as_str()]);
            s.exec("INSERT OR IGNORE INTO blocks VALUES (?1, ?2)", [user, other.as_str()]);
        }
        "unblock" => s.exec("DELETE FROM blocks WHERE by_u=?1 AND who=?2", [user, other.as_str()]),
        "friend_cancel" => s.exec("DELETE FROM freq WHERE (from_u=?1 AND to_u=?2) OR (from_u=?2 AND to_u=?1)", [user, other.as_str()]),
        _ => s.exec("DELETE FROM friends WHERE (a=?1 AND b=?2) OR (a=?2 AND b=?1)", [user, other.as_str()]),
    }
    for u in [user, other.as_str()] {
        let _ = a.tx.send(Out::only(vec![u.to_lowercase()], s.friends_json(u)));
    }
    if ok.is_empty() { None } else { reply("fok", &ok) }
}

// ---- group DMs. Owner = oldest member (first row), so ownership passes on by itself when the owner leaves.
fn friend_of(s: &Inner, user: &str, n: &str) -> Option<String> {
    s.canon(n).filter(|o| !o.eq_ignore_ascii_case(user) && s.are_friends(user, o))
}
fn push_groups(a: &App, s: &Inner, to: &[String]) {
    for u in to { let _ = a.tx.send(Out::only(vec![u.to_lowercase()], s.groups_json(u))); }
}
fn push_call(a: &App, s: &Inner, key: &str, to: &[String]) {
    let users = s.voice.get(key).cloned().unwrap_or_default();
    let _ = a.tx.send(Out::only(to.iter().map(|u| u.to_lowercase()).collect(), json!({"type": "cvoice", "key": key, "users": users}).to_string()));
}
fn leave_all(a: &App, s: &mut Inner, user: &str) {
    let keys: Vec<String> = s.voice.iter().filter(|(k, l)| is_call(k) && l.iter().any(|u| u == user)).map(|(k, _)| k.clone()).collect();
    leave(s, user);
    for k in keys { if let Some(m) = s.call_members(&k) { push_call(a, s, &k, &m); } }
}
// "X left the group" style line, stored in the log and sent to the members
fn sysmsg(a: &App, s: &mut Inner, g: i64, text: &str) {
    let to = s.glow(g);
    if to.is_empty() { return; }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let out = json!({"id": s.log.len(), "channel": format!("g:{g}"), "user": "", "sys": true, "text": text, "ts": ts, "reactions": {}});
    s.log.push(out.clone());
    s.save_msg(s.log.len() - 1);
    let _ = a.tx.send(Out { to: Some(to), body: out.to_string() });
}
fn remove_member(a: &App, s: &mut Inner, g: i64, who: &str, notice: &str) {
    let before = s.gmembers(g);
    s.exec("DELETE FROM gm WHERE gid=?1 AND name=?2", rusqlite::params![g, who]);
    let key = format!("g:{g}");
    if let Some(l) = s.voice.get_mut(&key) { l.retain(|u| !u.eq_ignore_ascii_case(who)); }
    s.voice.retain(|_, l| !l.is_empty());
    sysmsg(a, s, g, notice);
    push_groups(a, s, &before);
    push_call(a, s, &key, &before);
}
fn shared_groups(a: &App, s: &mut Inner, user: &str, other: &str) {
    let gs: Vec<i64> = {
        let mut q = s.db.prepare("SELECT x.gid FROM gm x JOIN gm y ON x.gid=y.gid WHERE x.name=?1 AND y.name=?2").unwrap();
        q.query_map([user, other], |r| r.get(0)).unwrap().filter_map(|r| r.ok()).collect()
    };
    for g in gs {
        let owner = s.gmembers(g).first().cloned().unwrap_or_default();
        if owner.eq_ignore_ascii_case(user) { remove_member(a, s, g, other, &format!("{user} removed {other} from the group.")); }
        else { remove_member(a, s, g, user, &format!("{user} left the group.")); }
    }
}
fn group(a: &App, s: &mut Inner, user: &str, v: &Value) -> Option<Out> {
    let me = user.to_lowercase();
    let t = v["type"].as_str().unwrap_or("");
    if t == "group_new" {
        let mut ms = vec![user.to_string()];
        for n in v["members"].as_array()?.iter().filter_map(|x| x.as_str()).take(9) {
            if let Some(o) = friend_of(s, user, n) { if !ms.iter().any(|m| m.eq_ignore_ascii_case(&o)) { ms.push(o); } }
        }
        // nobody in a group may have blocked anybody else in it
        if ms.len() < 3 || ms.iter().any(|x| ms.iter().any(|y| s.blocked(x, y))) { return None; }
        s.exec("INSERT INTO gdm(name) VALUES ('')", rusqlite::params![]);
        let g = s.db.last_insert_rowid();
        for m in &ms { s.exec("INSERT INTO gm VALUES (?1, ?2)", rusqlite::params![g, m]); }
        push_groups(a, s, &ms);
        return Some(Out::only(vec![me], json!({"type": "gnew", "id": g}).to_string()));
    }
    let g = v["id"].as_i64()?;
    if !s.in_group(g, user) { return None; }
    let before = s.gmembers(g);
    match t {
        "group_add" => {
            let o = friend_of(s, user, v["name"].as_str()?)?;
            if before.len() >= 10 || s.in_group(g, &o) || before.iter().any(|m| s.blocked(m, &o)) { return None; }
            s.exec("INSERT INTO gm VALUES (?1, ?2)", rusqlite::params![g, o]);
            sysmsg(a, s, g, &format!("{user} added {o} to the group."));
            push_groups(a, s, &s.gmembers(g));
        }
        "group_leave" => remove_member(a, s, g, user, &format!("{user} left the group.")),
        "group_kick" => {
            if !before[0].eq_ignore_ascii_case(user) { return None; } // owner only
            let o = s.canon(v["name"].as_str()?)?;
            if o.eq_ignore_ascii_case(user) || !s.in_group(g, &o) { return None; }
            remove_member(a, s, g, &o, &format!("{user} removed {o} from the group."));
        }
        _ => {
            let n = field(v, "name", 32);
            s.exec("UPDATE gdm SET name=?2 WHERE id=?1", rusqlite::params![g, n]);
            sysmsg(a, s, g, &if n.is_empty() { format!("{user} removed the group name.") } else { format!("{user} changed the group name to {n}.") });
            push_groups(a, s, &before);
        }
    }
    None
}

// who hears about a change to a message in `ch`: Some(Some(names)) = those, Some(None) = everyone, None = not allowed
fn aud(s: &Inner, ch: &str, user: &str) -> Option<Option<Vec<String>>> {
    if let Some(g) = gid(ch) { return if s.in_group(g, user) { Some(Some(s.glow(g))) } else { None }; }
    if let Some((a, b)) = dm_parts(ch) { return Some(Some(vec![a, b])); }
    Some(Some(s.chan_to(ch, user)?))
}
// edit (author only) or delete (author, or the server owner in public channels). Deleted messages keep their log slot so ids stay stable.
fn msg_mod(s: &mut Inner, user: &str, v: &Value) -> Option<Out> {
    let id = v["id"].as_u64()? as usize;
    let m = s.log.get(id)?;
    if m["sys"] == true || m["del"] == true { return None; }
    let ch = m["channel"].as_str()?.to_string();
    let to = aud(s, &ch, user)?;
    let mine = m["user"].as_str() == Some(user);
    let public = !is_call(&ch); // a server channel: its owner may moderate
    if v["type"] == "msg_pin" { // author or server owner in public channels; anyone in a DM/group. Max 50 per channel.
        let on = v["on"].as_bool()?;
        if public && !mine && !s.chan_owner(&ch, user) { return None; }
        if on && s.log.iter().filter(|x| x["channel"] == ch.as_str() && x["pinned"] == true && x["del"] != true).count() >= 50 { return None; }
        s.log[id]["pinned"] = on.into();
        s.save_msg(id);
        return Some(Out { to, body: json!({"type": "mp", "id": id, "pinned": on}).to_string() });
    }
    if v["type"] == "msg_edit" {
        let raw = v["text"].as_str()?.trim();
        let encd = !public || s.channels.iter().any(|c| c["id"].as_str() == Some(&ch) && c["enc"] == true);
        let t = if encd { // private chats and encrypted channels: ciphertext only
            if !raw.starts_with("e2e1:") || raw.chars().count() > 30000 { return None; }
            raw.to_string()
        } else { cut(raw, 2000) };
        if !mine || t.is_empty() { return None; }
        s.log[id]["text"] = t.clone().into();
        s.log[id]["edited"] = true.into();
        s.save_msg(id);
        Some(Out { to, body: json!({"type": "mu", "id": id, "text": t}).to_string() })
    } else {
        if !mine && !(public && s.chan_owner(&ch, user)) { return None; }
        for f in s.log[id]["files"].as_array().cloned().unwrap_or_default() { s.exec("DELETE FROM files WHERE id=?1", [f["id"].as_str().unwrap_or("")]); }
        let m = &mut s.log[id];
        m["files"] = json!([]);
        m["del"] = true.into(); m["text"] = "".into(); m["reactions"] = json!({}); m["reply"] = Value::Null; m["pinned"] = false.into();
        s.save_msg(id);
        Some(Out { to, body: json!({"type": "md", "id": id}).to_string() })
    }
}

// ---- uploads. Files live in sqlite; the 128-bit random id in the URL is the only access control (like a share link).
fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    OsRng.fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}
async fn upload(State(a): State<App>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let Some(user) = a.s.lock().unwrap().user_of(&cookie_tok(&headers).unwrap_or_default()) else { return err(StatusCode::UNAUTHORIZED, "Please log in again"); };
    let k = format!("up:{}", user.to_lowercase());
    if a.lim.check(&k, 15, Duration::from_secs(600)).is_err() { return err(StatusCode::TOO_MANY_REQUESTS, "You're uploading too fast. Try again in a few minutes."); }
    a.lim.hit(&k);
    if body.is_empty() || body.len() > MAX_FILE { return err(StatusCode::BAD_REQUEST, "Files must be between 1 byte and 25 MB"); }
    let name: String = cut(q.get("name").map(|n| n.as_str()).unwrap_or("file"), 100)
        .chars().map(|c| if c.is_control() || "/\\\"".contains(c) { '_' } else { c }).collect();
    let name = if name.trim().is_empty() { "file".to_string() } else { name };
    // only a few raster image types are shown inline; everything else is a download
    let mime = match name.rsplit('.').next().unwrap_or("").to_lowercase().as_str() {
        "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp",
        "mp4" | "m4v" => "video/mp4", "webm" => "video/webm", "mov" => "video/quicktime", "ogv" => "video/ogg",
        "mp3" => "audio/mpeg", "wav" => "audio/wav", "ogg" | "oga" | "opus" => "audio/ogg", "m4a" => "audio/mp4", "aac" => "audio/aac", "flac" => "audio/flac",
        _ => "application/octet-stream",
    };
    // videos in formats many browsers can't play (HEVC, AV1...) are re-encoded to H.264 MP4 when ffmpeg is installed; otherwise stored as sent
    let (body, mime, name) = if mime.starts_with("video/") {
        let (n, b) = (name.clone(), body.to_vec());
        match tokio::task::spawn_blocking(move || h264(b, &n)).await.ok().flatten() {
            Some(o) => (Bytes::from(o), "video/mp4", format!("{}.mp4", name.rsplit_once('.').map_or(name.as_str(), |x| x.0))),
            None => (body, mime, name),
        }
    } else { (body, mime, name) };
    let id = rand_hex(16);
    let s = a.s.lock().unwrap();
    s.exec("INSERT INTO files(id, name, mime, owner, ts, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", rusqlite::params![id, name, mime, user, now(), body.to_vec()]);
    (StatusCode::OK, Json(json!({"id": id, "name": name, "size": body.len(), "img": mime.starts_with("image/"), "vid": mime.starts_with("video/"), "aud": mime.starts_with("audio/")}))).into_response()
}
// ponytail: blocks one thread per upload and caps at 1920px wide, near-lossless CRF 17 (files get bigger than the source); a job queue only matters with many simultaneous video uploads
fn h264(body: Vec<u8>, _name: &str) -> Option<Vec<u8>> {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("cc-{}", rand_hex(8)));
    std::fs::create_dir_all(&dir).ok()?;
    let (inp, out) = (dir.join("in"), dir.join("out.mp4"));
    std::fs::write(&inp, &body).ok()?;
    let codec = Command::new("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,pix_fmt", "-of", "csv=p=0"]).arg(&inp).output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    eprintln!("video upload: probe = {codec:?}");
    let r = match codec.as_deref() {
        None | Some("") | Some("h264,yuv420p") => None, // no ffmpeg, no video stream, or already plain H.264 that every browser plays
        _ => {
            let o = Command::new("ffmpeg").args(["-y", "-v", "error", "-i"]).arg(&inp)
                .args(["-c:v", "libx264", "-preset", "fast", "-crf", "17", "-vf", "scale='min(1920,iw)':-2", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"]).arg(&out).output().ok();
            match o {
                Some(o) if o.status.success() => { eprintln!("video upload: converted to H.264"); std::fs::read(&out).ok() }
                Some(o) => { eprintln!("video upload: ffmpeg failed: {}", String::from_utf8_lossy(&o.stderr).chars().take(400).collect::<String>()); None }
                None => { eprintln!("video upload: could not run ffmpeg"); None }
            }
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    r
}
async fn file(State(a): State<App>, Path((id, _)): Path<(String, String)>, req: HeaderMap) -> axum::response::Response {
    let r = a.s.lock().unwrap().db.query_row("SELECT name, mime, data FROM files WHERE id=?1", [&id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?)));
    let Ok((name, mime, data)) = r else { return StatusCode::NOT_FOUND.into_response(); };
    let mime = if mime == "video/quicktime" { "video/mp4".to_string() } else { mime }; // Firefox refuses video/quicktime but plays H.264 .mov as mp4
    let safe: String = name.chars().map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '_' }).filter(|c| *c != '"').collect();
    let inline = ["image/", "video/", "audio/"].iter().any(|p| mime.starts_with(p));
    let mut h = HeaderMap::new();
    for (k, v) in [(header::CONTENT_TYPE, mime), (header::CONTENT_DISPOSITION, format!("{}; filename=\"{safe}\"", if inline { "inline" } else { "attachment" })),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()), (header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox".into()),
        (header::CACHE_CONTROL, "private, max-age=31536000, immutable".into()), (header::ACCEPT_RANGES, "bytes".into())] {
        if let Ok(v) = v.parse() { h.insert(k, v); }
    }
    // "bytes=a-b" / "bytes=a-" so <video> can seek; anything fancier gets the whole file
    let total = data.len();
    let range = req.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes=")).and_then(|v| {
        let (a, b) = v.split_once('-')?;
        let a: usize = a.parse().ok()?;
        let b: usize = if b.is_empty() { total - 1 } else { b.parse().ok()? };
        (a <= b && a < total).then(|| (a, b.min(total - 1)))
    });
    match range {
        Some((a, b)) => {
            if let Ok(v) = format!("bytes {a}-{b}/{total}").parse() { h.insert(header::CONTENT_RANGE, v); }
            (StatusCode::PARTIAL_CONTENT, h, data[a..=b].to_vec()).into_response()
        }
        None => (h, data).into_response(),
    }
}

// ---- backups: a consistent copy of the whole database (accounts, messages, files) once a day, newest 14 kept in CHATCORD_BACKUP_DIR (default ./backups).
// Restore = stop the server, copy a backup over chatcord.db, start it. ponytail: the copy holds the db lock for a moment (fine at this size) and stays on the same disk, so also copy the folder off the machine.
fn civil(days: i64) -> (i64, i64, i64) { // days since 1970-01-01 -> (year, month, day)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}
fn backup(a: &App) {
    let dir = std::env::var("CHATCORD_BACKUP_DIR").unwrap_or("backups".into());
    let _ = std::fs::create_dir_all(&dir);
    let (y, m, d) = civil(now() / 86400);
    let f = format!("{dir}/chatcord-{y:04}-{m:02}-{d:02}.db");
    if !std::path::Path::new(&f).exists() {
        let tmp = format!("{f}.part");
        let _ = std::fs::remove_file(&tmp);
        let r = a.s.lock().unwrap().db.execute("VACUUM INTO ?1", [&tmp]);
        match r.map_err(|e| e.to_string()).and_then(|_| std::fs::rename(&tmp, &f).map_err(|e| e.to_string())) {
            Ok(_) => println!("backup written: {f}"),
            Err(e) => eprintln!("backup failed: {e}"),
        }
    }
    let mut all: Vec<_> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("chatcord-") && n.ends_with(".db"))).collect();
    all.sort();
    while all.len() > 14 { let _ = std::fs::remove_file(all.remove(0)); }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hm(k: &str, v: &str) -> HeaderMap { let mut h = HeaderMap::new(); h.insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap()); h }
    #[test] fn dates() { assert_eq!(civil(0), (1970, 1, 1)); assert_eq!(civil(19723), (2024, 1, 1)); assert_eq!(civil(20000), (2024, 10, 4)); assert_eq!(civil(19782), (2024, 2, 29)); }
    #[test] fn real_ip() {
        let tunnel: SocketAddr = "127.0.0.1:1".parse().unwrap(); let lan: SocketAddr = "192.168.0.5:1".parse().unwrap(); let net: SocketAddr = "8.8.8.8:1".parse().unwrap();
        let h = hm("cf-connecting-ip", "203.0.113.9");
        assert_eq!(client_ip(&tunnel, &h), "203.0.113.9");
        assert_eq!(client_ip(&lan, &h), "203.0.113.9");
        assert_eq!(client_ip(&net, &h), "8.8.8.8", "a header from the open internet must be ignored");
        assert_eq!(client_ip(&tunnel, &hm("cf-connecting-ip", "garbage")), "127.0.0.1");
        assert_eq!(client_ip(&tunnel, &HeaderMap::new()), "127.0.0.1");
    }
    #[test] fn cookies() {
        assert_eq!(cookie_tok(&hm("cookie", "a=1; cc_session=abc; b=2")).as_deref(), Some("abc"));
        assert_eq!(cookie_tok(&hm("cookie", "xcc_session=abc")), None);
        assert!(set_cookie(&HeaderMap::new(), "t", 5).contains("HttpOnly") && !set_cookie(&HeaderMap::new(), "t", 5).contains("Secure"));
        assert!(set_cookie(&hm("x-forwarded-proto", "https"), "t", 5).ends_with("; Secure"));
    }
    #[test] fn limiter() {
        let l = Limiter::default(); let w = Duration::from_secs(60);
        for _ in 0..3 { assert!(l.check("k", 3, w).is_ok()); l.hit("k"); }
        assert!(l.check("k", 3, w).is_err()); assert!(l.check("other", 3, w).is_ok());
        l.clear("k"); assert!(l.check("k", 3, w).is_ok());
    }
    #[test] fn dm_names() { assert_eq!(dm_parts("dm:alice:bob"), Some(("alice".into(), "bob".into()))); assert_eq!(dm_parts("general"), None); assert_eq!(gid("g:12"), Some(12)); assert_eq!(gid("dm:a:b"), None); }
    #[test] fn paging() {
        std::env::set_var("CHATCORD_PAGE", "3");
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE smem(sid INTEGER, name TEXT); INSERT INTO smem VALUES(1, 'x');").unwrap();
        let mut log = vec![];
        for i in 0..10 { log.push(json!({"id": i, "channel": if i % 2 == 0 { "a" } else { "b" }, "user": "x", "text": format!("m{i}"), "pinned": i == 0})); }
        log[8]["del"] = true.into();
        let s = Inner { db, log, channels: vec![json!({"id": "a", "sid": 1}), json!({"id": "b", "sid": 1})], events: vec![], voice: HashMap::new(), vsince: HashMap::new(), flags: HashMap::new(), online: HashMap::new(), status: HashMap::new(), next: 10 };
        let (out, lo) = recent(&s, "x");
        let ids: Vec<u64> = out.iter().map(|m| serde_json::from_str::<Value>(m).unwrap()["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, vec![0, 2, 4, 5, 6, 7, 9], "newest 3 of each chat (a: 2,4,6 since 8 is deleted; b: 5,7,9) + pinned 0, oldest first");
        assert_eq!(lo["a"], 2); assert_eq!(lo["b"], 5);
        let h = |v: Value| -> Value { serde_json::from_str(&history(&s, "x", &v).unwrap().body).unwrap() };
        let r = h(json!({"channel": "a", "before": 2, "limit": 5})); assert_eq!(r["msgs"].as_array().unwrap().len(), 1); assert!(r["lo"].is_null(), "reached the beginning");
        let r = h(json!({"channel": "b", "before": 5, "limit": 1})); assert_eq!(r["msgs"][0]["id"], 3); assert_eq!(r["lo"], 3);
        let r = h(json!({"channel": "b", "before": 5, "until": 0})); assert_eq!(r["msgs"].as_array().unwrap().len(), 2); assert!(r["lo"].is_null());
        std::env::remove_var("CHATCORD_PAGE");
    }
    #[test] fn pubkeys() {
        let ok = json!({"kty": "EC", "crv": "P-256", "x": "a".repeat(43), "y": "b".repeat(43)});
        assert!(pubkey_norm(&ok).is_some());
        assert!(pubkey_norm(&json!({"kty": "EC", "crv": "P-256", "x": "<script>", "y": "b".repeat(43)})).is_none());
        assert!(pubkey_norm(&json!({"kty": "RSA"})).is_none());
    }
    #[test] fn backup_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cc-bk-{}", rand_hex(4))); std::env::set_var("CHATCORD_BACKUP_DIR", &dir);
        let db = Connection::open_in_memory().unwrap(); db.execute_batch("CREATE TABLE users(name TEXT); INSERT INTO users VALUES('jordyk');").unwrap();
        let (tx, _) = broadcast::channel(4);
        let inner = Inner { db, log: vec![], channels: vec![], events: vec![], voice: HashMap::new(), vsince: HashMap::new(), flags: HashMap::new(), online: HashMap::new(), status: HashMap::new(), next: 0 };
        let a = App { tx, s: Arc::new(Mutex::new(inner)), lim: Arc::new(Limiter::default()) };
        backup(&a); backup(&a); // second call the same day must not fail or duplicate
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect(); assert_eq!(files.len(), 1);
        let c = Connection::open(files[0].path()).unwrap();
        assert_eq!(c.query_row("SELECT name FROM users", [], |r| r.get::<_, String>(0)).unwrap(), "jordyk");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
