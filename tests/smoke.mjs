// Server smoke test. Needs a FRESH server (it registers accounts and creates a server):
//   CHATCORD_DB=temp.db cargo run   then   node --experimental-websocket tests/smoke.mjs [http://localhost:3000]
// tests/run.ps1 does all of that for you.
const base = process.argv[2] || "http://localhost:3100", ws_ = base.replace("http", "ws");
let pass = 0, fail = 0;
const ok = (c, m) => { c ? pass++ : (fail++, console.log("FAIL:", m)); };
const sleep = ms => new Promise(r => setTimeout(r, ms));
const post = (path, body, cookie, ip) => fetch(base + path, { method: "POST", headers: { "content-type": "application/json", ...(cookie ? { cookie } : {}), ...(ip ? { "cf-connecting-ip": ip } : {}) }, body: body && JSON.stringify(body) });
const cookieOf = r => (r.headers.get("set-cookie") || "").split(";")[0]; // "cc_session=..."
async function account(name, ip) { const r = await post("/api/register", { username: name, password: "smoke-pass-" + name }, null, ip); return { r, cookie: cookieOf(r), name }; }
function open(cookie) { // resolves { msgs, send, close } after "ready" (or autherr)
  return new Promise(res => { const w = new WebSocket(ws_ + "/ws", { headers: cookie ? { cookie } : {} }), msgs = [];
    w.onmessage = e => { const m = JSON.parse(e.data); msgs.push(m); if (m.type == "ready" || m.type == "autherr") res({ msgs, send: o => w.send(JSON.stringify(o)), close: () => w.close() }) };
    w.onerror = () => res({ msgs, send() {}, close() {} }); setTimeout(() => res({ msgs, send: o => w.send(JSON.stringify(o)), close: () => w.close() }), 4000); }); }

// --- page headers
const page = await fetch(base + "/"), html = await page.text(), csp = page.headers.get("content-security-policy") || "";
const nonce = (csp.match(/'nonce-([0-9a-f]+)'/) || [])[1];
ok(nonce && html.includes(`<script nonce="${nonce}">`), "page CSP nonce matches its script tag");
ok(!csp.includes("unsafe-eval") && !/script-src[^;]*unsafe-inline/.test(csp), "script-src allows no unsafe-inline / eval");
ok(page.headers.get("x-frame-options") == "DENY" && page.headers.get("x-content-type-options") == "nosniff", "frame + sniff headers");
const n2 = ((await (await fetch(base + "/")).headers.get("content-security-policy")) || "").match(/nonce-([0-9a-f]+)/)[1]; ok(n2 != nonce, "nonce changes per request");

// --- accounts and cookies
const owner = await account("smokeowner"), bob = await account("smokebob"), carl = await account("smokecarl");
const sc = owner.r.headers.get("set-cookie") || "";
ok(owner.r.status == 200 && /HttpOnly/.test(sc) && /SameSite=Strict/.test(sc), "register sets an HttpOnly SameSite=Strict cookie");
ok(!JSON.stringify(await owner.r.clone().json().catch(() => ({}))).includes("token"), "session token is not in the response body");
ok((await post("/api/login", { username: "smokebob", password: "wrong-password" })).status == 401, "wrong password rejected");
ok((await post("/api/upload?name=a.txt", null)).status == 401, "upload without a session rejected");

// --- websocket auth
const anon = await open(null); ok(anon.msgs.some(m => m.type == "autherr"), "socket without a cookie gets autherr"); anon.close();
if (owner.r.status != 200) { console.log("ABORT: smokeowner could not register (is this a real server? The smoke test needs a fresh throwaway one)."); process.exit(2) }
const o = await open(owner.cookie), b = await open(bob.cookie), c = await open(carl.cookie);
ok(o.msgs[0]?.type == "hello" && o.msgs[0].user == "smokeowner", "socket with a cookie is logged in");

