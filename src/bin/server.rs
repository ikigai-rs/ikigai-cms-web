//! A WebTransport server for the CMS reading room, with a passkey relying party.
//!
//! Serves [`ikigai_cms_web::build_cms_kernel`] over WebTransport (HTTP/3 over QUIC),
//! speaking the `ikigai-wire` `Call`/`Reply` protocol. Each connection carries a
//! **ceiling** capability: it starts *public* (grants nothing — the whole graph is
//! behind the fs-read cap, so the room is gated), and a verified passkey raises it to
//! the credential's entitlement (rung 3a's `dispatch` clamp then enforces it).
//!
//! The same reading room is also served over plain **HTTP** on the page port (so vanilla htmx
//! can drive it): `/r/{iri}?args` resolves a fragment under the caller's session capability,
//! `/auth/*` runs the passkey ceremony, and a `cms_session` cookie carries the granted
//! entitlement between requests. Both faces reuse the one transport-agnostic [`Rp`], so the room
//! is passkey-gated identically over the wire and over HTTP (`dev_open` ungates the HTTP
//! face for localhost dev).
//!
//! Where the page listens is `bind` (default `127.0.0.1`), and it is checked against
//! `rp_origin` before anything starts: plain HTTP is a **secure context** only on loopback, and
//! WebAuthn only runs in a secure context, so a LAN-bound room served over plain HTTP has a
//! passkey gate that is *inoperable*. `config::check_reachable` refuses that pair rather than
//! start a room whose front door can never open; the certificate's SANs are derived from the
//! same two settings so they cannot drift from it.
//!
//! The WebAuthn ceremony binds to the *page* origin (where `navigator.credentials` runs, default
//! `http://localhost:8080`), configurable via `rp_id` / `rp_origin`; the
//! `{Passkey → scopes}` store persists through the OS keystore (macOS Keychain via
//! `ikigai-secret`), not a plaintext file.
//!
//! **The anonymous door is time-budgeted** (ledger #964). The room serves `urn:sparql:*` to callers
//! with no signed-in session, over both faces, so one request could pin a core for minutes. Every
//! such request is stamped with `budget=` [`config::CmsConfig::anonymous_sparql_budget`]
//! milliseconds (default 1 s) before it reaches the kernel — see [`stamp_anonymous_budget`].
//! And it **styles only with the room's own stylesheets** (ledger #1039): an anonymous
//! `urn:xslt:transform` whose `stylesheet` is not `urn:cms:style:{name}` is refused as `Denied`
//! before it reaches the XSLT engine — see [`refuse_anonymous_stylesheet`].
//!
//! [`config::CmsConfig::anonymous_sparql_budget`]: ikigai_cms_web::config::CmsConfig::anonymous_sparql_budget
//!
//! Run: `cargo run --features server --bin cms-server` — configured by
//! `cms.toml` in the ikigai config home + CLI flags (`--help` lists them); no env vars.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use ikigai_core::{
    ArgRef, Capability, Clock, Iri, IssueContext, Kernel, ReprType, Representation, Request,
    SystemClock, Verb,
};
use ikigai_fn::html::{attr, html_text};
use ikigai_resolve::{CacheStatus, Resolver};
use ikigai_wire::{decode, encode, Call, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use webauthn_rs::prelude::{PasskeyAuthentication, PasskeyRegistration};
use wtransport::endpoint::IncomingSession;
use wtransport::{Endpoint, Identity, ServerConfig};

use ikigai_cms_web::maintenance::PassAuthority;
use ikigai_cms_web::session::{Recent, RecentLog, Rp};

/// Largest `Call` we'll read off a stream — a guard against a runaway client.
const MAX_CALL: usize = 8 * 1024 * 1024;

/// How long the page face waits for one whole HTTP request (head and body) before it drops the
/// connection. A deadline on the request, not a timeout per read: a visitor trickling a byte at a
/// time must not hold a task and a descriptor open for as long as they like (see
/// `a_trickled_request_is_cut_off_at_the_read_deadline`).
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(10);

/// How long the page face spends writing one response before it drops the connection: the same
/// bound as the read, for the same reason. A visitor who asks for a large response and never reads
/// it stalls the write on full socket buffers, and without a deadline that write waits as long as
/// TCP keeps the zero window open (see `a_response_nobody_reads_is_cut_off_at_the_write_deadline`).
const RESPONSE_WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// The most signed-out sessions the HTTP session table holds. Anyone can mint one
/// (`/auth/login/start` without a cookie), so past this the oldest is evicted (see
/// `signed_out_sessions_are_capped_and_signed_in_ones_survive`).
const MAX_ANONYMOUS_SESSIONS: usize = 256;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Configuration = cms.toml in the ikigai config home + CLI flags (flags win); no env vars.
    let cfg = match ikigai_cms_web::config::load(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    // The WebTransport wire port — internal; the page reads it from cert.json.
    let port = cfg.wire_port;
    let src_dir = cfg.src_dir.clone();
    // The reading-room PAGE port — cms-server serves `dist/` here itself (no separate
    // static server). This is the URL you open in the browser.
    let page_port = cfg.page_port;

    // The entitlement a verified passkey is granted: read the CMS source jail (the whole
    // room's chain bottoms out in this fs read). The presentations dir is appended once
    // resolved (below), so decks — read through `urn:cms:deck:*` — are cap-gated too.
    let mut entitlement = vec![format!("urn:cap:fs:read:{}", src_dir.display())];

    // The relying party. rp_id + page origin default to local dev; the passkey store
    // persists through the OS keystore (macOS Keychain), not a plaintext file, unless
    // `keystore_dir` names a scratch directory (ledger #1684): then the Keychain is never
    // constructed, by this or the maintenance kernel. The origin defaults to the page we
    // serve — same host+port — so it cannot drift from the URL you actually open (the #1
    // sign-in failure). Override only for a non-localhost deployment.
    let rp_id = cfg.rp_id.clone();
    let rp_origin = cfg.rp_origin.clone();
    let keystore = cfg.keystore();
    let rp = Arc::new(Rp::new(&rp_id, &rp_origin, Arc::clone(&keystore))?);

    // The WebTransport certificate's SANs FOLLOW THE BIND. The browser dials the wire by the
    // host the page came from; a cert that doesn't name it is rejected, and that failure shows
    // up in the browser console nowhere near the config line that caused it. Derived, so the
    // two cannot drift — with the default bind this is the same `["localhost","127.0.0.1","::1"]`
    // that used to be written here.
    let cert_sans = cfg.cert_sans();
    let identity = Identity::self_signed(&cert_sans)?;
    let cert_hash = identity.certificate_chain().as_slice()[0].hash();
    let hash_hex: String = cert_hash
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    // The URL to open is the RP origin: for the loopback default that is
    // `http://localhost:{page_port}`, and behind a TLS proxy it is the proxy's origin — either
    // way it is the origin the passkey ceremony is bound to, so it cannot drift from the page.
    println!(
        "ikigai reading room  →  {rp_origin}   (open this in Chrome/Edge)   [bind {}]",
        cfg.bind
    );
    println!("  (webtransport on port {port} — internal; the page connects there)");
    if let Some(note) = cfg.exposure_note() {
        println!("{note}");
    }
    println!("source jail: {}", src_dir.display());
    println!(
        "relying party: {rp_origin} (rp_id {rp_id}){}",
        if rp.is_enrolled() {
            ""
        } else {
            "  — no passkey enrolled yet; register one from the page"
        }
    );
    println!("passkey store: {}", cfg.keystore_label());
    println!("cert sha-256: {hash_hex}  (SANs: {})", cert_sans.join(", "));
    // Write the cert hash where the page can fetch it, so no one pastes `#cert=` by hand.
    // The static server serving `dist/` serves this too; the page reads `cert.json` on
    // load and connects automatically. `#cert=` in the URL still overrides it.
    let dist = cfg.dist.clone();
    // `host` tells the page where to dial the wire. It is `127.0.0.1` for the loopback default
    // (the literal the page used to hard-code); it is omitted when the page is reached at some
    // other name — behind a proxy, or on a bind that names no single address — and the page
    // then dials its own hostname. Without this the SANs above could name the right host while
    // the page still dialed 127.0.0.1.
    let cert_json =
        serde_json::json!({ "cert": hash_hex, "port": port, "host": cfg.wire_dial_host() })
            .to_string();
    match std::fs::write(dist.join("cert.json"), cert_json) {
        Ok(()) => println!(
            "wrote {}/cert.json — open the page (served from dist/) and it connects automatically",
            dist.display()
        ),
        Err(e) => println!(
            "note: couldn't write {}/cert.json ({e}); open the page with #cert={hash_hex}",
            dist.display()
        ),
    }

    // The Zotero library (books): config `zotero` overrides; else the default location if
    // it exists — otherwise the graph is bookmarks-only.
    let zotero: Option<PathBuf> = cfg.zotero.clone();
    println!(
        "zotero library: {}",
        zotero
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none — bookmarks only)".to_string())
    );

    // Lectern presentations (decks): config `presentations` overrides the root; else the
    // default repo if it exists. `deck_base` is the base URL a static server exposes that
    // tree at, so a presentation card's link opens the built deck; default
    // `http://localhost:8000` (serve the decks with e.g. `python3 -m http.server 8000` in
    // the presentations dir). An empty `deck_base` means file:// links.
    let presentations = cfg
        .presentations
        .clone()
        .map(|root| ikigai_cms_web::Presentations {
            root,
            base_url: cfg.deck_base.clone(),
        });
    println!(
        "presentations: {}",
        presentations
            .as_ref()
            .map(|p| format!(
                "{} → {}",
                p.root.display(),
                p.base_url.as_deref().unwrap_or("file:// links")
            ))
            .unwrap_or_else(|| "(none)".to_string())
    );

    if let Some(cfg) = &presentations {
        entitlement.push(format!("urn:cap:fs:read:{}", cfg.root.display()));
    }
    let entitlement = Arc::new(entitlement);

    // The bookmarks org file, as a sub-path relative to the source jail (`src_dir`).
    // Config `bookmarks` overrides it; unset uses the built-in default (pinboard-bookmarks.org).
    let bookmarks = cfg.bookmarks.clone();
    println!(
        "bookmarks: {}",
        bookmarks
            .as_deref()
            .unwrap_or("(default: old-org/pinboard-bookmarks.org)")
    );

    // Rekey the tag overlays onto durable Zotero identities before serving a single request, so a
    // promote arriving in the first second writes the same key the store already uses. Idempotent
    // and silent when there is nothing to move; a refusal leaves the files untouched and is worth
    // seeing, but is not a reason to refuse to serve the room.
    match cfg.tags.migrate_to_durable_keys() {
        Ok(report) => println!("{}", report.summary()),
        Err(refused) => eprintln!("{refused}"),
    }

    // Cloned for the optional maintenance kernel (below), before the serving kernel consumes them.
    let src_dir_maint = src_dir.clone();
    let bookmarks_maint = bookmarks.clone();
    let zotero_maint = zotero.clone();
    let decks_root = presentations.as_ref().map(|p| p.root.clone());
    let kernel = Arc::new(ikigai_cms_web::build_cms_kernel_with(
        src_dir,
        zotero,
        presentations,
        bookmarks,
        cfg.tags.clone(),
        cfg.linkstatus.clone(),
    ));
    // The watch over the decks root: the deck listing and the deck files are cached under
    // threads, and this is what cuts them, so a new deck or a `lectern build` reaches the room
    // without a restart (ledger #286). A watch that cannot start is said, not fatal: the room
    // serves correctly, only stale.
    if let Some(root) = &decks_root {
        match ikigai_cms_web::DeckWatch::spawn(Arc::clone(&kernel), root) {
            Ok(()) => println!("presentations watch: {}", root.display()),
            Err(e) => eprintln!(
                "presentations watch: OFF ({e}); a new or rebuilt deck needs a restart to appear"
            ),
        }
    }
    // The recency trail, shared across connections and keyed per passkey identity.
    let recent = Arc::new(RecentLog::default());

    // The HTTP session table: the passkey ceremony + cookie sessions for the HTTP face, so the
    // room is passkey-gated over HTTP just as it is over the wire (both reuse the same `rp`).
    let http_auth = Arc::new(HttpAuth::default());

    // Serve the reading-room page (dist/), an HTTP resolve face (`/r/{iri}`), AND the passkey
    // ceremony (`/auth/*`) ourselves — no separate `python3 -m http.server`, the same resolution
    // the wire does, over plain HTTP (so vanilla htmx can drive it). A finished login grants the
    // session the room entitlement; unauthenticated requests resolve public (the gated graph →
    // nothing). `dev_open` elevates the HTTP face to the full entitlement without login
    // (localhost dev only); the wire stays passkey-gated regardless. Default off.
    let dev_open = cfg.dev_open;
    // What a signed-out caller's SPARQL may cost, on both faces (ledger #964).
    let anonymous_budget = cfg.anonymous_sparql_budget;
    println!(
        "anonymous SPARQL budget: {} ms (anonymous_sparql_budget_ms)",
        anonymous_budget.as_millis()
    );
    if dev_open {
        println!("HTTP resolve face: /r/{{iri}} — DEV-OPEN (ungated; localhost only)");
    }
    // The origin the page face answers for: a request naming any other Host, or carrying a
    // foreign Origin, is refused before it is routed (DNS rebinding; cross-site POSTs).
    let page_origin = Arc::new(PageOrigin::parse(&rp_origin)?);
    tokio::spawn(serve_http(
        dist,
        SocketAddr::new(cfg.bind, page_port),
        Arc::clone(&kernel),
        Arc::clone(&rp),
        Arc::clone(&http_auth),
        Arc::clone(&recent),
        Arc::clone(&entitlement),
        page_origin,
        // One set of security headers for the process: the policy names the wire's port and
        // hashes the views' styles, neither of which changes while the server runs.
        Arc::from(ikigai_cms_web::csp::headers(port)),
        dev_open,
        anonymous_budget,
    ));

    // Optionally run the maintenance passes on recurring `urn:time` jobs, each default-off:
    // `linkcheck` → `urn:cms:linkcheck`, `tagsuggest` → `urn:cms:tag-suggest` (which itself
    // no-ops unless the local LLM is up). Both share one maintenance kernel (CMS graph + outbound
    // HTTP + LLM); the timer fires each daily, and we fire once on startup in the background so a
    // fresh start doesn't wait a day. The registry is held for the process lifetime (the accept loop
    // below never returns), which keeps its timer thread alive.
    let linkcheck_on = cfg.linkcheck;
    let tagsuggest_on = cfg.tagsuggest;
    let _maint_registry = if linkcheck_on || tagsuggest_on {
        // A pass was asked for, so it must know where to reconcile. No configured path and no
        // data home ⇒ nowhere: stop, rather than serve a room whose status cache is written to
        // whatever directory the server was launched from.
        let Some(status_path) = cfg
            .linkstatus
            .clone()
            .or_else(ikigai_cms_web::maintenance::default_status_path)
        else {
            eprintln!("HOME is not set");
            std::process::exit(2);
        };
        // Fail loud: a maintenance pass was asked for, so a bad llm.json or an unknown
        // llm_provider must stop the server, never silently run the wrong model.
        let (maint, authority) = match ikigai_cms_web::maintenance::build_maintenance(
            src_dir_maint,
            zotero_maint,
            bookmarks_maint,
            status_path,
            cfg.tags.clone(),
            cfg.llm_provider.clone(),
            Arc::clone(&keystore),
        ) {
            Ok(m) => (Arc::new(m.kernel), m.authority),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        };
        // The registry reads time through the host's clock rather than a monotonic Instant, so
        // it takes one explicitly. This is a native host: the same `SystemClock` the kernel runs
        // on. (Only job *staleness* is measured on it — the schedule itself is the backend's.)
        let registry = ikigai_time::JobRegistry::new(
            Arc::new(ikigai_time::ThreadTimer),
            Arc::new(SystemClock),
        )
        .with_capability(Capability::root());
        registry.set_resolver(Arc::clone(&maint) as Arc<dyn Resolver>);
        if linkcheck_on {
            println!("link-check: enabled (daily)");
        }
        if tagsuggest_on {
            println!("tag-suggest: enabled (daily); runs only when the local LLM is up");
        }
        for pass in scheduled_passes(&authority, linkcheck_on, tagsuggest_on) {
            let label = pass.label;
            match schedule_pass(&registry, &pass) {
                Ok(id) => println!("{label}: scheduled daily (job {id})"),
                Err(e) => eprintln!("{label}: schedule failed: {e}"),
            }
            // The async startup resolve (no block_on), so a pass's fan-out parks. Under the SAME
            // capability the job fires under, so the scheduled pass and the immediate one cannot
            // diverge.
            let maint = Arc::clone(&maint);
            tokio::spawn(async move {
                let req = Request::new(Verb::Source, Iri::parse(pass.iri).expect("valid IRI"));
                match maint.issue_as_async(req, &pass.capability).await {
                    Ok((r, _)) => {
                        println!("{label} (startup): {}", String::from_utf8_lossy(&r.bytes))
                    }
                    Err(e) => eprintln!("{label} (startup): {e}"),
                }
            });
        }
        Some(registry)
    } else {
        None
    };

    // The WebTransport wire binds every interface (`with_bind_default` = `[::]` dual-stack),
    // deliberately NOT following `bind`. The page face is the one that may sit behind a proxy;
    // QUIC cannot be proxied by an HTTP terminator or carried by `ssh -L`, so the browser dials
    // the wire directly and the socket has to be reachable from wherever the page is. Its own
    // gate is not the bind: a client needs the cert hash (served by the page face) *and* a
    // passkey. Narrowing this to `bind` would break the proxied deployment, so it is a separate
    // decision from the page's bind rather than the same one.
    let config = ServerConfig::builder()
        .with_bind_default(port)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(3)))
        .build();
    let server = Endpoint::server(config)?;

    loop {
        let incoming = server.accept().await;
        let kernel = Arc::clone(&kernel);
        let rp = Arc::clone(&rp);
        let http_auth = Arc::clone(&http_auth);
        let entitlement = Arc::clone(&entitlement);
        let recent = Arc::clone(&recent);
        tokio::spawn(async move {
            let served = serve(
                incoming,
                kernel,
                rp,
                http_auth,
                entitlement,
                recent,
                anonymous_budget,
            );
            if let Err(e) = served.await {
                eprintln!("session ended: {e}");
            }
        });
    }
}

/// One HTTP session, keyed by the `cms_session` cookie. It starts unauthenticated — it may
/// hold only an in-flight passkey ceremony — and a finished login fills in `scopes` (the
/// granted entitlement the room resolves under) and the `principal` the recency trail is keyed
/// to. In memory only: a server restart clears every session (re-login), which suits a
/// short-lived single-user room. The HTTP analogue of the wire's per-connection [`Session`].
#[derive(Default)]
struct HttpSession {
    scopes: Option<Vec<String>>,
    principal: Option<String>,
    pending: Option<Pending>,
    /// A bearer token the page can read (unlike the HttpOnly cookie) and present over the wire
    /// (`urn:auth:resume`) to raise a WebTransport connection to this session's capability — so
    /// one HTTP login covers both transports. Minted lazily on `status` once authenticated.
    wire_token: Option<String>,
    /// When this session was minted, in mint order: the oldest signed-out session is the one
    /// evicted at `MAX_ANONYMOUS_SESSIONS`.
    minted: u64,
}

/// A WebAuthn ceremony held between its `start` and `finish` HTTP requests (the wire holds the
/// equivalent on the connection; HTTP is stateless, so it lives in the session table instead).
enum Pending {
    Login(PasskeyAuthentication),
    Register(PasskeyRegistration),
}

/// The HTTP session table: `cms_session` cookie → [`HttpSession`]. A single-user reading room,
/// so lock contention is nil; the mutex is held only for the brief lookup/mutate, never across
/// a resolve or socket I/O.
#[derive(Default)]
struct HttpAuth {
    sessions: Mutex<HashMap<String, HttpSession>>,
}

/// What we need off a request line + headers: the method, the target, the cookie jar, the body
/// length, and the `Host` and `Origin` the request claims. Everything else is ignored.
struct ReqHead {
    method: String,
    target: String,
    cookies: HashMap<String, String>,
    content_length: usize,
    /// The `Host` header, if sent: checked against the page origin (DNS rebinding).
    host: Option<String>,
    /// The `Origin` header, if sent: must name the same origin as `Host` (cross-site requests).
    origin: Option<String>,
}

/// Parse the request head (everything before the blank line) into a [`ReqHead`]. Header names
/// are matched case-insensitively; only `Cookie`, `Content-Length`, `Host` and `Origin` are read.
fn parse_head(head: &str) -> ReqHead {
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut cookies = HashMap::new();
    let mut content_length = 0usize;
    let (mut host, mut origin) = (None, None);
    for line in lines {
        if let Some(v) = header_val(line, "cookie") {
            for kv in v.split(';') {
                if let Some((k, val)) = kv.trim().split_once('=') {
                    cookies.insert(k.trim().to_string(), val.trim().to_string());
                }
            }
        } else if let Some(v) = header_val(line, "content-length") {
            content_length = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = header_val(line, "host") {
            host = Some(v.to_string());
        } else if let Some(v) = header_val(line, "origin") {
            origin = Some(v.to_string());
        }
    }
    ReqHead {
        method,
        target,
        cookies,
        content_length,
        host,
        origin,
    }
}

/// The origin the page face is served at (`rp_origin`), and the one question it answers: may a
/// request claiming this `Host` and this `Origin` be served?
///
/// - **Host** must name the configured origin's host and port. When that origin is a loopback
///   one, any loopback name on any port is admitted as well: an ssh tunnel may remap the port,
///   and DNS rebinding — the attack this check exists for — can only ever put the ATTACKER'S
///   name in `Host`, never `localhost` or `127.0.0.1`. A request with no `Host` is refused
///   (HTTP/1.1 requires one, and every browser sends it).
/// - **Origin**, when a browser sends one, must be the very origin `Host` names: a page on
///   another origin — another port on localhost included, which `SameSite` counts as the same
///   site — cannot POST into the room. A request without `Origin` (a navigation, curl) passes;
///   the session cookie's `SameSite=Strict` already keeps it out of cross-site requests.
struct PageOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
    loopback: bool,
}

impl PageOrigin {
    fn parse(rp_origin: &str) -> Result<Self, String> {
        let url = url::Url::parse(rp_origin).map_err(|e| format!("bad rp_origin: {e}"))?;
        let host = url
            .host_str()
            .ok_or_else(|| format!("rp_origin {rp_origin} names no host"))?
            .to_ascii_lowercase();
        Ok(PageOrigin {
            loopback: is_loopback_name(&host),
            port: url.port_or_known_default(),
            scheme: url.scheme().to_string(),
            host,
        })
    }