// --- servers: nobody is in one until they create or join one
const state = () => o.msgs.filter(m => m.type == "state").pop(), bstate = () => b.msgs.filter(m => m.type == "state").pop();
ok(state().servers.length == 0 && state().channels.length == 0 && state().users.join() == "smokeowner", "a new account is in no server and sees nobody");
o.send({ type: "server_new", name: "Smoke Server" }); await sleep(400);
const sj = o.msgs.find(m => m.type == "sjoined"); ok(sj && state().servers[0]?.owner == "smokeowner" && state().servers[0].code.length == 12, "creating a server joins you as its owner, with an invite code");
const G = state().channels.find(c => c.name == "general")?.id; ok(G && state().channels.some(c => c.kind == "voice"), "a new server starts with #general and a voice channel");
o.send({ type: "chan_add", sid: sj.id, kind: "text", name: "random" }); await sleep(300);
const R = state().channels.find(c => c.name == "random")?.id; ok(R, "owner adds a channel");
b.send({ channel: G, text: "intruder" }); await sleep(300);
ok(!o.msgs.some(m => m.text == "intruder") && bstate().servers.length == 0, "a non-member can't post in a server's channel");
b.send({ type: "server_join", code: "nope" }); await sleep(300); ok(b.msgs.some(m => m.type == "serr"), "a wrong invite code is refused");
b.send({ type: "server_join", code: state().servers[0].code.toUpperCase() }); await sleep(400);
ok(b.msgs.some(m => m.type == "sjoined") && bstate().channels.length >= 3 && bstate().users.includes("smokeowner"), "joining with the code gives the channels and the members");
c.send({ type: "chan_add", sid: sj.id, kind: "text", name: "hax" }); b.send({ type: "chan_add", sid: sj.id, kind: "text", name: "hax" }); await sleep(300);
ok(!state().channels.some(x => x.name == "hax"), "only the owner adds channels");
c.send({ channel: G, text: "from carl" }); await sleep(300); ok(!o.msgs.some(m => m.text == "from carl"), "an outsider can't post");

// --- owner-only and encrypted channels
b.send({ type: "chan_enc", id: G, on: true, kc: "0123456789abcdef0123456789abcdef" }); await sleep(300);
const gen = () => state().channels.find(x => x.id == G);
ok(!gen().enc, "non-owner cannot enable encryption");
o.send({ type: "chan_enc", id: G, on: true, kc: "0123456789abcdef0123456789abcdef" }); await sleep(300);
ok(gen().enc === true && gen().kh.length == 1, "owner enables encryption (key hash stored, never the key)");
o.send({ type: "chan_enc", id: G, on: true, kc: "fedcba9876543210fedcba9876543210" }); await sleep(300);
ok(gen().kh.length == 2, "rotation adds a key version");
b.send({ channel: G, text: "plaintext sneaking in" }); await sleep(300);
ok(!o.msgs.some(m => m.text == "plaintext sneaking in"), "plaintext refused in an encrypted channel");
b.send({ channel: G, text: 'e2e1:{"iv":"x","ct":"y","c":1,"v":2}' }); await sleep(300);
ok(o.msgs.some(m => m.text?.startsWith("e2e1:") && m.user == "smokebob"), "ciphertext accepted and relayed");
b.send({ channel: R, text: "hello plain channel" }); await sleep(300);
ok(o.msgs.some(m => m.text == "hello plain channel"), "normal channels still plaintext");

// --- key sharing: members can pass a key to another member, only the recipient receives, outsiders can't
o.send({ type: "ck_share", channel: G, to: "smokebob", blob: '{"iv":"a","ct":"b"}' }); await sleep(300);
ok(b.msgs.some(m => m.type == "ck" && m.list[0].from == "smokeowner") && !o.msgs.some(m => m.type == "ck"), "shared key reaches only the recipient");
c.send({ type: "ck_share", channel: G, to: "smokeowner", blob: "{}" }); await sleep(300);
ok(!o.msgs.some(m => m.type == "ck"), "a non-member cannot share keys");
o.send({ type: "ck_share", channel: G, to: "smokecarl", blob: "{}" }); await sleep(300);
ok(!c.msgs.some(m => m.type == "ck"), "keys can't be sent to a non-member");
b.send({ type: "ck_share", channel: G, to: "smokeowner", blob: "{}" }); await sleep(300);
ok(o.msgs.some(m => m.type == "ck" && m.list[0].from == "smokebob"), "a member can pass a key on to another member");
b.send({ type: "ck_get" }); await sleep(300);
ok(b.msgs.filter(m => m.type == "ck").length >= 2, "ck_get returns stored shares");