    /// `(host, port)` of an authority (`Host` header form), read with `scheme`'s default port.
    fn authority(scheme: &str, authority: &str) -> Option<(String, Option<u16>)> {
        if authority.is_empty()
            || authority
                .chars()
                .any(|c| c.is_whitespace() || "/?#@\\".contains(c))
        {
            return None;
        }
        let url = url::Url::parse(&format!("{scheme}://{authority}")).ok()?;
        Some((
            url.host_str()?.to_ascii_lowercase(),
            url.port_or_known_default(),
        ))
    }

    fn admits(&self, host: Option<&str>, origin: Option<&str>) -> bool {
        let Some(host) = host else { return false };
        let Some((name, port)) = Self::authority(&self.scheme, host) else {
            return false;
        };
        let named =
            (name == self.host && port == self.port) || (self.loopback && is_loopback_name(&name));
        if !named {
            return false;
        }
        let Some(origin) = origin else { return true };
        let Ok(url) = url::Url::parse(origin) else {
            return false;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        Self::authority(url.scheme(), host)
            == url
                .host_str()
                .map(|h| (h.to_ascii_lowercase(), url.port_or_known_default()))
    }
}

/// `localhost`, `*.localhost`, or a loopback IP literal (bracketed or not).
fn is_loopback_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    h.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// The value of header `name` on `line` (`Name: value`), or `None` if it's a different header.
fn header_val<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (k, v) = line.split_once(':')?;
    k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
}

/// The capability a `/r/` request resolves under, plus the principal to attribute its recency
/// to. An authenticated session grants its stored scopes; otherwise the room is public (empty
/// cap → the gated graph resolves to nothing), unless `dev_open` elevates localhost dev to the
/// full entitlement. The lock is released before the caller resolves.
fn session_cap(
    auth: &HttpAuth,
    sid: Option<&str>,
    entitlement: &[String],
    dev_open: bool,
) -> (Capability, Option<String>) {
    if let Some(sid) = sid {
        let sessions = auth.sessions.lock().unwrap();
        if let Some(sess) = sessions.get(sid) {
            if let Some(scopes) = &sess.scopes {
                return (Capability::scoped(scopes.clone()), sess.principal.clone());
            }
        }
    }
    if dev_open {
        (Capability::scoped(entitlement.to_vec()), None)
    } else {
        (Capability::scoped(Vec::<String>::new()), None)
    }
}

/// The `Set-Cookie` value for the session cookie. `HttpOnly` (no JS access) + `SameSite=Strict`
/// (only same-origin requests carry it). No `Secure` — the room is served over `http://localhost`
/// (a secure context, but not HTTPS); add `Secure` once it moves behind TLS/WebTransport.
fn session_cookie(id: &str) -> String {
    format!("cms_session={id}; Path=/; HttpOnly; SameSite=Strict")
}

/// The passkey ceremony over HTTP: `POST /auth/{login,register}/{start,finish}`, `POST
/// /auth/logout`, `GET /auth/status`. Reuses the transport-agnostic [`Rp`] (same verifier, same
/// Touch-ID enroll gate as the wire). The in-flight ceremony state lives in the session table,
/// keyed by the `cms_session` cookie minted on `start`; a finished login stores the granted
/// entitlement there. Returns `(status, content-type, body, Set-Cookie?)`.
#[allow(clippy::too_many_arguments)]
fn http_auth(
    route: &str,
    method: &str,
    body: &[u8],
    sid: Option<&str>,
    rp: &Rp,
    auth: &HttpAuth,
    entitlement: &[String],
    dev_open: bool,
) -> (&'static str, &'static str, Vec<u8>, Option<String>) {
    let json = "application/json; charset=utf-8";
    let err = |m: &str| {
        (
            "200 OK",
            json,
            serde_json::json!({ "error": m }).to_string().into_bytes(),
            None,
        )
    };
    // `status` is a GET; every other auth route is a POST.
    if route == "status" {
        // Mint the wire token lazily the first time an authenticated session asks its status,
        // so the page can bring the WebTransport connection up to the same capability.
        let (authed, principal, wire_token) = match sid {
            Some(sid) => {
                let mut sessions = auth.sessions.lock().unwrap();
                match sessions.get_mut(sid) {
                    Some(s) if s.scopes.is_some() => {
                        if s.wire_token.is_none() {
                            s.wire_token = Some(Uuid::new_v4().to_string());
                        }
                        (true, s.principal.clone(), s.wire_token.clone())
                    }
                    _ => (false, None, None),
                }
            }
            None => (false, None, None),
        };
        let body = serde_json::json!({
            "authenticated": authed,
            "principal": principal,
            "enrolled": rp.is_enrolled(),
            "dev_open": dev_open,
            "wire_token": wire_token,
        });
        return ("200 OK", json, body.to_string().into_bytes(), None);
    }
    if method != "POST" {
        return ("405 Method Not Allowed", json, b"{}".to_vec(), None);
    }
    match route {
        "login/start" => match rp.login_start() {
            Ok((challenge, state)) => {
                let (id, set) = ensure_session(auth, sid);
                auth.sessions.lock().unwrap().get_mut(&id).unwrap().pending =
                    Some(Pending::Login(state));
                ("200 OK", json, challenge.into_bytes(), set)
            }
            Err(e) => err(&e),
        },
        "login/finish" => {
            let Some(sid) = sid else {
                return err("no session");
            };
            let state = {
                let mut sessions = auth.sessions.lock().unwrap();
                match sessions.get_mut(sid).and_then(|s| s.pending.take()) {
                    Some(Pending::Login(state)) => state,
                    other => {
                        // put a non-login pending back so a concurrent register isn't lost
                        if let (Some(s), Some(p)) = (sessions.get_mut(sid), other) {
                            s.pending = Some(p);
                        }
                        return err("no login in progress");
                    }
                }
            };
            match rp.login_finish(body, &state) {
                // Grant the CURRENT server entitlement (not the scopes frozen at registration):
                // the room-wide grant grows as sources are added, and this is a single-user room.
                Ok((_stored, principal)) => {
                    let cookie = sign_in(auth, sid, entitlement.to_vec(), principal);
                    ("200 OK", json, br#"{"ok":true}"#.to_vec(), cookie)
                }
                Err(e) => err(&e),
            }
        }
        "register/start" => {
            if rp.is_enrolled() {
                return err("registration closed: a passkey is already enrolled");
            }
            let name = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| v["name"].as_str().map(str::to_string))
                .unwrap_or_else(|| "ikigai".to_string());
            match rp.register_start(&name) {
                Ok((challenge, state)) => {
                    let (id, set) = ensure_session(auth, sid);
                    auth.sessions.lock().unwrap().get_mut(&id).unwrap().pending =
                        Some(Pending::Register(state));
                    ("200 OK", json, challenge.into_bytes(), set)
                }
                Err(e) => err(&e),
            }
        }
        "register/finish" => {
            if rp.is_enrolled() {
                return err("registration closed");
            }
            let Some(sid) = sid else {
                return err("no session");
            };
            let state = {
                let mut sessions = auth.sessions.lock().unwrap();
                match sessions.get_mut(sid).and_then(|s| s.pending.take()) {
                    Some(Pending::Register(state)) => state,
                    other => {
                        if let (Some(s), Some(p)) = (sessions.get_mut(sid), other) {
                            s.pending = Some(p);
                        }
                        return err("no registration in progress");
                    }
                }
            };
            // Touch-ID gate lives inside register_finish (someone must be at the server box).
            match rp.register_finish(body, &state, entitlement.to_vec()) {
                Ok(()) => ("200 OK", json, br#"{"ok":true}"#.to_vec(), None),
                Err(e) => err(&e),
            }
        }
        "logout" => {
            if let Some(sid) = sid {
                auth.sessions.lock().unwrap().remove(sid);
            }
            // Expire the cookie (Max-Age=0) so the browser drops it.
            (
                "200 OK",
                json,
                br#"{"ok":true}"#.to_vec(),
                Some("cms_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0".to_string()),
            )
        }
        other => err(&format!("unknown auth route `{other}`")),
    }
}

/// Sign the session `sid` in with `scopes` as `principal`, under a FRESH id: the old id is
/// forgotten and the new one is returned as the `Set-Cookie` to send. The id a ceremony starts
/// under is handed to anyone who asks, so it must never be the one that ends up signed in
/// (session fixation: a page on another localhost port can set a `localhost` cookie, since
/// cookies ignore the port). `None` when `sid` names no session.
fn sign_in(auth: &HttpAuth, sid: &str, scopes: Vec<String>, principal: String) -> Option<String> {
    let mut sessions = auth.sessions.lock().unwrap();
    let mut session = sessions.remove(sid)?;
    session.scopes = Some(scopes);
    session.principal = Some(principal);
    session.pending = None;
    session.wire_token = None;
    let id = Uuid::new_v4().to_string();
    sessions.insert(id.clone(), session);
    Some(session_cookie(&id))
}

/// Look up the session for `sid`, or mint a fresh one. Returns its id and, when newly minted, a
/// `Set-Cookie` to send so the browser carries it on the follow-up `finish` request.
fn ensure_session(auth: &HttpAuth, sid: Option<&str>) -> (String, Option<String>) {
    let mut sessions = auth.sessions.lock().unwrap();
    if let Some(sid) = sid {
        if sessions.contains_key(sid) {
            return (sid.to_string(), None);
        }
    }
    // Make room: evict the oldest signed-out sessions (an in-flight ceremony at most; a
    // signed-in session is never evicted) so the table stays bounded however many are minted.
    loop {
        let signed_out = sessions.iter().filter(|(_, s)| s.scopes.is_none());
        if signed_out.clone().count() < MAX_ANONYMOUS_SESSIONS {
            break;
        }
        let Some(oldest) = signed_out
            .min_by_key(|(_, s)| s.minted)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        sessions.remove(&oldest);
    }
    static MINTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = Uuid::new_v4().to_string();
    let session = HttpSession {
        minted: MINTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ..HttpSession::default()
    };
    sessions.insert(id.clone(), session);
    let cookie = session_cookie(&id);
    (id, Some(cookie))
}

/// One maintenance pass the server runs on a daily `urn:time` job.
struct ScheduledPass {
    /// The pass resource (`urn:cms:linkcheck`, `urn:cms:tag-suggest`).
    iri: &'static str,
    /// What the log calls it.
    label: &'static str,
    /// The authority the job fires under, and the startup run with it ([`PassAuthority`]).
    capability: Capability,
}

/// The passes `cms.toml` turned on, each with the authority it runs under.
fn scheduled_passes(
    authority: &PassAuthority,
    linkcheck_on: bool,
    tagsuggest_on: bool,
) -> Vec<ScheduledPass> {
    let mut passes = Vec::new();
    if linkcheck_on {
        passes.push(ScheduledPass {
            iri: "urn:cms:linkcheck",
            label: "link-check",
            capability: authority.link_check.clone(),
        });
    }
    if tagsuggest_on {
        passes.push(ScheduledPass {
            iri: "urn:cms:tag-suggest",
            label: "tag-suggest",
            capability: authority.tag_suggest.clone(),
        });
    }
    passes
}

/// How long one run of a scheduled pass may take, in awake time. ikigai-time (by 0.10.0, reached
/// in the core 0.5 cascade) bounds every job attempt, by default at 60 s
/// (`ikigai_time::DEFAULT_JOB_TIMEOUT`): past it the run is recorded as a `Timeout` failure, its
/// result dropped, and the next tick refused while it still runs. A link-check pass over the
/// library is four checks at a time with a 10 s backoff retry, and tag suggestion spaces its Open
/// Library asks, so a whole pass runs for many minutes: under the default, every run would read
/// as failed. Twelve hours is half the daily cadence: a pass that is still running then is stuck.
pub(crate) const PASS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);

/// Schedule `pass` daily and persistent (a blanket cancel-all leaves it), under its own
/// capability: ikigai-time 0.4 makes a job's authority a required argument (ledger #79). Each
/// run may take up to [`PASS_TIMEOUT`].
fn schedule_pass(registry: &ikigai_time::JobRegistry, pass: &ScheduledPass) -> Result<u64, String> {
    let daily = ikigai_time::parse_schedule("24h")?;
    registry.schedule_persistent_with_timeout(
        pass.iri.into(),
        Verb::Source,
        daily,
        true,
        pass.capability.clone(),
        PASS_TIMEOUT,
    )
}

/// Serve the reading room over plain HTTP on `addr` — replacing the separate
/// `python3 -m http.server`. Routes: `/r/{iri}?args` resolves a resource to its fragment under
/// the caller's session capability (the same `resolve()` the wire does — so vanilla htmx can
/// drive the room over HTTP); `/auth/*` runs the passkey ceremony; everything else is a static
/// file from `dist/`. One request per connection (`Connection: close`).
///
/// `addr` comes from `bind` (default `127.0.0.1`). Plain HTTP is only a secure context on
/// loopback, and WebAuthn only runs in one, so a wider bind is legal only behind a TLS
/// terminator — `config::check_reachable` refuses the rest before we ever get here.
#[allow(clippy::too_many_arguments)]
async fn serve_http(
    dist: PathBuf,
    addr: SocketAddr,
    kernel: Arc<Kernel>,
    rp: Arc<Rp>,
    auth: Arc<HttpAuth>,
    recent: Arc<RecentLog>,
    entitlement: Arc<Vec<String>>,
    page_origin: Arc<PageOrigin>,
    security: Arc<str>,
    dev_open: bool,
    anonymous_budget: Duration,
) {
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("reading-room server: cannot bind {addr}: {e}");
            eprintln!(
                "  (is the port already in use? set page_port in cms.toml, or --page-port;\n   \
                 is the address one of this host's? set bind, or --bind)"
            );
            return;
        }
    };
    let error = ikigai_cms_web::accept::serve_until_error(&listener, |sock| {
        let dist = dist.clone();
        let kernel = Arc::clone(&kernel);
        let rp = Arc::clone(&rp);
        let auth = Arc::clone(&auth);
        let recent = Arc::clone(&recent);
        let entitlement = Arc::clone(&entitlement);
        let page_origin = Arc::clone(&page_origin);
        let security = Arc::clone(&security);
        tokio::spawn(async move {
            let _ = handle_http(
                sock,
                &dist,
                &kernel,
                &rp,
                &auth,
                &recent,
                &entitlement,
                &page_origin,
                &security,
                dev_open,
                anonymous_budget,
            )
            .await;
        });
    })
    .await;
    // The listener itself is gone (`accept::Fault::Fatal`): the page face cannot serve again, and
    // a room whose page is dead while its wire stays up looks alive to every check but the one
    // that matters. End the process so the supervisor (launchd's KeepAlive) starts a fresh one.
    eprintln!("reading-room server: the page listener on {addr} failed ({error}); exiting");
    std::process::exit(1);
}

/// Read one request off `sock`: its head, then its body up to `Content-Length` (at most 256 KiB).
/// `None` when the peer closes before the head ends or the head passes 64 KiB.
async fn read_request(sock: &mut TcpStream) -> std::io::Result<Option<(ReqHead, Vec<u8>)>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    // Read up to the end of the headers (the blank line).
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Ok(None);
        }
    };
    let req = parse_head(&String::from_utf8_lossy(&buf[..header_end]));
    // Read the body (POST) up to Content-Length.
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < req.content_length {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > 256 * 1024 {
            break;
        }
    }
    Ok(Some((req, body)))
}

/// Answer one HTTP request. `/r/{iri}?args` → a fragment resolved under the caller's session
/// capability; `/auth/*` → the passkey ceremony; anything else → a `dist/` file (or 404). One
/// request per connection (`Connection: close`).
#[allow(clippy::too_many_arguments)]
async fn handle_http(
    mut sock: TcpStream,
    dist: &Path,
    kernel: &Kernel,
    rp: &Rp,
    auth: &HttpAuth,
    recent: &RecentLog,
    entitlement: &[String],
    page_origin: &PageOrigin,
    security: &str,
    dev_open: bool,
    anonymous_budget: Duration,
) -> std::io::Result<()> {
    // The whole request, head and body, within one deadline (`REQUEST_READ_DEADLINE`); a request
    // that has not arrived by then is dropped unanswered.
    let read = tokio::time::timeout(REQUEST_READ_DEADLINE, read_request(&mut sock)).await;
    let Ok(Some((req, body))) = read.unwrap_or(Ok(None)) else {
        return Ok(());
    };
    let sid = req.cookies.get("cms_session").map(String::as_str);
    // The action routes take their argument in the query (`/link/keep?url=…`), so they match on the
    // path alone. A bookmark URL cannot ride in an htmx `hx-vals` body here: the review is rendered
    // by an XSLT engine with no string functions, which cannot escape an arbitrary URL into JSON.
    let (path, query) = req
        .target
        .split_once('?')
        .unwrap_or((req.target.as_str(), ""));

    let borrowed = |s, c: &'static str, b| (s, Cow::Borrowed(c), b, None);
    let (status, ctype, out, set_cookie) =
        if !page_origin.admits(req.host.as_deref(), req.origin.as_deref()) {
            borrowed(
                "403 Forbidden",
                "text/plain; charset=utf-8",
                b"this room answers only for its own origin".to_vec(),
            )
        } else if let Some(route) = req.target.strip_prefix("/auth/") {
            let (s, c, b, k) = http_auth(
                route,
                &req.method,
                &body,
                sid,
                rp,
                auth,
                entitlement,
                dev_open,
            );
            (s, Cow::Borrowed(c), b, k)
        } else if path == "/purge" && req.method == "POST" {
            let (s, c, b) = handle_purge(kernel, auth, sid, dev_open, "urn:cms:purge");
            borrowed(s, c, b)
        } else if path == "/purge-domains" && req.method == "POST" {
            let (s, c, b) = handle_purge(kernel, auth, sid, dev_open, "urn:cms:purge-domains");
            borrowed(s, c, b)
        } else if path == "/link/remove" && req.method == "POST" {
            let (s, c, b) = handle_link(kernel, auth, sid, dev_open, "urn:cms:link-remove", query);
            borrowed(s, c, b)
        } else if path == "/link/keep" && req.method == "POST" {
            let (s, c, b) = handle_link(kernel, auth, sid, dev_open, "urn:cms:link-keep", query);
            borrowed(s, c, b)
        } else if req.target == "/tag/approve" && req.method == "POST" {
            let (s, c, b) = handle_tag(kernel, auth, sid, dev_open, "urn:cms:tag-approve", &body);
            borrowed(s, c, b)
        } else if req.target == "/tag/reject" && req.method == "POST" {
            let (s, c, b) = handle_tag(kernel, auth, sid, dev_open, "urn:cms:tag-reject", &body);
            borrowed(s, c, b)
        } else if path == "/purge-unreachable" && req.method == "POST" {
            let (s, c, b) = handle_purge(kernel, auth, sid, dev_open, "urn:cms:purge-unreachable");
            borrowed(s, c, b)
        } else if let Some(target) = req.target.strip_prefix("/r/") {
            let (cap, principal) = session_cap(auth, sid, entitlement, dev_open);
            let (s, c, b) = resolve_http_within(
                kernel,
                recent,
                &cap,
                principal.as_deref(),
                target,
                anonymous_budget,
            );
            (s, Cow::Owned(c), b, None)
        } else {
            let (s, c, b) = match safe_rel(&req.target) {
                Some(rel) => match std::fs::read(dist.join(&rel)) {
                    Ok(bytes) => ("200 OK", content_type(&rel), bytes),
                    Err(_) => (
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        b"not found".to_vec(),
                    ),
                },
                None => (
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    b"bad path".to_vec(),
                ),
            };
            borrowed(s, c, b)
        };

    let cookie_line = set_cookie
        .map(|c| format!("Set-Cookie: {c}\r\n"))
        .unwrap_or_default();
    // The security headers (`csp::headers`: the policy, nosniff, the referrer and opener
    // policies) ride on every response, whatever its type: the policy governs only the documents
    // and workers a browser builds from one, and a page that is not HTML is harmless under it.
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
         {cookie_line}Cache-Control: no-cache\r\n{security}Connection: close\r\n\r\n",
        out.len()
    );
    // The whole response within one deadline (`RESPONSE_WRITE_DEADLINE`); a response the peer
    // has not taken by then is abandoned and the connection dropped.
    let write = async {
        sock.write_all(header.as_bytes()).await?;
        sock.write_all(&out).await?;
        sock.flush().await
    };
    tokio::time::timeout(RESPONSE_WRITE_DEADLINE, write)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// Resolve `/r/{iri}?args` to an HTML fragment via the kernel under `cap` — the same `resolve()`
/// `POST /purge` — execute the reviewed removal. Authorization is **"you're signed in"** (an
/// authenticated session, or `dev_open`); the purge itself runs **elevated** (`root`) so it can
/// write the bookmarks file, since the room's session capability is deliberately read-only. The
/// two-step confirm (Source prompt → this POST) plus the file backup are the guardrails.
fn handle_purge(
    kernel: &Kernel,
    auth: &HttpAuth,
    sid: Option<&str>,
    dev_open: bool,
    purge_iri: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let authed = dev_open
        || sid.is_some_and(|s| {
            auth.sessions
                .lock()
                .unwrap()
                .get(s)
                .is_some_and(|sess| sess.scopes.is_some())
        });
    if !authed {
        return (
            "200 OK",
            "text/html; charset=utf-8",
            b"<p class=\"cms-error\" role=\"alert\">Sign in to purge.</p>".to_vec(),
        );
    }
    let req = Request::new(Verb::Sink, Iri::parse(purge_iri).expect("valid IRI"));
    match Resolver::issue_as(kernel, req, &Capability::root()) {
        Ok((repr, _)) => ("200 OK", "text/html; charset=utf-8", repr.bytes),
        Err(e) => (
            "200 OK",
            "text/html; charset=utf-8",
            error_fragment("p", &format!("purge failed: {e}")),
        ),
    }
}

/// `POST /link/{remove,keep}?url=…` — the per-card decision on ONE reviewed link. Same
/// authorization and elevation as the bulk purge (signed-in or `dev_open`, run as `root` because
/// the room's session capability is deliberately read-only). No confirm step: the blast radius is a
/// single URL, the file is backed up first, and both actions are idempotent.
fn handle_link(
    kernel: &Kernel,
    auth: &HttpAuth,
    sid: Option<&str>,
    dev_open: bool,
    iri: &str,
    query: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let authed = dev_open
        || sid.is_some_and(|s| {
            auth.sessions
                .lock()
                .unwrap()
                .get(s)
                .is_some_and(|sess| sess.scopes.is_some())
        });
    if !authed {
        return (
            "200 OK",
            "text/html; charset=utf-8",
            b"<span class=\"cms-error\" role=\"alert\">Sign in to curate links.</span>".to_vec(),
        );
    }
    let url = query
        .split('&')
        .find_map(|pair| pair.split_once('=').filter(|(k, _)| *k == "url"))
        .map(|(_, v)| percent_decode(v))
        .unwrap_or_default();
    let req = Request::new(Verb::Sink, Iri::parse(iri).expect("valid IRI"))
        .with_arg("url", ArgRef::Inline(url.into_bytes()));
    match Resolver::issue_as(kernel, req, &Capability::root()) {
        Ok((repr, _)) => ("200 OK", "text/html; charset=utf-8", repr.bytes),
        Err(e) => (
            "200 OK",
            "text/html; charset=utf-8",
            error_fragment("span", &format!("link action failed: {e}")),
        ),
    }
}