// --- paging (run.ps1 starts the server with CHATCORD_PAGE=5)
for (let i = 0; i < 12; i++) o.send({ channel: R, text: "page-msg-" + i }); await sleep(1200);
const pg = await open(owner.cookie), seen = pg.msgs.filter(m => m.channel == R && m.text?.startsWith("page-msg-")), lo = pg.msgs.find(m => m.type == "ready").lo?.[R];
ok(seen.length <= 5 && seen.at(-1)?.text == "page-msg-11" && lo, "reconnect sends only the newest page, with a cursor");
pg.send({ type: "hist", channel: R, before: lo, limit: 3 }); await sleep(400);
const h1 = pg.msgs.find(m => m.type == "hist"); ok(h1?.msgs.length == 3 && h1.msgs.at(-1).id < lo && h1.lo == h1.msgs[0].id, "hist returns the next older page");
pg.send({ type: "hist", channel: R, before: h1.lo, until: 0 }); await sleep(400);
const h2 = pg.msgs.filter(m => m.type == "hist")[1]; ok(h2 && h2.lo === null && h2.msgs[0].text.startsWith("hello") || h2?.lo === null, "until:0 reaches the beginning (no cursor left)");
pg.send({ type: "hist", channel: "dm:smokebob:smokeowner", before: 99999 }); await sleep(300);
ok(pg.msgs.filter(m => m.type == "hist").length == 2 || pg.msgs.at(-1).msgs?.length == 0, "hist cannot read someone else's chat");
pg.close();

// --- latency ping: only a timestamped ping is answered, and only to its owner
o.send({ type: "ping", t: 12345 }); b.send({ type: "ping" }); await sleep(300);
ok(o.msgs.some(m => m.type == "pong" && m.t == 12345) && !b.msgs.some(m => m.type == "pong"), "timestamped ping gets a pong, plain heartbeat doesn't");

// --- DMs are ciphertext-only (and friends-only)
b.send({ channel: "dm:smokebob:smokeowner", text: "e2e1:{}" }); await sleep(300);
ok(!o.msgs.some(m => m.channel == "dm:smokebob:smokeowner" && m.type != "hist"), "DM between non-friends refused");

// --- real client IP behind the tunnel: failures are counted per visitor, not per proxy
let limited = 0; for (let i = 0; i < 22; i++) { const r = await post("/api/login", { username: "nouser" + i, password: "x".repeat(8) }, null, "198.51.100.7"); if (r.status == 429) limited++; }
ok(limited > 0, "repeated failures from one visitor get rate limited");
ok((await post("/api/login", { username: "smokebob", password: "smoke-pass-smokebob" }, null, "198.51.100.8")).status == 200, "a different visitor behind the same proxy is not blocked");

// --- ringing: only friends can ring each other, only the other side hears it, and decline is relayed
o.send({ type: "ring", channel: "dm:smokebob:smokeowner" }); await sleep(300);
ok(!b.msgs.some(m => m.type == "ring"), "non-friends cannot ring each other");
o.send({ type: "friend_add", name: "smokebob" }); await sleep(200); b.send({ type: "friend_accept", name: "smokeowner" }); await sleep(300);
o.send({ type: "ring", channel: "dm:smokebob:smokeowner" }); await sleep(300);
ok(b.msgs.some(m => m.type == "ring" && m.from == "smokeowner") && !o.msgs.some(m => m.type == "ring"), "friends: the callee is rung, the caller is not");
b.send({ type: "unring", channel: "dm:smokebob:smokeowner", decline: true }); await sleep(300);
ok(o.msgs.some(m => m.type == "unring" && m.decline == true), "decline reaches the caller");
o.send({ type: "ring", channel: "g:999" }); await sleep(200);
ok(!b.msgs.some(m => m.type == "ring" && m.channel == "g:999"), "cannot ring a group you are not in");