/// `POST /tag/{approve,reject}` — the reviewed tag-suggestion action. Same authorization as the
/// purge (signed-in or `dev_open`), run elevated. `book`/`tag` ride in the form body (htmx `hx-vals`,
/// URL-encoded). Returns the fragment the `+`/`x` button swaps in place (a real chip, or nothing).
fn handle_tag(
    kernel: &Kernel,
    auth: &HttpAuth,
    sid: Option<&str>,
    dev_open: bool,
    iri: &str,
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    let authed = dev_open
        || sid.is_some_and(|s| {
            auth.sessions
                .lock()
                .unwrap()
                .get(s)
                .is_some_and(|sess| sess.scopes.is_some())
        });
    if !authed {
        return (
            "200 OK",
            "text/html; charset=utf-8",
            b"<span class=\"cms-error\" role=\"alert\">Sign in to curate tags.</span>".to_vec(),
        );
    }
    let (book, tag) = (
        form_param(body, "book").unwrap_or_default(),
        form_param(body, "tag").unwrap_or_default(),
    );
    let req = Request::new(Verb::Sink, Iri::parse(iri).expect("valid IRI"))
        .with_arg("book", ArgRef::Inline(book.into_bytes()))
        .with_arg("tag", ArgRef::Inline(tag.into_bytes()));
    match Resolver::issue_as(kernel, req, &Capability::root()) {
        Ok((repr, _)) => ("200 OK", "text/html; charset=utf-8", repr.bytes),
        Err(e) => (
            "200 OK",
            "text/html; charset=utf-8",
            error_fragment("span", &format!("tag action failed: {e}")),
        ),
    }
}

/// Pull one `application/x-www-form-urlencoded` field from a POST body (`+`→space, percent-decoded).
fn form_param(body: &[u8], key: &str) -> Option<String> {
    let s = String::from_utf8_lossy(body);
    s.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(&v.replace('+', " ")))
    })
}

/// the wire runs. `urn:cms:recent` is a session resource (this principal's trail), rendered here
/// rather than in the kernel; every other resolved view is noted to the trail. Args ride as
/// query params. A resolve error becomes an inline error fragment so htmx swaps something visible.
///
/// A caller with no signed-in session (`principal` is `None`: the public room, and `dev_open`'s
/// unauthenticated localhost) has `anonymous_budget` stamped on any `urn:sparql:*` request — see
/// [`stamp_anonymous_budget`]. A query stopped at that budget answers like every other resolution
/// error on this face: `200 OK` with a `cms-error` fragment naming the timeout. The same caller
/// styles only with the room's own stylesheets ([`refuse_anonymous_stylesheet`]); the refusal
/// answers the same way, as a `cms-error` fragment.
fn resolve_http_within(
    kernel: &Kernel,
    recent: &RecentLog,
    cap: &Capability,
    principal: Option<&str>,
    target: &str,
    anonymous_budget: Duration,
) -> (&'static str, String, Vec<u8>) {
    let html = || "text/html; charset=utf-8".to_string();
    let (iri_enc, query) = target.split_once('?').unwrap_or((target, ""));
    let iri = path_iri(iri_enc);
    // The recency trail is a session resource, not a kernel one — render it from this
    // principal's history through the shared `recent` stylesheet, exactly as the wire does.
    if iri == "urn:cms:recent" {
        return match render_recent_html(kernel, recent, principal, cap) {
            Ok(bytes) => ("200 OK", html(), bytes),
            Err(e) => ("200 OK", html(), error_fragment("p", &e.to_string())),
        };
    }
    let Ok(resource) = Iri::parse(iri.clone()) else {
        return (
            "400 Bad Request",
            "text/plain; charset=utf-8".to_string(),
            b"bad iri".to_vec(),
        );
    };
    // A tag opened inside a kind carries `type` — record it so the trail re-opens it scoped.
    let scope = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "type")
        .map(|(_, v)| percent_decode(v));
    let mut request = Request::new(Verb::Source, resource);
    for (k, v) in query.split('&').filter_map(|kv| kv.split_once('=')) {
        request = request.with_arg(k, ArgRef::Inline(percent_decode(v).into_bytes()));
    }
    if principal.is_none() {
        request = match anonymous_door(request, anonymous_budget) {
            Ok(request) => request,
            Err(e) => return ("200 OK", html(), error_fragment("p", &e.to_string())),
        };
    }
    match Resolver::issue_as(kernel, request, cap) {
        Ok((repr, _)) => {
            note_recent(recent, principal, &iri, scope.as_deref());
            ("200 OK", served_type(&repr.repr_type), repr.bytes)
        }
        // The error text routinely quotes the caller's own input (a query, a stylesheet's
        // complaint about `content`), so it is escaped: unescaped, any `/r/` URL was a script.
        Err(e) => ("200 OK", html(), error_fragment("p", &e.to_string())),
    }
}

/// [`resolve_http_within`] at the default anonymous budget — the `/r/` route as a test drives it.
#[cfg(test)]
fn resolve_http(
    kernel: &Kernel,
    recent: &RecentLog,
    cap: &Capability,
    principal: Option<&str>,
    target: &str,
) -> (&'static str, String, Vec<u8>) {
    resolve_http_within(
        kernel,
        recent,
        cap,
        principal,
        target,
        ikigai_cms_web::config::DEFAULT_ANONYMOUS_SPARQL_BUDGET,
    )
}

/// What the anonymous door does to a request from a caller with no signed-in session, on both
/// faces: refuse a stylesheet the room does not own ([`refuse_anonymous_stylesheet`]), then stamp
/// the SPARQL time budget ([`stamp_anonymous_budget`]).
fn anonymous_door(request: Request, budget: Duration) -> ikigai_core::Result<Request> {
    refuse_anonymous_stylesheet(&request)?;
    Ok(stamp_anonymous_budget(request, budget))
}

/// The prefix of the room's own stylesheets: `urn:cms:style:{name}`, a closed set embedded at
/// build time.
const ROOM_STYLE: &str = "urn:cms:style:";

/// Refuse an anonymous `urn:xslt:transform` whose `stylesheet` is anything but one of the room's
/// own (ledger #1039; Brian's decision on ledger #916): a signed-out caller may style with
/// `urn:cms:style:{name}` and with nothing else, so neither a stylesheet sent by value nor a
/// reference to any other resource reaches the XSLT engine from the public door. The refusal is
/// [`Error::Denied`](ikigai_core::Error::Denied): a signed-in session sending the same request is
/// served.
///
/// **Why the door is the whole gate.** The kernel resolves the xslt endpoint only at the exact
/// IRI `urn:xslt:transform` (a case variant is unresolved) and reads no arguments off an IRI, so
/// a sub-request naming `urn:xslt:transform?stylesheet=…` (a SPARQL `graph=`, the endpoint's own
/// `src=`) resolves nothing. The room's own views issue the transform themselves with
/// `urn:cms:style:{name}`, never through this door. What is checked is the BUILT request, so a
/// repeated query key is seen as the endpoint will see it.
///
/// A missing `stylesheet` passes: the endpoint refuses it itself, naming the argument. The
/// target is matched without regard to ASCII case, which can only refuse more.
fn refuse_anonymous_stylesheet(request: &Request) -> ikigai_core::Result<()> {
    const XSLT: &str = "urn:xslt:transform";
    if !request.target.as_str().eq_ignore_ascii_case(XSLT) {
        return Ok(());
    }
    let room_style = match request.args.get("stylesheet") {
        None => return Ok(()),
        Some(ArgRef::Inline(bytes)) => {
            std::str::from_utf8(bytes).is_ok_and(|s| s.starts_with(ROOM_STYLE))
        }
        // By reference or by content id: a stylesheet the room does not name.
        Some(_) => false,
    };
    if room_style {
        Ok(())
    } else {
        Err(ikigai_core::Error::Denied(
            format!(
                "a signed-out caller may style only with the room's own stylesheets \
             (`stylesheet={ROOM_STYLE}{{name}}`); sign in to supply another"
            )
            .into(),
        ))
    }
}

/// Stamp the anonymous door's SPARQL time budget on `request` (ledger #964): a `urn:sparql:*`
/// request leaves carrying `budget=` at most `budget` milliseconds; anything else is untouched.
///
/// **Why here, at the door, and not as the SPARQL space's ceiling.** The room's own views, tag
/// overlays, maintenance passes and Zotero lookups resolve their SPARQL through the SAME kernel
/// (`build_cms_kernel_with` mounts one `ikigai_sparql::space()`), so a 1 s ceiling on the space
/// would cap the room's own work too. The space keeps its 5 s ceiling, which still bounds every
/// path in; this narrows only what an anonymous caller hands the door. The views' sub-requests are
/// built by the views and never carry this argument, so nothing cached takes a dependency on a
/// door-budgeted request.
///
/// ikigai-sparql makes `budget=` tighten-only, but that is a property of the module the door
/// should not lean on alone: the caller's own `budget=` is KEPT only when it is an inline whole
/// number of milliseconds no larger than the door's, and otherwise OVERWRITTEN — a larger one, a
/// malformed one, or one sent by reference (which ikigai-sparql reads as no budget at all, i.e.
/// its 5 s ceiling). The prefix is matched without regard to ASCII case.
fn stamp_anonymous_budget(request: Request, budget: Duration) -> Request {
    const SPARQL: &str = "urn:sparql:";
    let is_sparql = request
        .target
        .as_str()
        .get(..SPARQL.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(SPARQL));
    if !is_sparql {
        return request;
    }
    let door_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX).max(1);
    let tighter = match request.args.get("budget") {
        Some(ArgRef::Inline(bytes)) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|ms| (1..=door_ms).contains(&ms)),
        _ => false,
    };
    if tighter {
        request
    } else {
        request.with_arg("budget", ArgRef::Inline(door_ms.to_string().into_bytes()))
    }
}

/// The `Content-Type` a resolved body is served as: its OWN media type, never a blanket
/// `text/html` — a Turtle graph or a SPARQL result labeled HTML is markup the browser will run.
/// The views are `text/html` by their own declaration, so htmx sees no change. A type carrying
/// anything a header line cannot (a control character, non-ASCII) is served as opaque bytes.
fn served_type(repr_type: &ReprType) -> String {
    let canonical = repr_type.canonical();
    if canonical.is_empty()
        || !canonical
            .chars()
            .all(|c| c.is_ascii() && !c.is_ascii_control())
    {
        return "application/octet-stream".to_string();
    }
    canonical
}

/// An inline error fragment (`<{tag} class="cms-error" role="alert">…</{tag}>`) with the message
/// escaped, so htmx swaps something visible, a screen reader announces it, and nothing the message
/// quotes can become markup.
fn error_fragment(tag: &str, message: &str) -> Vec<u8> {
    format!(
        "<{tag} class=\"cms-error\" role=\"alert\">{}</{tag}>",
        html_text(message)
    )
    .into_bytes()
}

/// Minimal percent-decoding for a URL path/query segment (`%XX` and `+`→space).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    // Hex digits are read as BYTES: slicing the `&str` at `i + 1..i + 3` panicked when a
    // multi-byte character followed the `%` (not a char boundary) — any unauthenticated request
    // could kill its connection's task that way.
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The IRI a `/r/{iri}` path names: percent-decoded as a PATH, then re-escaped where an IRI
/// cannot carry the character raw.
///
/// Two rules, each one a chip that used to open nothing:
/// - **`+` is a literal plus.** The path was decoded with FORM rules (`+` → space), so the `c++`
///   chip (`hx-get="/r/urn:cms:view:c++"`) asked for tag `c  `. Form decoding belongs to query
///   strings and bodies, never to a path.
/// - **A character an IRI forbids is re-escaped**, not handed to `Iri::parse` to refuse: a tag
///   with a space reaches us as `%20` and decodes to a space. So it goes on as
///   `urn:cms:view:machine%20learning`, and the tag view decodes its binding back. A `%` that does
///   not begin an escape becomes `%25` for the same reason.
/// - **A `?` or `#` stays escaped.** The query was split off before decoding and a browser never
///   sends a fragment, so either one here was `%3F` or `%23` in a chip's path: part of the tag
///   (ledger #1794). Decoded raw it would end the IRI's path, and the view would name another tag.
///
/// `dist/wire.js` applies the same two steps to the same href before it sends an IRI over the
/// wire, so a chip names one IRI whichever face carries it.
fn path_iri(path: &str) -> String {
    let b = path.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut raw = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex(b[i + 1]), hex(b[i + 2])) {
                raw.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        raw.push(b[i]);
        i += 1;
    }
    let raw = String::from_utf8_lossy(&raw);
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    for (j, &c) in chars.iter().enumerate() {
        let begins_escape = c == '%'
            && chars.get(j + 1).is_some_and(char::is_ascii_hexdigit)
            && chars.get(j + 2).is_some_and(char::is_ascii_hexdigit);
        if (c == '%' && !begins_escape)
            || c.is_whitespace()
            || c.is_control()
            || matches!(
                c,
                '<' | '>' | '"' | '{' | '}' | '|' | '\\' | '^' | '`' | '?' | '#'
            )
        {
            let mut buf = [0u8; 4];
            for byte in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Resolve an HTTP request-target to a safe relative path under `dist/`: strip the query,
/// default `/` to `index.html`, and refuse any `..`/empty component (no traversal). `None`
/// for a rejected path.
fn safe_rel(target: &str) -> Option<String> {
    let path = target
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if path
        .split('/')
        .any(|c| c.is_empty() || c == ".." || c == ".")
    {
        return None;
    }
    Some(path.to_string())
}

/// Content type by file extension (the few the reading room serves).
fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// Per-connection session state: the current ceiling (raised by a verified login), the
/// in-progress WebAuthn ceremony state (held here, never persisted), and the signed-in
/// principal id (the recency trail's key; `None` until login).
struct Session {
    ceiling: Capability,
    auth_state: Option<PasskeyAuthentication>,
    reg_state: Option<PasskeyRegistration>,
    principal: Option<String>,
    /// The wire token this connection was raised with by `urn:auth:resume`, if that is how it
    /// was raised: the elevation is borrowed from that HTTP session, so it lasts only while the
    /// token still names a signed-in one ([`revoke_if_lapsed`]). `None` for a public connection
    /// and for one signed in over the wire itself.
    resumed: Option<String>,
}

/// Drop a connection raised by `urn:auth:resume` back to the public ceiling once the HTTP
/// session it borrowed from no longer stands: signed out (`/auth/logout`), signed in again under
/// a fresh id (which mints a fresh token), or gone. Checked before every call, so a logout on the
/// page ends the wire's elevation at its next call rather than at disconnect.
fn revoke_if_lapsed(http_auth: &HttpAuth, session: &mut Session) {
    let Some(token) = session.resumed.as_deref() else {
        return;
    };
    let standing = http_auth
        .sessions
        .lock()
        .unwrap()
        .values()
        .any(|s| s.scopes.is_some() && s.wire_token.as_deref() == Some(token));
    if !standing {
        session.ceiling = Capability::scoped(Vec::<String>::new());
        session.principal = None;
        session.resumed = None;
    }
}

/// Accept one WebTransport session and answer `Call`s on its bidi streams until the
/// client disconnects.
async fn serve(
    incoming: IncomingSession,
    kernel: Arc<Kernel>,
    rp: Arc<Rp>,
    http_auth: Arc<HttpAuth>,
    entitlement: Arc<Vec<String>>,
    recent: Arc<RecentLog>,
    anonymous_budget: Duration,
) -> Result<(), Box<dyn std::error::Error>> {
    let connection = incoming.await?.accept().await?;
    // Public until a verified passkey raises the ceiling.
    let mut session = Session {
        ceiling: Capability::scoped(Vec::<String>::new()),
        auth_state: None,
        reg_state: None,
        principal: None,
        resumed: None,
    };
    loop {
        let (mut send, recv) = match connection.accept_bi().await {
            Ok(stream) => stream,
            Err(_) => return Ok(()), // client closed the connection
        };
        let mut bytes = Vec::new();
        recv.take(MAX_CALL as u64).read_to_end(&mut bytes).await?;
        let reply = handle(
            &kernel,
            &rp,
            &http_auth,
            &entitlement,
            &recent,
            &mut session,
            &bytes,
            anonymous_budget,
        );
        send.write_all(&reply).await?;
        send.finish().await?;
    }
}

/// Decode a `Call` and answer it. `urn:auth:*` Calls are handled by the session layer
/// (the passkey ceremony); everything else resolves against the kernel **under the
/// connection's ceiling** — so the room is gated until a verified passkey raises it. Until then
/// the session is anonymous: its `urn:sparql:*` requests carry `anonymous_budget`
/// ([`stamp_anonymous_budget`]) and it styles only with the room's own stylesheets
/// ([`refuse_anonymous_stylesheet`]), exactly as on the HTTP face.
#[allow(clippy::too_many_arguments)]
fn handle(
    kernel: &Kernel,
    rp: &Rp,
    http_auth: &HttpAuth,
    entitlement: &[String],
    recent: &RecentLog,
    session: &mut Session,
    bytes: &[u8],
    anonymous_budget: Duration,
) -> Vec<u8> {
    // Signed in ⇔ a principal: both login paths and the HTTP resume set it with the ceiling, and
    // logout clears both.
    revoke_if_lapsed(http_auth, session);
    let door = |req: Request, session: &Session| {
        if session.principal.is_none() {
            anonymous_door(req, anonymous_budget)
        } else {
            Ok(req)
        }
    };
    let reply = match decode::<Call>(bytes) {
        Ok(Call::Issue(req)) if req.target.as_str().starts_with("urn:auth:") => {
            handle_auth(rp, entitlement, http_auth, session, &req)
        }
        // The recency trail is a session resource, not a kernel one: rendered from what
        // this identity has viewed, through the `recent` stylesheet.
        Ok(Call::Issue(req)) if req.target.as_str() == "urn:cms:recent" => {
            render_recent(kernel, recent, session)
        }
        Ok(Call::Issue(req)) => {
            let iri = req.target.as_str().to_string();
            let scope = inline_arg(&req, "type")
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_string);
            let reply = match door(req, session) {
                Ok(req) => resolve(kernel, &session.ceiling, req),
                Err(e) => Reply::Error(e.to_string()),
            };
            if matches!(reply, Reply::Resolved(..)) {
                note_recent(recent, session.principal.as_deref(), &iri, scope.as_deref());
            }
            reply
        }
        // A client may carry a capability to attenuate below the ceiling; clamp it.
        Ok(Call::IssueAs(req, carried)) => {
            let iri = req.target.as_str().to_string();
            let scope = inline_arg(&req, "type")
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_string);
            let reply = match door(req, session) {
                Ok(req) => resolve(kernel, &session.ceiling.clamp(&carried), req),
                Err(e) => Reply::Error(e.to_string()),
            };
            if matches!(reply, Reply::Resolved(..)) {
                note_recent(recent, session.principal.as_deref(), &iri, scope.as_deref());
            }
            reply
        }
        Ok(Call::IsCached(req)) => {
            Reply::Cached(Resolver::is_cached(kernel, &req, &session.ceiling))
        }
        Ok(Call::Entries) => Reply::Entries(Resolver::entries(kernel)),
        // Traced resolution (wire v3+) is not offered by this face: the browser has no
        // trace surface to render spans into, and honouring it would mean recording a
        // trace nothing consumes. Refuse in words the caller can act on rather than
        // silently answering an untraced Resolved, which would look like it worked.
        Ok(Call::IssueTraced(..)) => Reply::Error(TRACED_NOT_OFFERED.to_string()),
        // Wire v9 (ledger #1546): a peer's run context rides with the request. The page's own
        // codec never sends it (`encodeIssue`/`encodeIssueAs` in src/wire_client.rs), so this is a
        // wire peer: another kernel resolving through the room. One that is recording gets the
        // same refusal as `IssueTraced`, for the same reason. Otherwise the carried capability is
        // clamped exactly as an `IssueAs` is, and the request runs under the carried context:
        // the time left added to THIS door's now (the `SystemClock` the kernel runs on), the
        // retries narrowed by the kernel to the clamped capability's entitlement and dropped on a
        // kernel with no retry budget, which this one is.
        Ok(Call::IssueWith(_, _, with)) if with.trace.is_some() => {
            Reply::Error(TRACED_NOT_OFFERED.to_string())
        }
        Ok(Call::IssueWith(req, carried, with)) => {
            let iri = req.target.as_str().to_string();
            let scope = inline_arg(&req, "type")
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_string);
            let context = with.issue_context(SystemClock.now());
            let reply = match door(req, session) {
                Ok(req) => resolve_within(kernel, &session.ceiling.clamp(&carried), req, context),
                Err(e) => Reply::Error(e.to_string()),
            };
            if matches!(reply, Reply::Resolved(..)) {
                note_recent(recent, session.principal.as_deref(), &iri, scope.as_deref());
            }
            reply
        }
        Err(e) => Reply::Error(format!("undecodable call: {e}")),
    };
    encode(&reply).unwrap_or_default()
}

/// The refusal a recording caller gets, on `IssueTraced` and on a recording `IssueWith` alike.
const TRACED_NOT_OFFERED: &str = "traced resolution is not offered by the reading room";

/// Resolve a request under `cap` and wrap the result as a `Reply`.
fn resolve(kernel: &Kernel, cap: &Capability, request: Request) -> Reply {
    resolve_within(kernel, cap, request, IssueContext::new())
}

/// [`resolve`] under a run context: the retry pool and deadline a wire v9 peer carried, or the
/// empty context (what every request ran under before core 0.1.108) for the page's own calls.
fn resolve_within(
    kernel: &Kernel,
    cap: &Capability,
    request: Request,
    context: IssueContext,
) -> Reply {
    match ikigai_resolve::issue_as_with_context(kernel, request, cap, context) {
        Ok((representation, status)) => Reply::Resolved(representation, status),
        // FLATTENED ON PURPOSE, not for want of a better variant. wire v7 added
        // `Reply::ErrorTyped(WireError)` and every other server in the ecosystem now
        // sends it — but THIS reply is decoded by our own wasm client, whose
        // `decode_reply` matches `Reply::Error` and funnels every other variant into
        // "unexpected reply kind". Sending the typed form would replace every legible
        // error in the reading room with that string. Worse, the wasm bundle is
        // gitignored and built locally, so server and client do not ship together: a
        // server-only change reaches a deployed dist/ built at some earlier date.
        // Moving to ErrorTyped means teaching wire_client::decode_reply the variant
        // and rebuilding the bundle IN THE SAME DEPLOY — worth doing (a denial could
        // then render differently from a not-found), but it is that change, not this
        // one.
        Err(e) => Reply::Error(e.to_string()),
    }
}