// --- rename, leave, delete
b.send({ type: "server_ren", id: sj.id, name: "Hijacked" }); await sleep(300); ok(state().servers[0].name == "Smoke Server", "only the owner renames");
o.send({ type: "server_ren", id: sj.id, name: "Renamed" }); await sleep(300); ok(bstate().servers[0].name == "Renamed", "owner renames the server (members see it)");
b.send({ type: "server_icon", id: sj.id, icon: "nope" }); o.send({ type: "server_icon", id: sj.id, icon: "nope" }); await sleep(300); ok(state().servers[0].icon === "", "server icon needs the owner and a real uploaded image");
o.send({ type: "color_set", color: "#FF0000" }); b.send({ type: "color_set", color: "red" }); await sleep(300); ok(bstate().colors?.smokeowner == "#ff0000" && !bstate().colors?.smokebob, "name colours: a valid hex is saved and shown to others, junk is refused");
b.send({ type: "server_prof", id: sj.id, name: "Nope", banner: 3, desc: "x" }); await sleep(200); o.send({ type: "server_prof", id: sj.id, name: "Renamed", banner: 99, desc: "Hello there" }); await sleep(300); { const sv = bstate().servers[0]; ok(sv.desc == "Hello there" && sv.banner == 0 && sv.name == "Renamed" && sv.created > 0, "server profile: only the owner saves it, an out-of-range banner falls back, creation date is kept"); }
const oldCode = state().servers[0].code; o.send({ type: "server_code", id: sj.id }); await sleep(300); ok(state().servers[0].code != oldCode, "owner can reset the invite code");
b.send({ type: "server_kick", id: sj.id, name: "smokeowner" }); o.send({ type: "server_kick", id: sj.id, name: "smokeowner" }); await sleep(300);
ok(state().servers.length == 1 && state().servers[0].members.includes("smokeowner"), "nobody can kick the owner, and members can't kick anyone");
b.send({ type: "server_kick", id: sj.id, name: "smokeowner" }); c.send({ type: "server_kick", id: sj.id, name: "smokebob" }); await sleep(300); ok(bstate().servers.length == 1, "only the owner kicks");
o.send({ type: "server_kick", id: sj.id, name: "smokebob" }); await sleep(400);
ok(bstate().servers.length == 0 && b.msgs.filter(m => m.type == "serr").some(m => /removed/.test(m.msg)) && !state().servers[0].members.includes("smokebob"), "the owner kicks a member (who is told)");
b.send({ type: "server_join", code: state().servers[0].code }); await sleep(400); ok(bstate().servers.length == 1, "a kicked member can return with the code");
o.send({ type: "server_leave", id: sj.id }); await sleep(300); ok(state().servers.length == 1 && o.msgs.filter(m => m.type == "serr").length >= 1, "the owner can't leave their own server");
b.send({ type: "server_leave", id: sj.id }); await sleep(300); ok(bstate().servers.length == 0 && bstate().channels.length == 0, "a member can leave");
const b2 = await open(bob.cookie); ok(!b2.msgs.some(m => m.channel == R || m.channel == G), "after leaving, the old messages are no longer sent"); b2.close();
o.send({ type: "server_del", id: sj.id }); await sleep(400); ok(state().servers.length == 0 && state().channels.length == 0, "owner deletes the server");
const o2 = await open(owner.cookie); ok(!o2.msgs.some(m => m.channel == R), "a deleted server's messages are gone"); o2.close();

// --- logout kills the session
const out = await post("/api/logout", null, bob.cookie); ok(/Max-Age=0/.test(out.headers.get("set-cookie") || ""), "logout clears the cookie");
const after = await open(bob.cookie); ok(after.msgs.some(m => m.type == "autherr"), "old session no longer works after logout"); after.close();
o.close(); b.close(); c.close();
console.log(`${pass} passed, ${fail} failed`); process.exit(fail ? 1 : 0);