/// The display label and recorded scope for a recordable view, or `None` if this IRI
/// isn't something the recency trail tracks. Only pure-URI, re-openable views count (a tag
/// view — optionally scoped to a type; a type view) — search is excluded since re-opening
/// it needs its `q` arg. `scope` is the request's `type` arg (a tag opened inside a kind).
fn recordable(iri: &str, scope: Option<&str>) -> Option<(String, Option<String>)> {
    if let Some(tag) = iri.strip_prefix("urn:cms:view:") {
        // The label shows the tag itself; the IRI may carry it percent-encoded (`path_iri`).
        let tag = ikigai_cms_web::pct_decode(tag);
        // Every kind a tag view can be scoped to — presentations included. The list missed it,
        // so a tag opened inside Presentations was recorded unscoped and re-opened across all
        // kinds.
        return Some(match scope {
            Some(kind @ ("book" | "bookmark" | "presentation")) => {
                (format!("{kind} · #{tag}"), Some(kind.to_string()))
            }
            _ => (format!("#{tag}"), None),
        });
    }
    if let Some(kind) = iri.strip_prefix("urn:cms:type:") {
        return Some((format!("type: {kind}"), None));
    }
    None
}

/// If a signed-in `principal` just successfully opened a recordable view, add it to the trail
/// (a repeat visit moves it to the front). `scope` = the view's `type` arg, so a tag opened
/// inside a kind is recorded and re-opened within that kind. Callers invoke this only on a
/// successful resolve. Shared by both transports (wire session + HTTP session).
fn note_recent(recent: &RecentLog, principal: Option<&str>, iri: &str, scope: Option<&str>) {
    let (Some(principal), Some((label, scope))) = (principal, recordable(iri, scope)) else {
        return;
    };
    recent.record(
        principal,
        Recent {
            iri: iri.to_string(),
            scope,
            label,
        },
    );
}

/// Render `principal`'s recency trail to an htmx fragment through the shared `recent` stylesheet
/// resource — a view is a query; here the "query" is the principal's trail. The transport-neutral
/// core, resolved under `cap`; the wire wraps it in a `Reply`, HTTP serves the bytes directly.
fn render_recent_html(
    kernel: &Kernel,
    recent: &RecentLog,
    principal: Option<&str>,
    cap: &Capability,
) -> Result<Vec<u8>, String> {
    let items = principal.map(|p| recent.list(p)).unwrap_or_default();
    let xml = recent_xml(&items);
    let req = Request::new(
        Verb::Source,
        Iri::parse("urn:xslt:transform").expect("valid IRI"),
    )
    .with_arg("content", ArgRef::Inline(xml.into_bytes()))
    .with_arg(
        "stylesheet",
        ArgRef::Inline(b"urn:cms:style:recent".to_vec()),
    );
    Resolver::issue_as(kernel, req, cap)
        .map(|(repr, _)| repr.bytes)
        .map_err(|e| e.to_string())
}

/// The wire's recency reply: `render_recent_html` wrapped as an uncacheable `Reply`.
fn render_recent(kernel: &Kernel, recent: &RecentLog, session: &Session) -> Reply {
    match render_recent_html(
        kernel,
        recent,
        session.principal.as_deref(),
        &session.ceiling,
    ) {
        Ok(bytes) => Reply::Resolved(
            Representation::new(
                ReprType::new("text/html").with_param("charset", "utf-8"),
                bytes,
            ),
            CacheStatus::Uncacheable,
        ),
        Err(e) => Reply::Error(e),
    }
}

/// A tiny XML doc of the trail for the `recent` stylesheet to render. An empty trail is
/// its own element (so the stylesheet needs no conditionals — just a template match).
fn recent_xml(items: &[Recent]) -> String {
    let mut s = String::from("<recent xmlns=\"urn:cms:recent#\">");
    if items.is_empty() {
        s.push_str("<empty/>");
    } else {
        for it in items {
            s.push_str("<item iri=\"");
            s.push_str(&attr(&it.iri));
            // Always emit scope (empty = unscoped) so the stylesheet can render it flatly.
            s.push_str("\" scope=\"");
            s.push_str(&attr(it.scope.as_deref().unwrap_or("")));
            s.push_str("\">");
            s.push_str(&html_text(&it.label));
            s.push_str("</item>");
        }
    }
    s.push_str("</recent>");
    s
}

/// The passkey ceremony, over the wire as `urn:auth:*` resources. Registration is a
/// trust-on-first-use bootstrap: allowed only while no passkey is enrolled (the first
/// credential claims the room; further enrollment is a later, cap-gated concern).
fn handle_auth(
    rp: &Rp,
    entitlement: &[String],
    http_auth: &HttpAuth,
    session: &mut Session,
    req: &Request,
) -> Reply {
    match req.target.as_str() {
        "urn:auth:resume" => {
            // Bridge an existing HTTP login onto this wire connection: the page presents the
            // wire token it read from `/auth/status` (a bearer value it can read, unlike the
            // HttpOnly cookie), and this connection adopts that session's capability + principal.
            // One login then covers both transports.
            let Some(token) = inline_arg(req, "token").and_then(|b| std::str::from_utf8(b).ok())
            else {
                return error_reply("resume needs a `token`");
            };
            let sessions = http_auth.sessions.lock().unwrap();
            match sessions
                .values()
                .find(|s| s.scopes.is_some() && s.wire_token.as_deref() == Some(token))
            {
                Some(s) => {
                    session.ceiling = Capability::scoped(s.scopes.clone().unwrap_or_default());
                    session.principal = s.principal.clone();
                    session.resumed = Some(token.to_string());
                    json_reply(br#"{"ok":true}"#.to_vec())
                }
                None => error_reply("unknown or unauthenticated wire token"),
            }
        }
        "urn:auth:login:start" => match rp.login_start() {
            Ok((challenge, state)) => {
                session.auth_state = Some(state);
                json_reply(challenge.into_bytes())
            }
            Err(e) => Reply::Error(e),
        },
        "urn:auth:login:finish" => {
            let Some(state) = session.auth_state.take() else {
                return error_reply("no login in progress");
            };
            let Some(cred) = inline_arg(req, "credential") else {
                return error_reply("login:finish needs a `credential`");
            };
            match rp.login_finish(cred, &state) {
                Ok((_stored, principal)) => {
                    // Grant the CURRENT server entitlement — not the scopes frozen into the
                    // credential at registration (`_stored`). A single-user reading room's
                    // room-wide grant grows as sources are added (e.g. the presentations dir);
                    // freezing it at registration would silently deny newly-added sources
                    // until you re-registered. (Per-credential scoping is a future
                    // passkey-workspace concern; today every credential grants the same room.)
                    session.ceiling = Capability::scoped(entitlement.to_vec());
                    session.principal = Some(principal); // scope the recency trail to them
                    session.resumed = None; // its own login now, not one borrowed over HTTP
                    json_reply(br#"{"ok":true}"#.to_vec())
                }
                Err(e) => Reply::Error(e),
            }
        }
        "urn:auth:register:start" => {
            if rp.is_enrolled() {
                return Reply::Error("registration closed: a passkey is already enrolled".into());
            }
            let name = inline_arg(req, "name")
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("ikigai");
            match rp.register_start(name) {
                Ok((challenge, state)) => {
                    session.reg_state = Some(state);
                    json_reply(challenge.into_bytes())
                }
                Err(e) => Reply::Error(e),
            }
        }
        "urn:auth:register:finish" => {
            if rp.is_enrolled() {
                return Reply::Error("registration closed".into());
            }
            let Some(state) = session.reg_state.take() else {
                return error_reply("no registration in progress");
            };
            let Some(cred) = inline_arg(req, "credential") else {
                return error_reply("register:finish needs a `credential`");
            };
            match rp.register_finish(cred, &state, entitlement.to_vec()) {
                Ok(()) => json_reply(br#"{"ok":true}"#.to_vec()),
                Err(e) => Reply::Error(e),
            }
        }
        "urn:auth:logout" => {
            // Drop the connection back to the public ceiling; the enrolled passkey stays,
            // this session just loses its elevation until it signs in again.
            session.ceiling = Capability::scoped(Vec::<String>::new());
            session.auth_state = None;
            session.reg_state = None;
            session.principal = None; // stop recording; the stored trail persists for next login
            session.resumed = None;
            json_reply(br#"{"ok":true}"#.to_vec())
        }
        other => Reply::Error(format!("unknown auth resource `{other}`")),
    }
}

/// Read a request's inline argument bytes (the browser sends the WebAuthn JSON here).
fn inline_arg<'a>(req: &'a Request, name: &str) -> Option<&'a [u8]> {
    match req.args.get(name) {
        Some(ArgRef::Inline(bytes)) => Some(bytes.as_slice()),
        _ => None,
    }
}

/// Wrap JSON bytes as an uncacheable `Reply::Resolved` (the auth exchange is never cached).
fn json_reply(bytes: Vec<u8>) -> Reply {
    Reply::Resolved(
        Representation::new(
            ReprType::new("application/json").with_param("charset", "utf-8"),
            bytes,
        ),
        CacheStatus::Uncacheable,
    )
}

/// A `{"error": "..."}` JSON reply, for auth-flow errors the page reads as JSON.
fn error_reply(msg: &str) -> Reply {
    json_reply(serde_json::json!({ "error": msg }).to_string().into_bytes())
}

/// What a signed-out visitor can reach through `/r/`, and the catalog walk that keeps it that way.
#[cfg(test)]
#[path = "server_tests/privacy.rs"]
mod privacy;

/// The page face's own hardening: escaped errors, honest content types, the Host/Origin check,
/// a decoder that cannot panic, and the wire's verb refusal.
#[cfg(test)]
#[path = "server_tests/http_face.rs"]
mod http_face;

/// A chip opens the tag it names (`+`, a space), and the trail keeps a presentation scope.
#[cfg(test)]
#[path = "server_tests/chips.rs"]
mod chips;

/// Every chip is a link with an `href`, so a keyboard reaches it (ledger #1640, SC 2.1.1), and
/// every suggestion button is at least 24 by 24 CSS px (ledger #1672, SC 2.5.8).
#[cfg(test)]
#[path = "server_tests/focus.rs"]
mod focus;

/// Each scheduled maintenance pass fires under its own authority, never more (ledger #889).
#[cfg(test)]
#[path = "server_tests/jobs.rs"]
mod jobs;

/// A link from data renders only with a safe scheme, every HTML response carries the
/// Content-Security-Policy, a suggestion posts its tag as one value, and a tag with URL syntax
/// in it opens from its chip (ledger #1793, ledger #1794).
#[cfg(test)]
#[path = "server_tests/links.rs"]
mod links;

/// Every response carries the companion headers of ikigai-web's page preset, and the room's own
/// CSP is that preset's plus three named allowances (ledger #2155).
#[cfg(test)]
#[path = "server_tests/door.rs"]
mod door;

#[cfg(test)]
mod tests {
    use super::{
        content_type, ensure_session, handle_auth, http_auth, parse_head, resolve_http, safe_rel,
        serve_http, session_cap, HttpAuth, HttpSession, Session,
    };
    use ikigai_cms_web::session::{RecentLog, Rp};
    use ikigai_core::{ArgRef, Capability, Iri, Request, Verb};
    use ikigai_wire::Reply;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fresh public (unelevated) wire session.
    fn public_session() -> Session {
        Session {
            ceiling: Capability::scoped(Vec::<String>::new()),
            auth_state: None,
            reg_state: None,
            principal: None,
            resumed: None,
        }
    }

    /// The body text of a `Reply` (auth replies are JSON; errors carry the message).
    fn reply_body(reply: Reply) -> String {
        match reply {
            Reply::Resolved(repr, _) => String::from_utf8_lossy(&repr.bytes).into_owned(),
            Reply::Error(e) => e,
            _ => String::new(),
        }
    }

    /// A CMS kernel over a temp bookmarks fixture, plus its fs-read entitlement.
    fn fixture(dir: &std::path::Path) -> (ikigai_core::Kernel, Vec<String>) {
        let bm = dir.join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://sci.example][Science Bookmark]]\n   \
             :PROPERTIES:\n   :TAGS: science\n   :END:\n",
        )
        .unwrap();
        // The overlays and the status cache live in the tempdir, not the data home:
        // `build_cms_kernel` would resolve the developer's real `~/.ikigai`, and the
        // tag routes below WRITE.
        let kernel = ikigai_cms_web::build_cms_kernel_with(
            dir.to_path_buf(),
            None,
            None,
            None,
            ikigai_cms_web::tagstore::TagPaths::in_dir(dir),
            Some(dir.join("cms-linkstatus.json")),
        );
        let ent = vec![format!("urn:cap:fs:read:{}", dir.display())];
        (kernel, ent)
    }

    /// A relying party over a Keychain-free file backend (no biometric, empty store) — enough to
    /// exercise the HTTP auth routing that doesn't need a real authenticator.
    fn empty_rp(dir: &std::path::Path) -> Rp {
        Rp::new(
            "localhost",
            "http://localhost:8080",
            Arc::new(ikigai_secret::FileBackend::new(dir)),
        )
        .expect("rp builds")
    }

    #[test]
    fn the_http_resolve_route_renders_under_a_granted_cap_and_gates_without() {
        let dir = tempfile::tempdir().unwrap();
        let (kernel, ent) = fixture(dir.path());
        let recent = RecentLog::default();
        // A granted cap (an authenticated session's scopes) → the tag view renders the bookmark.
        let full = Capability::scoped(ent.clone());
        let (status, ctype, body) = resolve_http(
            &kernel,
            &recent,
            &full,
            None,
            "urn:cms:view:science?style=catalog",
        );
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, "200 OK");
        assert!(ctype.contains("text/html"));
        assert!(
            body.contains("Science Bookmark"),
            "a granted cap renders the view: {body}"
        );
        // A public cap → the whole graph is gated → nothing resolves.
        let public = Capability::scoped(Vec::<String>::new());
        let (_s, _c, gated) = resolve_http(
            &kernel,
            &recent,
            &public,
            None,
            "urn:cms:view:science?style=catalog",
        );
        assert!(
            !String::from_utf8_lossy(&gated).contains("Science Bookmark"),
            "public cap → gated: {}",
            String::from_utf8_lossy(&gated)
        );
        // A malformed IRI → 400.
        assert_eq!(
            resolve_http(&kernel, &recent, &full, None, "").0,
            "400 Bad Request"
        );
    }

    #[test]
    fn parse_head_extracts_method_target_cookies_and_length() {
        let head = "POST /auth/login/finish HTTP/1.1\r\nHost: x\r\n\
             Content-Length: 12\r\nCookie: a=1; cms_session=abc";
        let r = parse_head(head);
        assert_eq!(r.method, "POST");
        assert_eq!(r.target, "/auth/login/finish");
        assert_eq!(r.content_length, 12);
        assert_eq!(
            r.cookies.get("cms_session").map(String::as_str),
            Some("abc")
        );
        assert_eq!(r.cookies.get("a").map(String::as_str), Some("1"));
    }

    #[test]
    fn an_authenticated_session_resolves_the_room_and_gets_noted_to_the_trail() {
        let dir = tempfile::tempdir().unwrap();
        let (kernel, ent) = fixture(dir.path());
        let recent = RecentLog::default();
        let auth = HttpAuth::default();
        // Seed a signed-in session carrying the room entitlement.
        auth.sessions.lock().unwrap().insert(
            "sid1".into(),
            HttpSession {
                scopes: Some(ent.clone()),
                principal: Some("p".into()),
                pending: None,
                wire_token: None,
                minted: 0,
            },
        );
        // Its cap resolves the gated view, and the visit is recorded to that principal's trail.
        let (cap, who) = session_cap(&auth, Some("sid1"), &ent, false);
        assert_eq!(who.as_deref(), Some("p"));
        let (_s, _c, body) = resolve_http(
            &kernel,
            &recent,
            &cap,
            who.as_deref(),
            "urn:cms:view:science?style=catalog",
        );
        assert!(
            String::from_utf8_lossy(&body).contains("Science Bookmark"),
            "the session sees the room"
        );
        assert_eq!(recent.list("p").len(), 1, "the view was noted to the trail");
        // An unknown session, not dev-open → public cap → gated.
        let (cap2, _) = session_cap(&auth, Some("ghost"), &ent, false);
        let (_s, _c, g) = resolve_http(
            &kernel,
            &recent,
            &cap2,
            None,
            "urn:cms:view:science?style=catalog",
        );
        assert!(
            !String::from_utf8_lossy(&g).contains("Science Bookmark"),
            "no session → gated"
        );
    }

    #[test]
    fn http_auth_reports_status_and_guards_the_ceremony() {
        let dir = tempfile::tempdir().unwrap();
        let rp = empty_rp(dir.path());
        let auth = HttpAuth::default();
        let ent = vec!["urn:cap:fs:read:/x".to_string()];

        // status: nothing enrolled, unauthenticated, and the dev_open flag is echoed back.
        let (st, ctype, body, cookie) =
            http_auth("status", "GET", b"", None, &rp, &auth, &ent, true);
        assert_eq!(st, "200 OK");
        assert!(ctype.contains("json"));
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["enrolled"], false);
        assert_eq!(v["authenticated"], false);
        assert_eq!(v["dev_open"], true);
        assert!(cookie.is_none());

        // login/finish with no session/ceremony → error, no panic.
        let (_s, _c, body, _) =
            http_auth("login/finish", "POST", b"{}", None, &rp, &auth, &ent, false);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v["error"].as_str().unwrap().contains("no session"));

        // register/start (store empty → open) mints a session and sets the cookie.
        let (_s, _c, _b, cookie) = http_auth(
            "register/start",
            "POST",
            br#"{"name":"x"}"#,
            None,
            &rp,
            &auth,
            &ent,
            false,
        );
        let cookie = cookie.expect("register/start sets a session cookie");
        assert!(cookie.contains("cms_session="), "cookie: {cookie}");
        assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");

        // A GET on a POST-only route → 405.
        assert_eq!(
            http_auth("logout", "GET", b"", None, &rp, &auth, &ent, false).0,
            "405 Method Not Allowed"
        );
    }

    #[test]
    fn the_wire_resume_bridges_an_authenticated_http_session_by_token() {
        let dir = tempfile::tempdir().unwrap();
        let rp = empty_rp(dir.path());
        let auth = HttpAuth::default();
        let ent = vec!["urn:cap:fs:read:/x".to_string()];
        // An authenticated HTTP session that has minted a wire token.
        auth.sessions.lock().unwrap().insert(
            "sid".into(),
            HttpSession {
                scopes: Some(ent.clone()),
                principal: Some("p".into()),
                pending: None,
                wire_token: Some("tok-123".into()),
                minted: 0,
            },
        );
        let resume = |tok: &str, session: &mut Session| {
            let req = Request::new(Verb::Source, Iri::parse("urn:auth:resume").unwrap())
                .with_arg("token", ArgRef::Inline(tok.as_bytes().to_vec()));
            handle_auth(&rp, &ent, &auth, session, &req)
        };
        // The right token adopts the session's principal (and, with it, its capability).
        let mut s = public_session();
        assert!(reply_body(resume("tok-123", &mut s)).contains("\"ok\":true"));
        assert_eq!(s.principal.as_deref(), Some("p"));
        // A bogus token is refused and leaves the connection unelevated (still public).
        let mut fresh = public_session();
        assert!(reply_body(resume("nope", &mut fresh)).contains("error"));
        assert_eq!(fresh.principal, None);
    }

    #[test]
    fn ensure_session_reuses_a_known_id_and_mints_otherwise() {
        let auth = HttpAuth::default();
        let (id1, c1) = ensure_session(&auth, None);
        let c1 = c1.expect("a fresh session sets a cookie");
        assert!(c1.contains(&id1));
        // The same id → reused, no new cookie.
        let (id2, c2) = ensure_session(&auth, Some(&id1));
        assert_eq!(id1, id2);
        assert!(c2.is_none());
        // An unknown id → a fresh one is minted.
        let (id3, c3) = ensure_session(&auth, Some("ghost"));
        assert_ne!(id3, "ghost");
        assert!(c3.is_some());
    }

    #[test]
    fn safe_rel_defaults_root_and_refuses_traversal() {
        assert_eq!(safe_rel("/").as_deref(), Some("index.html"));
        assert_eq!(safe_rel("/index.html").as_deref(), Some("index.html"));
        assert_eq!(safe_rel("/cert.json?v=2").as_deref(), Some("cert.json"));
        assert_eq!(safe_rel("/styles/a.css").as_deref(), Some("styles/a.css"));
        assert_eq!(safe_rel("/../etc/passwd"), None);
        assert_eq!(safe_rel("/a/../../b"), None);
        assert_eq!(safe_rel("/a//b"), None); // empty component
        assert_eq!(safe_rel("/./secret"), None);
    }

    #[test]
    fn content_type_by_extension() {
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type("cert.json"), "application/json; charset=utf-8");
        assert_eq!(content_type("ikigai_cms_web_bg.wasm"), "application/wasm");
        assert_eq!(content_type("mod.mjs"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("x.svg"), "image/svg+xml");
        assert_eq!(content_type("noext"), "application/octet-stream");
    }

    #[tokio::test]
    async fn the_page_server_serves_dist_resolves_r_and_404s_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<h1>reading room</h1>").unwrap();
        let (kernel, ent) = fixture(dir.path());
        // A free ephemeral port.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        tokio::spawn(serve_http(
            dir.path().to_path_buf(),
            SocketAddr::from(([127, 0, 0, 1], port)),
            Arc::new(kernel),
            Arc::new(empty_rp(dir.path())),
            Arc::new(HttpAuth::default()),
            Arc::new(RecentLog::default()),
            Arc::new(ent),
            Arc::new(super::PageOrigin::parse("http://localhost:8080").unwrap()),
            Arc::from(ikigai_cms_web::csp::headers(4433)),
            true, // dev-open, so /r/ resolves under the entitlement
            ikigai_cms_web::config::DEFAULT_ANONYMOUS_SPARQL_BUDGET,
        ));

        async fn get(port: u16, target: &str) -> String {
            // retry until the server is listening
            let mut s = None;
            for _ in 0..50 {
                if let Ok(c) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    s = Some(c);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let mut c = s.expect("page server listening");
            c.write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut buf = Vec::new();
            c.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        }

        let root = get(port, "/").await;
        assert!(root.contains("200 OK"), "root serves index.html: {root}");
        assert!(root.contains("reading room"), "body: {root}");
        assert!(root.contains("text/html"), "content-type: {root}");

        // The resource face: /r/{iri} resolves the same fragment the wire would.
        let view = get(port, "/r/urn:cms:view:science?style=catalog").await;
        assert!(view.contains("200 OK"), "/r/ resolves: {view}");
        assert!(
            view.contains("Science Bookmark"),
            "/r/ renders the tag view over HTTP: {view}"
        );

        assert!(
            get(port, "/nope.html").await.contains("404"),
            "missing → 404"
        );
        assert!(
            get(port, "/../Cargo.toml").await.contains("400"),
            "traversal → 400"
        );
    }
}
