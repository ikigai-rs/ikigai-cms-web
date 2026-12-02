//! Graph maintenance: the **link-check pass** as a resource. Sourcing `urn:cms:linkcheck` runs
//! the whole pass — list every bookmark, check each by resolving `urn:http:head`+`Exists` through
//! the kernel (`ikigai-http`, honest status), reconcile a persisted JSON status cache, and write a
//! `dead-links.org` review — returning a one-line summary. Both the `cms-linkcheck` bin and the
//! `cms-server` `urn:time` schedule just *source* it, so there is one implementation.
//!
//! `ikigai-http` reports status honestly; the *policy* about what's "dead" lives here (the
//! caller): `"true"` = alive, a transient error = unreachable, a permanent one (a 400/403 the server
//! *answered* with) = alive. A HEAD `"false"` (404/410) is NOT trusted alone — many live servers
//! 404 a HEAD but serve a GET — so it is confirmed with a real `urn:http:get`; only a GET that *also*
//! 404s is `gone`. Each check passes `max_age`, so in the long-lived server a URL checked within the
//! week is a cache hit.
//!
//! The checks run as **parked futures** bounded at `CONCURRENCY` in flight — no thread pool. The
//! transport captures a tokio [`Handle`] and spawns each request onto it, so the fan-out works
//! even when the pass is driven synchronously off the `urn:time` timer thread (which has no tokio
//! reactor of its own).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::stream::{StreamExt, TryStreamExt};
use futures::SinkExt;
use ikigai_fn::html::{attr, html_text, url_segment};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;

use ikigai_core::{
    ArgRef, Capability, Description, Endpoint, EndpointSpace, Error, Exact, Fallback, Invocation,
    Iri, Kernel, ReprType, Representation, Request, Result, Space, SystemClock, Verb,
};
use ikigai_http::{HttpBody, HttpRequest, HttpResponse, HttpTransport};

/// A fresh `ok` result is trusted for a week (also the `max_age` passed to each check); broken
/// URLs are re-checked every run.
const WEEK_SECS: u64 = 7 * 24 * 60 * 60;
/// Checks in flight at once — a politeness/backpressure cap on parked futures, NOT a thread count.
/// Kept low on purpose: a burst of concurrent fresh connections across many hosts exhausts DNS/
/// sockets and manufactures spurious connection failures (a live site checked in the burst fails,
/// yet succeeds on a calm sequential recheck). Link-checking is a nightly background pass — slow and
/// gentle beats fast and wrong.
const CONCURRENCY: usize = 4;
/// A transient (couldn't-connect) failure is retried once after this delay. It's long enough to land
/// *after* a rate-limit window or a DNS hiccup rather than inside it — a 3s retry tended to fail for
/// the same reason the first try did.
const RETRY_BACKOFF: Duration = Duration::from_secs(10);
/// Persist the status cache every this-many completed checks, so an interrupted pass keeps its
/// progress (and a re-run resumes) instead of losing everything (the cache was previously written
/// only at the very end).
const CHECKPOINT_EVERY: usize = 100;
/// A `running: true` meta whose heartbeat is older than this is treated as a dead/interrupted pass,
/// not a live one — a hard-killed pass can't clear its own `running` flag, so the reader ages it out.
const STALE_META_SECS: u64 = 90;

// ---- the reqwest transport (async, self-sufficient off the timer thread) -----------------------

/// A reqwest-backed async HTTP transport. It reports the response **faithfully** (status +
/// headers) — no classification here. It captures the tokio runtime [`Handle`] at construction and
/// **spawns** each request onto it, so the request runs on the runtime's reactor even when the
/// driving executor is a bare `block_on` on the `urn:time` timer's `std::thread` (which is not a
/// tokio context). Must be built inside a tokio runtime.
pub struct ReqwestTransport {
    client: reqwest::Client,
    handle: Handle,
}

/// The whole-request budget. Patient on purpose: a genuinely dead host fails fast (DNS/refused in
/// <1s regardless of this), so it only matters for slow-but-alive sites (old edu/personal servers).
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);

/// The budget for the connection phase alone (DNS + TCP + TLS). **This exists to make the
/// classification honest, not to fail faster** — it is what separates "nobody answered the door"
/// from "we got in and then were stonewalled". Without it both shapes surface as the same
/// untyped whole-request timeout: measured against a SYN black hole (a routed host silently
/// dropping the connect), reqwest reports `is_connect() == false, is_timeout() == true` — byte for
/// byte the same error a bot-walled edge produces after a *completed* TLS handshake. With it, the
/// black hole reports `is_connect() == true` and can be told apart. Set well inside
/// [`TOTAL_TIMEOUT`] so a slow-but-live server still gets the remaining budget to answer — strictly
/// more room than the old flat 20s gave it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

impl ReqwestTransport {
    /// A client with a per-request timeout and a polite user-agent that never follows a
    /// redirect. Panics if not called within a tokio runtime — it needs a handle to spawn onto.
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(TOTAL_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent("ikigai-cms-linkcheck")
            // ikigai-http's host-transport contract: a 3xx comes back as-is. The endpoint follows
            // it (GET/HEAD only, at most 5 hops) and re-runs the capability ACL against every
            // hop, which it cannot do for a hop the transport took on its own: reqwest's default
            // policy sent the request, its custom headers (the `Zotero-API-Key`) and a `Referer`
            // to whatever host the `Location` named (ledger #3466). The link check still follows
            // redirects, through the endpoint. The LLM calls use this transport directly, so a
            // provider's 3xx now comes back to ikigai-llm instead of being followed to its target.
            .redirect(reqwest::redirect::Policy::none())
            // Every bookmark is a different host, so a per-host idle keep-alive pool is useless and
            // harmful: it accumulates hundreds of open connections and starves DNS/sockets, which
            // shows up as spurious "error sending request" once the pass has run for a while. Don't
            // keep idle connections — connect fresh per check.
            .pool_max_idle_per_host(0)
            .build()
            .expect("build reqwest client");
        ReqwestTransport {
            client,
            handle: Handle::current(),
        }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn send(&self, req: HttpRequest) -> std::result::Result<HttpResponse, String> {
        let client = self.client.clone();
        // Spawn onto the captured runtime, then await the join handle. This decouples the reqwest
        // work (which needs a tokio reactor) from whatever executor is driving us — the server's
        // async loop, or a plain block_on on the timer thread.
        let joined = self
            .handle
            .spawn(async move { do_request(&client, req).await })
            .await;
        match joined {
            Ok(result) => result,
            Err(e) => Err(format!("request task failed: {e}")),
        }
    }
}

/// A definitive DNS no-such-host, tagged by the transport so the classifier can treat it
/// as permanent. Substring-matched because `HttpTransport` errors are strings and get
/// wrapped in more text on their way up.
const NXDOMAIN_MARKER: &str = "[nxdomain]";

/// A failure that happened **after we reached a server** — see [`reached_a_server`]. Tagged here
/// because only the transport still holds the typed `reqwest::Error`; by the time the classifier
/// sees it, it is a string that has been wrapped in more text.
const REFUSED_MARKER: &str = "[refused]";

/// Connect-phase failure text that proves a server was actually *there*: something completed (or
/// deliberately aborted) a TLS handshake with us. A machine that presents a certificate — even an
/// expired one, even one for the wrong name — is demonstrably up, so its URL is unverified, not
/// dead. Everything else in the connect phase (DNS, `tcp connect error: …`, the connect deadline)
/// means we never reached a server at all.
const TLS_SHAPES: [&str; 5] = [
    "invalid peer certificate",
    "received fatal alert",
    "handshake",
    "corrupt message",
    "tls",
];

/// Did this failure happen on a connection to a server that actually answered the door?
///
/// The connect phase is the dividing line, and `reqwest` types it for us. `is_connect()` covers
/// DNS + TCP + TLS: within it, only the TLS shapes ([`TLS_SHAPES`]) prove a server was reached.
/// **Anything past the connect phase happened on an established connection** — a reset, an HTTP/2
/// protocol error, a redirect loop, or a stall that burned the whole-request budget after the
/// handshake had already completed. That last one is the bot-mitigation case (measured against
/// washingtonpost.com: connect succeeds, then nothing comes back, HEAD and GET alike), and it is
/// why the fallthrough here is `true`: past connect, the evidence is about the gatekeeper, and
/// where the signal is ambiguous we would rather let a dead link linger than delete a live one.
fn reached_a_server(e: &reqwest::Error, lower: &str) -> bool {
    if e.is_connect() {
        TLS_SHAPES.iter().any(|m| lower.contains(m))
    } else {
        true
    }
}

/// Stringify a reqwest send error with its full cause chain (reqwest's own Display hides
/// the why), tagging it for the classifier: [`NXDOMAIN_MARKER`] for an EAI_NONAME-style
/// resolution failure, [`REFUSED_MARKER`] for a failure past the door ([`reached_a_server`]).
/// "temporary failure in name resolution" (EAI_AGAIN — a resolver hiccup, the domain may
/// be fine) is deliberately NOT tagged nxdomain: only no-such-host is permanent.
fn send_error_string(e: reqwest::Error) -> String {
    let mut chain = Vec::new();
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(err) = src {
        chain.push(err.to_string());
        src = err.source();
    }
    let all = chain.join(": ");
    let lower = all.to_lowercase();
    let no_such_host = [
        "nodename nor servname",     // macOS EAI_NONAME
        "name or service not known", // glibc EAI_NONAME
        "no such host",
    ]
    .iter()
    .any(|m| lower.contains(m))
        && !lower.contains("temporary failure");
    if no_such_host {
        format!("{NXDOMAIN_MARKER} {all}")
    } else if reached_a_server(&e, &lower) {
        format!("{REFUSED_MARKER} {all}")
    } else {
        all
    }
}

async fn do_request(
    client: &reqwest::Client,
    req: HttpRequest,
) -> std::result::Result<HttpResponse, String> {
    let method =
        reqwest::Method::from_bytes(req.method.as_str().as_bytes()).map_err(|e| e.to_string())?;
    let mut builder = client.request(method, &req.url);
    for (name, value) in &req.headers {
        builder = builder.header(name, value);
    }
    if !req.body.is_empty() {
        builder = builder.body(req.body);
    }
    let response = builder.send().await.map_err(send_error_string)?;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_string(), v.to_string()))
        })
        .collect();
    Ok(HttpResponse {
        status,
        headers,
        body: stream_body(response),
    })
}

/// The response body as ikigai-http 0.4's streamed [`HttpBody`], returned before any of it is
/// read: the endpoint collects at most its byte budget and drops HEAD, redirect and error bodies
/// unread, where this transport used to buffer every body whole first. The reads stay on the
/// runtime that owns the connection: a task spawned here pumps one chunk at a time into a
/// one-slot channel, and the reader the endpoint polls (perhaps from a bare `block_on` on the
/// timer thread) drains it. Dropping the body closes the channel, and the pump stops at its next
/// send, dropping the response and its connection.
fn stream_body(mut response: reqwest::Response) -> HttpBody {
    let (mut tx, rx) = futures::channel::mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            let next = match response.chunk().await {
                Ok(Some(chunk)) => Ok(chunk),
                Ok(None) => break,
                Err(e) => Err(std::io::Error::other(send_error_string(e))),
            };
            let failed = next.is_err();
            if tx.send(next).await.is_err() || failed {
                break;
            }
        }
    });
    HttpBody::from_reader(rx.into_async_read())
}

// ---- the persisted status + its policy ---------------------------------------------------------

/// The persisted per-URL link status — the reconcile cache across runs (JSON at `status_path`).
#[derive(Clone, Serialize, Deserialize)]
pub struct Status {
    pub url: String,
    pub subject: String,
    pub title: String,
    /// `ok` | `gone` | `nxdomain` | `unreachable` | `refused` — see `Outcome`, whose variants
    /// these name one-for-one. The three broken kinds are three different *kinds of evidence*,
    /// never collapsed: only `gone` and `nxdomain` are evidence the thing is dead.
    pub status: String,
    #[serde(default)]
    pub reason: String,
    /// Unix seconds of the last check.
    pub checked_at: u64,
    /// Unix seconds the URL first went (and has since stayed) broken; 0 when `ok`.
    #[serde(default)]
    pub first_broken_at: u64,
    /// How many consecutive runs it has checked broken.
    #[serde(default)]
    pub broken_count: u32,
    /// Unix seconds the human said **keep** — reviewed and decided, stop offering it. 0 = undecided.
    /// It is the escape hatch for a link the checker cannot verify but the human can (a bot-walled
    /// publisher opens fine in a browser), so it has to outlive the runs: `merge` carries it
    /// across every later pass, it drops the URL out of every review bucket and every removal set,
    /// and it demotes the URL to a weekly background re-check instead of an every-run one.
    #[serde(default)]
    pub kept_at: u64,
}

/// The outcome of one check — **three kinds of broken, because they are three kinds of evidence**.
///
/// A dead resource and a closed door look the same to a client that only records "it failed", and
/// that conflation is what made the review unusable: nine runs of being turned away at the edge
/// rendered as "dead for 9d", which reads as a verdict. So the split is by *what the failure is
/// evidence about* — the resource, or the gatekeeper in front of it.
enum Outcome {
    Alive,
    /// A GET-confirmed 404/410: the server is up and says this page is not there.
    Gone(String),
    /// **Evidence about the resource**: nothing answered the door. No route, connection refused, a
    /// connect-phase deadline, a resolver failure short of NXDOMAIN. Purge-eligible only after
    /// sustained repetition ([`durably_unreachable`]), and only by human authorization.
    Unreachable(String),
    /// **Evidence about the gatekeeper**: a server WAS reached — it completed (or explicitly
    /// aborted) a handshake with us — and then never produced an HTTP answer. Edge bot-mitigation
    /// dropping the request, a TLS certificate we reject, a reset, an HTTP/2 protocol error, a
    /// redirect loop. The host is demonstrably up, so this says *nothing* about whether the page
    /// still exists: **a `Refused` link is never a removal candidate at any age**. It is reported
    /// as unverified, and only a human can retire it.
    Refused(String),
    /// The transport reported a definitive DNS no-such-host. NOT trusted from one
    /// sighting — a resolver under the load of a full pass intermittently answers
    /// EAI_NONAME for names that exist (seen live: simonstl.com, rawkode.com flagged
    /// while resolving fine). [`merge`] promotes it to `nxdomain` only when a PRIOR run,
    /// at least [`NXDOMAIN_CONFIRM_GAP_SECS`] earlier, also saw NXDOMAIN.
    NxDomain,
}

/// Two NXDOMAIN sightings this far apart confirm a dead domain. Hours, not days: one
/// sick-resolver episode can't confirm itself, but the daily pass confirms overnight —
/// still ~6 days faster than the durable-unreachable observation window.
const NXDOMAIN_CONFIRM_GAP_SECS: u64 = 4 * 60 * 60;

/// The reason recorded for an unconfirmed first sighting; its presence in the PRIOR
/// status is what lets the second sighting confirm.
const NXDOMAIN_REASON: &str = "domain did not resolve (NXDOMAIN)";

/// Whether a status is auto-removable evidence-wise. **Only a definitive `gone` (HTTP 404/410)
/// qualifies.** `unreachable` (a connection/timeout/DNS error) is NEVER auto-removable on a single
/// check: those failures are too unreliable — a rate-limiting CDN, a DNS hiccup, or the checker
/// throttling its own machine can all fake one. Unreachable links become removable only after
/// *sustained* confirmation ([`durably_unreachable`]), and even then only via the reviewed, human-
/// authorized unreachable purge — never automatically. `refused` never qualifies at any age.
pub fn removable(s: &Status) -> bool {
    s.status == "gone"
}

/// Whether the *domain* is gone: a two-sighting-confirmed NXDOMAIN (see `merge`). Stronger
/// evidence than a 404 and much easier to act on in bulk — a 404 says one page left a live server,
/// this says the name no longer resolves at all — so it is its own reviewed set
/// ([`RemovalSet::NxDomain`]) rather than being folded in with the 404s.
pub fn dead_domain(s: &Status) -> bool {
    s.status == "nxdomain"
}

/// Whether the human has already decided to keep this URL. A kept link is out of every review
/// bucket and every removal set, permanently — the decision is the point.
fn kept(s: &Status) -> bool {
    s.kept_at > 0
}

/// Runs an `unreachable` must fail the patient re-check, and time it must stay broken, before it is
/// eligible for the (reviewed, authorized) unreachable purge. A false-unreachable (a slow or
/// burst-throttled but live site) recovers within a run or two and so never reaches the bar; only a
/// persistently unresolvable host accumulates enough failures over enough days.
const DURABLE_RUNS: u32 = 3;
const DURABLE_SECS: u64 = 7 * 24 * 60 * 60;

/// Whether an `unreachable` has failed across enough runs over enough time to be a review-and-purge
/// candidate. Never true for `gone`/`ok`. This is the *eligibility* test; removal still requires the
/// human to review the batch and authorize the purge.
pub fn durably_unreachable(s: &Status, now: u64) -> bool {
    s.status == "unreachable"
        && s.broken_count >= DURABLE_RUNS
        && now.saturating_sub(s.first_broken_at) >= DURABLE_SECS
}

/// Which reviewed set a [`PurgeView`] strikes — three separate authorized actions with three
/// separate confidence levels (the domain is gone / this page is gone / it has stayed
/// unreachable), never conflated. `refused` is deliberately absent: it is not a removal set.
#[derive(Clone, Copy)]
pub enum RemovalSet {
    /// The domain no longer resolves: NXDOMAIN, confirmed by two sightings ≥
    /// `NXDOMAIN_CONFIRM_GAP_SECS` apart (see [`dead_domain`]).
    NxDomain,
    /// Definitively dead: HTTP 404/410, GET-confirmed.
    Gone,
    /// Durably unreachable: failed the patient re-check across ≥`DURABLE_RUNS` runs over
    /// ≥`DURABLE_SECS` (see [`durably_unreachable`]).
    DurableUnreachable,
}

impl RemovalSet {
    /// The candidate URLs from the status cache for this set — never a link the human has already
    /// decided to [`kept`].
    fn candidates(self, cache: &HashMap<String, Status>, now: u64) -> HashSet<String> {
        cache
            .values()
            .filter(|s| !kept(s))
            .filter(|s| match self {
                RemovalSet::NxDomain => dead_domain(s),
                RemovalSet::Gone => removable(s),
                RemovalSet::DurableUnreachable => durably_unreachable(s, now),
            })
            .map(|s| s.url.clone())
            .collect()
    }

    /// The bound purge IRI (also the endpoint's describe subject).
    fn iri(self) -> &'static str {
        match self {
            RemovalSet::NxDomain => "urn:cms:purge-domains",
            RemovalSet::Gone => "urn:cms:purge",
            RemovalSet::DurableUnreachable => "urn:cms:purge-unreachable",
        }
    }

    /// The `POST` route the confirm button submits to.
    fn route(self) -> &'static str {
        match self {
            RemovalSet::NxDomain => "/purge-domains",
            RemovalSet::Gone => "/purge",
            RemovalSet::DurableUnreachable => "/purge-unreachable",
        }
    }
}

/// Load the persisted status cache (empty if absent/unreadable), normalizing legacy entries.
pub fn load_status(path: &std::path::Path) -> HashMap<String, Status> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Vec<Status>>(&bytes)
            .unwrap_or_default()
            .into_iter()
            .map(migrate)
            .map(|s| (s.url.clone(), s))
            .collect(),
        Err(_) => HashMap::new(),
    }
}

/// Bring a persisted entry onto the current vocabulary. Confirmed NXDOMAIN used to be written as
/// `gone`, back when `gone` was the only definitive bucket; it is now its own status and its own
/// removal set. Reclassifying on read (rather than waiting for the next pass to re-check the URL)
/// matters because the *counts* are what the human acts on: without this the review would offer
/// hundreds of dead domains under a button labelled "404/410" until the next full pass landed.
fn migrate(mut s: Status) -> Status {
    if s.status == "gone" && s.reason.contains("NXDOMAIN") {
        s.status = "nxdomain".to_string();
    }
    s
}

/// Write the whole cache, atomically. Private on purpose: the only caller is [`update_status`],
/// which holds the write lock — a bare save of a copy loaded earlier is exactly how a keep made
/// during a link-check pass was overwritten.
fn save_status(path: &std::path::Path, cache: &HashMap<String, Status>) -> std::io::Result<()> {
    let mut list: Vec<&Status> = cache.values().collect();
    list.sort_by(|a, b| a.url.cmp(&b.url));
    let bytes = serde_json::to_vec_pretty(&list)
        .map_err(|e| std::io::Error::other(format!("serialize the status cache: {e}")))?;
    crate::filelock::write_atomic(path, &bytes)
}

/// The ONE way to change the status cache: read it fresh under its write lock, let `change` edit
/// it, write it back atomically, and regenerate the `dead-links.org` worksheet from the result —
/// all before any other writer can read. Returns the cache as written.
///
/// The cache has writers in two kernels and two processes — the room's keep / remove / purge
/// (serving kernel), the link-check pass (the server's maintenance kernel, or `cms-linkcheck`) —
/// so every write is a merge onto what is on disk NOW, never a copy loaded earlier. The worksheet
/// is rewritten inside the same lock so it can never describe an older cache than the one beside
/// it.
fn update_status(
    path: &std::path::Path,
    now: u64,
    change: impl FnOnce(&mut HashMap<String, Status>),
) -> std::io::Result<HashMap<String, Status>> {
    crate::filelock::with_lock(path, || {
        let mut cache = load_status(path);
        change(&mut cache);
        save_status(path, &cache)?;
        write_report(path, &cache, now);
        Ok(cache)
    })?
}

/// What a link-check pass has learned, kept apart from the cache it was computed against, so it
/// can be merged onto whatever the cache holds when it is written — see [`PassLedger::write`].
struct PassLedger {
    /// The URLs the cache held when the pass loaded it, plus every URL this pass has since
    /// written. A URL in here that is now ABSENT from the cache was removed by someone else
    /// mid-pass (a purge, a per-card remove) — and must stay removed.
    known: HashSet<String>,
    /// Each checked URL's new status, computed by [`merge`] against the pass's starting copy.
    learned: HashMap<String, Status>,
}

impl PassLedger {
    fn new(start: &HashMap<String, Status>) -> Self {
        Self {
            known: start.keys().cloned().collect(),
            learned: HashMap::new(),
        }
    }

    /// Merge what the pass learned onto the cache AS IT IS ON DISK, under its lock. Per entry:
    ///
    /// - the outcome is the pass's — the reachability evidence is what it is there to learn;
    /// - the human's decision is the disk's: `kept_at` is never taken from the pass's copy, since a
    ///   keep clicked while the pass ran exists only on disk (the higher of the two is kept, so a
    ///   decision can never be lowered by this write);
    /// - a URL the pass knew about that is now gone from disk was purged or removed meanwhile, and
    ///   is NOT written back.
    ///
    /// `prune` drops the cache entries for bookmarks no longer in the file — limited to URLs this
    /// pass knew at its start, so an entry another writer added under a newer bookmark list is
    /// never pruned on the strength of this pass's older one.
    fn write(
        &mut self,
        path: &std::path::Path,
        now: u64,
        prune: Option<&HashSet<&str>>,
    ) -> std::io::Result<HashMap<String, Status>> {
        let known = &self.known;
        let learned = &mut self.learned;
        let written = update_status(path, now, |disk| {
            learned.retain(|url, _| disk.contains_key(url) || !known.contains(url));
            for (url, status) in learned.iter() {
                let mut entry = status.clone();
                entry.kept_at = disk
                    .get(url)
                    .map_or(entry.kept_at, |d| d.kept_at.max(entry.kept_at));
                disk.insert(url.clone(), entry);
            }
            if let Some(current) = prune {
                disk.retain(|url, _| current.contains(url.as_str()) || !known.contains(url));
            }
        })?;
        self.known.extend(self.learned.keys().cloned());
        Ok(written)
    }
}

/// The one-line summary a pass returns (and the shape the in-room indicator reads).
pub struct Summary {
    pub checked: usize,
    pub nxdomain: usize,
    pub gone: usize,
    pub unreachable: usize,
    pub refused: usize,
}

impl Summary {
    fn line(&self) -> String {
        format!(
            "link-check: {} dead domains · {} gone (removable) · {} unreachable (flagged) · \
             {} refused at the edge (unverified) · checked {}",
            self.nxdomain, self.gone, self.unreachable, self.refused, self.checked
        )
    }
}

/// The live run state, written to a small meta file beside the status cache so the in-room
/// indicator can show progress while a pass runs (the per-URL status blob has no notion of "now
/// running"). Cheap to write; read on each status poll.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Meta {
    pub running: bool,
    pub checked: usize,
    pub total: usize,
    /// Unix seconds of the last progress tick — a liveness heartbeat. A `running: true` meta with a
    /// stale heartbeat is a pass that was killed before it could clear the flag (see
    /// `STALE_META_SECS`).
    #[serde(default)]
    pub heartbeat: u64,
    /// Unix seconds the last pass finished.
    #[serde(default)]
    pub finished_at: u64,
}

/// The meta file path (beside the status cache).
fn meta_path(status_path: &std::path::Path) -> PathBuf {
    status_path.with_file_name("cms-linkcheck-meta.json")
}

fn write_meta(path: &std::path::Path, meta: &Meta) {
    if let Ok(bytes) = serde_json::to_vec(meta) {
        let _ = std::fs::write(path, bytes);
    }
}

fn read_meta(path: &std::path::Path) -> Meta {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The status cache's name in the ikigai data home. `dead-links.org` and
/// `cms-linkcheck-meta.json` are *derived* from the resolved path ([`meta_path`],
/// [`write_report`]) rather than spelled again, so this is the only stem to state.
const STATUS_STEM: &str = "cms-linkstatus.json";

/// The default status file in the ikigai data home, WITHOUT creating the dir — the
/// reader-side default; the configured path is threaded to every consumer so a view always
/// resolves the same file the pass writes.
///
/// `None` when `HOME` is unset or empty. That is the point of the `Option`: the spelling
/// this replaces joined onto an empty path, so a process started without `HOME` wrote its
/// status cache to a working-directory-relative `.ikigai/` and the room read the real data
/// home and found nothing.
pub fn default_status_file() -> Option<PathBuf> {
    ikigai_core::config::data_path(STATUS_STEM)
}

/// [`default_status_file`] with the home passed in — the pure form, and the only testable one,
/// since the process environment is global and `set_var` races the harness's threads. Public
/// as the twin of [`crate::tagstore::TagPaths::in_state_dir`]: a caller that was handed a home
/// (a tempdir standing in for `$HOME`, a per-tenant root) resolves the cache under it here
/// rather than joining the data directory's name for itself.
pub fn status_file_in(home: &std::path::Path) -> Option<PathBuf> {
    ikigai_core::config::data_home_from(Some(home.as_os_str().to_os_string()))
        .and_then(|dir| ikigai_core::config::data_path_in(&dir, STATUS_STEM))
}

// ---- the pass endpoint -------------------------------------------------------------------------

/// `urn:cms:linkcheck` — run the link-check pass. Sourcing it lists every bookmark, checks each,
/// reconciles the persisted status at `status_path`, writes a `dead-links.org` review beside it,
/// and returns the summary line. Idempotent-ish: the week-cache + reconcile skip fresh URLs.
pub struct LinkCheckPass {
    pub status_path: PathBuf,
}

#[async_trait]
impl Endpoint for LinkCheckPass {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        let now = unix_now();
        let bookmarks = list_bookmarks(inv).await?;
        // The pass's starting copy: what `fresh` and `merge` judge against. It is never written
        // back — what the pass learns goes through `PassLedger`, onto the cache as it is then.
        let cache = load_status(&self.status_path);
        let mut ledger = PassLedger::new(&cache);

        // A URL is skipped this run if it was ok within the week — or if the human has decided to
        // keep it, which demotes it from "re-check every run" (what broken links get) to the same
        // weekly background curiosity an ok link gets. That matters in wall-clock terms: a kept
        // bot-walled link costs a full TOTAL_TIMEOUT stall every single pass otherwise.
        let fresh = |url: &str| {
            matches!(cache.get(url), Some(s)
                if (s.status == "ok" || kept(s)) && now.saturating_sub(s.checked_at) < WEEK_SECS)
        };
        // Optional `limit` — check at most N of the non-fresh URLs (handy for a subset run).
        let limit = limit_arg(inv, usize::MAX)?;
        let to_check: Vec<&(String, String, String)> = bookmarks
            .iter()
            .filter(|(_, url, _)| !fresh(url))
            .take(limit)
            .collect();

        // Live run state for the in-room indicator.
        let meta = meta_path(&self.status_path);
        write_meta(
            &meta,
            &Meta {
                running: true,
                checked: 0,
                total: to_check.len(),
                heartbeat: now,
                finished_at: 0,
            },
        );

        run_checks(
            inv,
            &to_check,
            &cache,
            &mut ledger,
            &self.status_path,
            &meta,
            now,
        )
        .await;
        // Drop status for bookmarks that no longer exist, in the same locked write as the rest.
        let current: HashSet<&str> = bookmarks.iter().map(|(_, u, _)| u.as_str()).collect();
        let cache = ledger
            .write(&self.status_path, now, Some(&current))
            .map_err(|e| Error::Endpoint(format!("write the link status cache: {e}")))?;
        write_meta(
            &meta,
            &Meta {
                running: false,
                checked: to_check.len(),
                total: to_check.len(),
                heartbeat: unix_now(),
                finished_at: unix_now(),
            },
        );
        let b = buckets(&cache, now);
        let summary = Summary {
            checked: to_check.len(),
            nxdomain: b.nxdomain.len(),
            gone: b.gone.len(),
            unreachable: b.durable.len() + b.observing.len(),
            refused: b.refused.len(),
        };
        Ok(Representation::new(
            ReprType::new("text/plain"),
            summary.line().into_bytes(),
        ))
    }

    fn name(&self) -> &str {
        "cms-linkcheck"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:linkcheck")
            .summary(
                "Run the link-check pass: HEAD-check every bookmark (a HEAD 404 confirmed by a \
                 GET before it counts as gone), reconcile the persisted status, and write the \
                 dead-links review. Returns a summary line.",
            )
            .verb(Verb::Source)
            .input(
                ikigai_core::ArgSpec::new("limit")
                    .summary("check at most N of the non-fresh URLs (a subset run)")
                    .class(crate::native::XSD_INTEGER)
                    .optional(),
            )
            .output("text/plain")
            // It dereferences the web, so it needs a net grant (the inner urn:http:head enforces it).
            .requires("urn:cap:net:*")
    }
}

/// A pass's optional `limit`: absent is `default`, a non-negative integer is that bound, and
/// anything else is REFUSED. A bound must refuse, not truncate: `limit=2x` (a typo for 2) used to
/// parse as "no limit" and run the whole link-check pass — every bookmark HEAD-checked — and
/// tag-suggest silently fell back to its default.
fn limit_arg(inv: &Invocation<'_>, default: usize) -> Result<usize> {
    match inv.inline_str("limit") {
        Err(Error::MissingArgument(_)) => Ok(default),
        Err(e) => Err(e),
        Ok(s) => s
            .trim()
            .parse::<usize>()
            .map_err(|_| Error::InvalidArgument {
                name: "limit".to_string(),
                detail: format!("`{s}` is not a non-negative integer"),
            }),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `(subject IRI, url, title)` for every bookmark carrying an http(s) `dc:identifier`, deduped.
/// Constrained to `cms:Bookmark` — books carry SYNTHETIC OpenLibrary-search identifiers and
/// presentations carry deck-server links; checking either is pointless (generated, can't rot)
/// and hammers one host per type (a real OL connection-block, seen live 2026-08-01).
async fn list_bookmarks(inv: &Invocation<'_>) -> Result<Vec<(String, String, String)>> {
    let query = "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
         PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
         SELECT ?s ?u ?t WHERE { ?s a cms:Bookmark ; dc:identifier ?u . \
         FILTER(STRSTARTS(STR(?u), \"http\")) OPTIONAL { ?s dc:title ?t } }";
    let request = Request::new(
        Verb::Source,
        Iri::parse("urn:sparql:select").expect("valid IRI"),
    )
    .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec()))
    .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()));
    let repr = inv.issue(request).await?;
    let json: serde_json::Value =
        serde_json::from_slice(&repr.bytes).unwrap_or(serde_json::Value::Null);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(rows) = json["results"]["bindings"].as_array() {
        for r in rows {
            let (Some(s), Some(u)) = (r["s"]["value"].as_str(), r["u"]["value"].as_str()) else {
                continue;
            };
            if !seen.insert(u.to_string()) {
                continue;
            }
            let t = r["t"]["value"].as_str().unwrap_or(u);
            out.push((s.to_string(), u.to_string(), t.to_string()));
        }
    }
    Ok(out)
}

/// Run every item as a parked future bounded at [`CONCURRENCY`] in flight, folding each outcome into
/// `cache` **as it lands** — updating the meta heartbeat each tick, and persisting the status cache
/// every [`CHECKPOINT_EVERY`] completions. Streaming (not collect-then-apply) is what makes an
/// interrupted pass keep its progress: the cache on disk is never more than `CHECKPOINT_EVERY` checks
/// behind, and the heartbeat lets the reader tell a live pass from a killed one.
async fn run_checks(
    inv: &Invocation<'_>,
    items: &[&(String, String, String)],
    cache: &HashMap<String, Status>,
    ledger: &mut PassLedger,
    status_path: &std::path::Path,
    meta: &std::path::Path,
    now: u64,
) {
    let total = items.len();
    let done = AtomicUsize::new(0);
    // Own the `(index, url)` pairs so each future borrows only `inv`/`done` (one clear lifetime),
    // not the slice of borrows — a borrowed stream item trips a higher-ranked-lifetime "FnOnce is
    // not general enough" under the `async_trait`-boxed `invoke`.
    let work: Vec<(usize, String)> = items
        .iter()
        .enumerate()
        .map(|(i, it)| (i, it.1.clone()))
        .collect();
    let mut results = futures::stream::iter(work)
        .map(|(i, url)| check_one(inv, &done, total, i, url))
        .buffer_unordered(CONCURRENCY);
    while let Some((idx, outcome)) = results.next().await {
        let (subject, url, title) = items[idx];
        let entry = merge(cache.get(url), subject, url, title, &outcome, now);
        ledger.learned.insert(url.clone(), entry);
        let n = done.load(Ordering::Relaxed);
        // A tiny meta write each tick keeps the heartbeat fresh (cheap); a full status checkpoint
        // only every CHECKPOINT_EVERY (the bigger write).
        write_meta(
            meta,
            &Meta {
                running: true,
                checked: n,
                total,
                heartbeat: unix_now(),
                finished_at: 0,
            },
        );
        if n.is_multiple_of(CHECKPOINT_EVERY) {
            // A checkpoint failure is not fatal: the final write retries everything learned.
            if let Err(e) = ledger.write(status_path, now, None) {
                eprintln!("link-check: checkpoint of the status cache failed: {e}");
            }
        }
    }
}

/// One item's check + progress log.
async fn check_one(
    inv: &Invocation<'_>,
    done: &AtomicUsize,
    total: usize,
    i: usize,
    url: String,
) -> (usize, Outcome) {
    let outcome = check(inv, &url).await;
    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
    match &outcome {
        Outcome::Gone(r) => eprintln!("[{n}/{total}] GONE    {url}  ({r})"),
        Outcome::Unreachable(r) => eprintln!("[{n}/{total}] unreach {url}  ({r})"),
        Outcome::Refused(r) => eprintln!("[{n}/{total}] refused {url}  ({r})"),
        Outcome::NxDomain => {
            eprintln!("[{n}/{total}] nxdom   {url}  (unconfirmed until a later run agrees)")
        }
        Outcome::Alive => {}
    }
    (i, outcome)
}

/// One reachability check, retrying a transient failure once after a short backoff — so a
/// rate-limited or DNS-hiccup request that fails on the first try gets a second chance to come back
/// `ok` instead of being flagged unreachable. Only `Unreachable` is transient; `Gone`/`Alive` are
/// final, and so is `Refused`: a door that was shut in our face is not a coin flip, and retrying it
/// costs another whole [`TOTAL_TIMEOUT`] stall for an answer we already have. The delay is via
/// `futures-timer`, so it works whether the pass is driven by tokio or by the `urn:time` timer
/// thread.
async fn check(inv: &Invocation<'_>, url: &str) -> Outcome {
    match check_once(inv, url).await {
        Outcome::Unreachable(_) => {
            futures_timer::Delay::new(RETRY_BACKOFF).await;
            check_once(inv, url).await
        }
        final_outcome => final_outcome,
    }
}

/// A single reachability check. The cheap first pass is `urn:http:head`+`Exists` (cacheable a week):
/// `"true"` = alive, a **transient** error = unreachable, a **permanent** one (a status the server
/// answered with) = alive (a HEAD-hostile but live site isn't condemned). A `"false"` (HEAD 404/410)
/// is NOT trusted on its own — **many servers 404 a HEAD but serve a GET** — so we confirm with a
/// real GET before ever concluding `gone`. Only a GET that *also* 404s is a removal candidate.
async fn check_once(inv: &Invocation<'_>, url: &str) -> Outcome {
    let request = Request::new(
        Verb::Exists,
        Iri::parse("urn:http:head").expect("valid IRI"),
    )
    .with_arg("url", ArgRef::Inline(url.as_bytes().to_vec()))
    .with_arg(
        "max_age",
        ArgRef::Inline(WEEK_SECS.to_string().into_bytes()),
    );
    match inv.issue(request).await {
        Ok(repr) => match repr.bytes.as_slice() {
            b"true" => Outcome::Alive,
            b"false" => confirm_gone_with_get(inv, url).await,
            other => {
                Outcome::Unreachable(format!("unexpected: {}", String::from_utf8_lossy(other)))
            }
        },
        Err(e) if e.is_transient() => transport_outcome(e.to_string()),
        Err(e) => answered_failure(e),
    }
}

/// A non-transient failure: a status the server answered with, so the link is alive — except a
/// redirect chain ikigai-http's endpoint gave up on (a loop past its hop limit, or a `Location`
/// that does not parse). The transport used to follow redirects itself and reported a loop as a
/// failure past the door ([`REFUSED_MARKER`]); the endpoint follows them now (ledger #3466) and
/// reports it as a plain endpoint error, which would read as alive. A server that only ever
/// redirects never produced an answer about the page, so it stays `refused`, as the review says.
fn answered_failure(e: Error) -> Outcome {
    match e {
        Error::Endpoint(why)
            if why.starts_with("too many redirects") || why.starts_with("invalid redirect") =>
        {
            Outcome::Refused(why)
        }
        _ => Outcome::Alive,
    }
}

/// Read the transport's tag off a transient failure. A tagged definitive DNS no-such-host says the
/// domain is gone NOW and no observation period earns it back (the purge itself stays
/// human-confirmed and backup-first, so the fast path only skips the 7-day wait); a tagged
/// [`REFUSED_MARKER`] says we reached a server that would not answer, which is never evidence of
/// death; anything else is a plain couldn't-connect, observed across runs before it can ever become
/// purge-eligible.
fn transport_outcome(text: String) -> Outcome {
    if text.contains(NXDOMAIN_MARKER) {
        Outcome::NxDomain
    } else if text.contains(REFUSED_MARKER) {
        Outcome::Refused(clean_reason(&text))
    } else {
        Outcome::Unreachable(clean_reason(&text))
    }
}

/// Tidy a transport error for human eyes. The classifier's markers are an internal channel between
/// the transport and [`transport_outcome`] — they must not reach the card, where they read as
/// noise; likewise the wrapper prefixes the error picks up on its way up through the kernel. What
/// is left is the part that actually says what happened, which is what the review is for.
fn clean_reason(text: &str) -> String {
    let mut r = text
        .replace(NXDOMAIN_MARKER, "")
        .replace(REFUSED_MARKER, "");
    for prefix in [
        "unavailable: ",
        "http transport: ",
        "error sending request: ",
    ] {
        while let Some(rest) = r.trim_start().strip_prefix(prefix) {
            r = rest.to_string();
        }
    }
    r.trim().to_string()
}

/// A HEAD said 404/410 — but HEAD is unreliable (plenty of live servers reject it with a 404 while
/// serving the same URL on GET). Ask the authority: a real `urn:http:get`. A GET that succeeds means
/// the page is live (HEAD-hostile, not gone); a GET that *also* 404s (`Error::NotFound`) is a genuine
/// `gone`; a transient GET error is `unreachable`; any other answered status (403/400/…) means the
/// resource is there, just not fetchable this way — not gone.
///
/// "Transient" is `Error::is_transient()`, which ikigai-http 0.3.0 narrowed (ledger #1546): an
/// answered 429 is `RetryAfter` and an answered 500 is `Endpoint`, neither transient, so both fall
/// to the "answered, therefore there" arm and the link is `ok`. Under 0.2.0 both were `Unavailable`
/// and the link went `unreachable` (and was retried once). A 502, or a 503 with no `Retry-After`,
/// is still `Unavailable`, still transient, still `unreachable`.
async fn confirm_gone_with_get(inv: &Invocation<'_>, url: &str) -> Outcome {
    let request = Request::new(Verb::Source, Iri::parse("urn:http:get").expect("valid IRI"))
        .with_arg("url", ArgRef::Inline(url.as_bytes().to_vec()))
        .with_arg(
            "max_age",
            ArgRef::Inline(WEEK_SECS.to_string().into_bytes()),
        );
    match inv.issue(request).await {
        Ok(_) => Outcome::Alive,
        Err(Error::NotFound(_)) => Outcome::Gone("HTTP 404/410 (GET-confirmed)".to_string()),
        Err(e) if e.is_transient() => transport_outcome(e.to_string()),
        Err(e) => answered_failure(e),
    }
}

/// Fold a check outcome into the prior status, carrying forward sustained-deadness tracking.
fn merge(
    prev: Option<&Status>,
    subject: &str,
    url: &str,
    title: &str,
    outcome: &Outcome,
    now: u64,
) -> Status {
    // A `keep` is a decision about the LINK, not about this check, so it rides through every later
    // outcome — including a recovery to ok and a later 404. Losing it here is the one way the
    // escape hatch could silently stop working, so it is carried in the constructor itself.
    let kept_at = prev.map(|p| p.kept_at).unwrap_or(0);
    let base = |status: &str, reason: String, first: u64, count: u32| Status {
        url: url.to_string(),
        subject: subject.to_string(),
        title: title.to_string(),
        status: status.to_string(),
        reason,
        checked_at: now,
        first_broken_at: first,
        broken_count: count,
        kept_at,
    };
    let (status, reason) = match outcome {
        Outcome::Alive => return base("ok", String::new(), 0, 0),
        Outcome::Gone(r) => ("gone", r.clone()),
        Outcome::Unreachable(r) => ("unreachable", r.clone()),
        Outcome::Refused(r) => ("refused", r.clone()),
        Outcome::NxDomain => {
            // A domain already CONFIRMED dead stays confirmed on a further sighting, however soon
            // it comes: more evidence never lowers a verdict. (It did: a pass within 4h of the
            // confirming one — a restart, a manual run — re-ran the gap test against that run and
            // demoted the link back under observation, out of the dead-domain purge set.)
            let confirmed = prev.is_some_and(|p| {
                p.status == "nxdomain"
                    || (p.reason.contains("NXDOMAIN")
                        && now.saturating_sub(p.checked_at) >= NXDOMAIN_CONFIRM_GAP_SECS)
            });
            if confirmed {
                (
                    "nxdomain",
                    "domain no longer resolves (NXDOMAIN, confirmed across runs)".to_string(),
                )
            } else {
                ("unreachable", NXDOMAIN_REASON.to_string())
            }
        }
    };
    let still_broken = prev.map(|p| p.status != "ok" && p.first_broken_at > 0);
    let (first, count) = match (still_broken, prev) {
        (Some(true), Some(p)) => (p.first_broken_at, p.broken_count + 1),
        _ => (now, 1),
    };
    base(status, reason, first, count)
}

/// The broken links split by *what kind of evidence* stands behind them — the one partition the
/// review, the org worksheet, the indicator and the purge sets all speak. Sorted by URL. Links the
/// human has already [`kept`] appear in none of them: that decision is final.
struct Buckets<'a> {
    /// Confirmed-NXDOMAIN: the domain itself is gone. Removable in bulk.
    nxdomain: Vec<&'a Status>,
    /// GET-confirmed 404/410: the page is gone from a live server. Removable in bulk.
    gone: Vec<&'a Status>,
    /// Unreachable long enough to be offered for the reviewed purge ([`durably_unreachable`]).
    durable: Vec<&'a Status>,
    /// Unreachable, but not yet sustained — tracked, not offered.
    observing: Vec<&'a Status>,
    /// Reached a server that refused to answer. **Never removable**, at any age — reported so the
    /// human can judge it, since only a human can (open it in a browser and look).
    refused: Vec<&'a Status>,
}

fn buckets<'a>(cache: &'a HashMap<String, Status>, now: u64) -> Buckets<'a> {
    let mut b = Buckets {
        nxdomain: Vec::new(),
        gone: Vec::new(),
        durable: Vec::new(),
        observing: Vec::new(),
        refused: Vec::new(),
    };
    for s in cache.values().filter(|s| !kept(s)) {
        match s.status.as_str() {
            "nxdomain" => b.nxdomain.push(s),
            "gone" => b.gone.push(s),
            "refused" => b.refused.push(s),
            "unreachable" if durably_unreachable(s, now) => b.durable.push(s),
            "unreachable" => b.observing.push(s),
            _ => {}
        }
    }
    for v in [
        &mut b.nxdomain,
        &mut b.gone,
        &mut b.durable,
        &mut b.observing,
        &mut b.refused,
    ] {
        v.sort_by(|a, b| a.url.cmp(&b.url));
    }
    b
}

/// How a broken link's *duration* may be spoken about. Time only compounds evidence you already
/// have: nine days of confirmed 404s is nine days dead, but nine days of being turned away at the
/// edge is nine repetitions of "I was refused at the door" — the renderer must not upgrade that to
/// a verdict. So only the two confirmed-dead statuses get to say "dead"; the rest say what actually
/// happened and are labelled unverified.
fn age_phrase(status: &str, days: u64) -> String {
    match status {
        "gone" => format!("dead {days}d"),
        "nxdomain" => format!("domain gone {days}d"),
        "refused" => format!("unverified — refused at the edge for {days}d"),
        _ => format!("unverified — unreachable for {days}d"),
    }
}

/// (Re)write the `dead-links.org` worksheet beside the status cache from the *current* cache — so
/// it stays in step with the room. Called at the end of every pass AND right after a purge (the
/// purge prunes the cache, so regenerating here keeps the worksheet from lagging the removal).
fn write_report(status_path: &std::path::Path, cache: &HashMap<String, Status>, now: u64) {
    let path = status_path.with_file_name("dead-links.org");
    let _ = crate::filelock::write_atomic(&path, report(&buckets(cache, now), now).as_bytes());
}

/// The human-readable review as an org file, one section per **kind of evidence** so the worksheet
/// tells the same story as the room — and, critically, so the two confirmed-dead sections are not
/// filed next to the two unverified ones under a heading that calls them all dead.
fn report(b: &Buckets<'_>, now: u64) -> String {
    let mut s = String::from("#+TITLE: Broken bookmarks — link check\n\n");
    let mut section = |title: &str, items: &[&Status], note: &str| {
        s.push_str(&format!("* {title}: {}\n", items.len()));
        if !note.is_empty() {
            s.push_str(&format!("  # {note}\n"));
        }
        for it in items {
            s.push_str(&format!("** [[{}][{}]]\n", it.url, org_safe(&it.title)));
            let days = now.saturating_sub(it.first_broken_at) / 86_400;
            s.push_str(&format!(
                "   {} · {} · {} · checked {}×\n",
                it.status,
                org_safe(&it.reason),
                age_phrase(&it.status, days),
                it.broken_count
            ));
        }
        s.push('\n');
    };
    section(
        "Dead domains — removable",
        &b.nxdomain,
        "the domain itself no longer resolves (NXDOMAIN, confirmed by two sightings ≥4h apart)",
    );
    section(
        "Gone — removable",
        &b.gone,
        "HTTP 404/410, GET-confirmed: the server is up and says the page is not there",
    );
    section(
        "Unreachable, durable — removal-eligible",
        &b.durable,
        "couldn't connect across ≥3 checks over ≥7 days — offered for the reviewed unreachable purge",
    );
    section(
        "Unreachable, under observation — not yet eligible",
        &b.observing,
        "connection/timeout/DNS errors, but not yet sustained (need 3 failed checks over a week)",
    );
    section(
        "Refused at the edge — UNVERIFIED, never removable",
        &b.refused,
        "a server answered the door and then refused to answer the request (bot mitigation, a \
         rejected TLS certificate, a reset, a redirect loop). The host is up, so this says nothing \
         about whether the page still exists — however long it has gone on. Open one in a browser: \
         if it loads, press Keep in the reading room and it stops coming back.",
    );
    s
}

fn org_safe(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
        .replace('[', "(")
        .replace(']', ")")
}

// ---- the in-room status view -------------------------------------------------------------------

/// `urn:cms:linkstatus` — a small HTML fragment for the room's live link-check indicator. While a
/// pass runs it shows progress (`checking links… 1,240 / 5,373`); otherwise it shows the last
/// run's tally from the persisted status (`links: 650 gone · 638 unreachable · checked 2h ago`);
/// nothing before the first run. Reads the meta + status files (the threaded path) — it does
/// no network, so it can live in the serving kernel and be polled by htmx.
pub struct LinkStatusView {
    /// The status file the link-check pass writes (threaded from the same config).
    pub status_path: PathBuf,
}

#[async_trait]
impl Endpoint for LinkStatusView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        crate::native::serves(inv, &self.describe())?;
        let status_path = &self.status_path;
        let meta = read_meta(&meta_path(status_path));
        let cache = load_status(status_path);
        let html = status_fragment(&meta, &cache, unix_now());
        Ok(Representation::new(
            ReprType::new("text/html").with_param("charset", "utf-8"),
            html.into_bytes(),
        ))
    }

    fn name(&self) -> &str {
        "cms-linkstatus"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:linkstatus")
            .summary("The room's live link-check indicator: a small HTML fragment of the run progress or the last-run tally.")
            .verb(Verb::Source)
            .output(crate::native::HTML)
            // Reads the private status cache with std::fs: nothing but this declaration gates it.
            .requires(crate::native::FS_READ)
    }
}

/// Render the indicator fragment: run progress while a pass is running, else the last-run tally
/// from the persisted status, else empty (never run).
fn status_fragment(meta: &Meta, cache: &HashMap<String, Status>, now: u64) -> String {
    // `running` only counts if the heartbeat is fresh — a hard-killed pass leaves `running: true`
    // frozen, so an aged-out heartbeat means "interrupted", and we fall through to the last tally.
    let live = meta.running && now.saturating_sub(meta.heartbeat) <= STALE_META_SECS;
    if live {
        return format!(
            "<span class=\"cms-linkcheck running\">checking links… {} / {}</span>",
            group(meta.checked),
            group(meta.total)
        );
    }
    if cache.is_empty() {
        return String::new();
    }
    // Two numbers, split on the line that matters: what we have evidence is dead, and what merely
    // failed to answer us. Summing them into one "broken" count is what the review was doing wrong.
    let b = buckets(cache, now);
    let last = cache.values().map(|s| s.checked_at).max().unwrap_or(0);
    format!(
        "<span class=\"cms-linkcheck\">links: {} dead · {} unverified · checked {}</span>",
        group(b.nxdomain.len() + b.gone.len()),
        group(b.durable.len() + b.observing.len() + b.refused.len()),
        ago(now, last),
    )
}

/// `urn:cms:review` — the suggested-deletes review as an htmx card fragment. Reads the persisted
/// status: the **removable** set (`gone` = HTTP 404/410) becomes cards, and the count of **flagged**
/// `unreachable` links rides in the header (they're surfaced but never auto-removed — connection
/// errors are too unreliable). A view is a query; here the query is the removable set. Read-only —
/// the authorized purge is a separate action.
pub struct ReviewView {
    /// The status file the link-check pass writes (threaded from the same config).
    pub status_path: PathBuf,
}

#[async_trait]
impl Endpoint for ReviewView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        crate::native::serves(inv, &self.describe())?;
        let cache = load_status(&self.status_path);
        let now = unix_now();
        let xml = review_xml(&buckets(&cache, now), now);
        let req = Request::new(
            Verb::Source,
            Iri::parse("urn:xslt:transform").expect("valid IRI"),
        )
        .with_arg("content", ArgRef::Inline(xml.into_bytes()))
        .with_arg(
            "stylesheet",
            ArgRef::Inline(b"urn:cms:style:review".to_vec()),
        );
        let out = inv.issue(req).await?;
        // NOT cacheable: this reads the status file directly (std::fs, not through the kernel), so
        // there's no golden thread to invalidate it — a cached fragment would freeze at its first
        // render and keep showing already-purged links. Recompute every resolve (a cheap file read).
        Ok(Representation::new(
            ReprType::new("text/html").with_param("charset", "utf-8"),
            out.bytes,
        ))
    }

    fn name(&self) -> &str {
        "cms-review"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:review")
            .summary("The suggested-deletes review: the link-check removal candidates rendered as cards.")
            .verb(Verb::Source)
            .output(crate::native::HTML)
            // Reads the private status cache with std::fs: nothing but this declaration gates it.
            .requires(crate::native::FS_READ)
    }
}

/// Build the review doc (`urn:cms:review#`): a `<section>` per **removal** set (each carrying its
/// own purge action + call-to-action), then a `<flagged>` block per unverified category (same
/// cards, deliberately NO bulk action — nothing here has evidence behind it), plus a `<note>` for
/// the count still under observation. Each block is emitted only when non-empty, so the xrust
/// stylesheet needs no conditionals — it just renders whatever exists (and `<empty/>` when the
/// removal sets are all empty).
fn review_xml(b: &Buckets<'_>, now: u64) -> String {
    let mut s = String::from("<review xmlns=\"urn:cms:review#\">");
    if b.nxdomain.is_empty() && b.gone.is_empty() && b.durable.is_empty() {
        s.push_str("<empty/>");
    } else {
        if !b.nxdomain.is_empty() {
            section_xml(
                &mut s,
                &b.nxdomain,
                now,
                &format!(
                    "{} dead domains — the name no longer resolves (NXDOMAIN, confirmed)",
                    group(b.nxdomain.len())
                ),
                RemovalSet::NxDomain.iri(),
                "Remove Dead Domains…",
            );
        }
        if !b.gone.is_empty() {
            section_xml(
                &mut s,
                &b.gone,
                now,
                &format!(
                    "{} removable — the page is gone from a live server (HTTP 404/410)",
                    group(b.gone.len())
                ),
                RemovalSet::Gone.iri(),
                "Purge dead links…",
            );
        }
        if !b.durable.is_empty() {
            section_xml(
                &mut s,
                &b.durable,
                now,
                &format!(
                    "{} durably unreachable — failed ≥3 checks over ≥7 days",
                    group(b.durable.len())
                ),
                RemovalSet::DurableUnreachable.iri(),
                "Purge unreachable…",
            );
        }
    }
    if !b.refused.is_empty() {
        flagged_xml(
            &mut s,
            &b.refused,
            now,
            &format!(
                "{} refused at the edge — UNVERIFIED, not removal candidates. A server answered \
                 the door and then refused the request (bot mitigation, a rejected certificate, a \
                 reset). The host is up, so however long this has gone on it is not evidence the \
                 page is gone. Open one: if it loads, press keep.",
                group(b.refused.len())
            ),
        );
    }
    if !b.observing.is_empty() {
        s.push_str("<note>");
        s.push_str(&html_text(&format!(
            "{} more unreachable under observation — not yet eligible (need 3 failed checks \
             over a week).",
            group(b.observing.len())
        )));
        s.push_str("</note>");
    }
    s.push_str("</review>");
    s
}

/// Emit one `<section>` (header label + purge action + call-to-action) wrapping its item cards. The
/// section `kind` (for card colour) is the items' shared status.
fn section_xml(s: &mut String, items: &[&Status], now: u64, label: &str, action: &str, cta: &str) {
    s.push_str("<section kind=\"");
    s.push_str(&attr(&items[0].status));
    s.push_str("\" label=\"");
    s.push_str(&attr(label));
    s.push_str("\" action=\"");
    s.push_str(&attr(action));
    s.push_str("\" cta=\"");
    s.push_str(&attr(cta));
    s.push_str("\">");
    items_xml(s, items, now);
    s.push_str("</section>");
}

/// Emit one `<flagged>` block: the same cards under a header with **no bulk action**. A separate
/// element rather than a `<section>` with an empty action, because the stylesheet has no
/// conditionals — the absence of a purge button has to be structural.
fn flagged_xml(s: &mut String, items: &[&Status], now: u64, label: &str) {
    s.push_str("<flagged kind=\"");
    s.push_str(&attr(&items[0].status));
    s.push_str("\" label=\"");
    s.push_str(&attr(label));
    s.push_str("\">");
    items_xml(s, items, now);
    s.push_str("</flagged>");
}

/// The item cards shared by both block kinds. `age` is the server-phrased duration (see
/// [`age_phrase`]) — the stylesheet must not be the thing that decides whether "9d" means dead.
/// `enc` is the percent-encoded URL for the per-card action routes, so the stylesheet never has to
/// escape a URL into JSON (xrust has no string functions).
fn items_xml(s: &mut String, items: &[&Status], now: u64) {
    for it in items {
        let days = now.saturating_sub(it.first_broken_at) / 86_400;
        s.push_str("<item status=\"");
        s.push_str(&attr(&it.status));
        s.push_str("\" reason=\"");
        s.push_str(&attr(&it.reason));
        s.push_str("\" age=\"");
        s.push_str(&attr(&age_phrase(&it.status, days)));
        s.push_str("\" enc=\"");
        s.push_str(&attr(&url_segment(&it.url)));
        s.push_str("\" url=\"");
        s.push_str(&attr(&it.url));
        s.push_str("\" title=\"");
        s.push_str(&attr(&it.title));
        s.push_str("\"/>");
    }
}

// ---- the authorized purge ----------------------------------------------------------------------

/// `urn:cms:purge` — the reviewed removal. Resolving it with `Source` returns the confirm prompt
/// (safe, idempotent); with `Sink` it *executes*: back up the bookmarks file, strike the confirmed
/// removal candidates (`gone` + confirmed-`unreachable`) by URL, and write it back **through the
/// kernel** — which cuts the bookmarks golden thread, so the derived graph re-derives and the room
/// refreshes live. The HTTP face only reaches the `Sink` on an authenticated `POST /purge`.
pub struct PurgeView {
    /// Which reviewed set this instance strikes (`gone` vs durably-`unreachable`).
    pub set: RemovalSet,
    /// The `urn:cms:src:{subpath}` IRI of the bookmarks file (what `BookmarkGraph` reads).
    pub bookmarks_iri: String,
    /// The `urn:cms:src:{subpath}.bak` IRI the old content is backed up to. Each set uses its own
    /// backup file so purging one doesn't clobber the other's backup.
    pub bak_iri: String,
    /// The status file the link-check pass writes (threaded from the same config).
    pub status_path: PathBuf,
}

#[async_trait]
impl Endpoint for PurgeView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        crate::native::serves(inv, &self.describe())?;
        if inv.request.verb == Verb::Sink {
            self.execute(inv).await
        } else {
            Ok(fragment(self.confirm_html()))
        }
    }

    fn name(&self) -> &str {
        match self.set {
            RemovalSet::NxDomain => "cms-purge-domains",
            RemovalSet::Gone => "cms-purge",
            RemovalSet::DurableUnreachable => "cms-purge-unreachable",
        }
    }

    fn describe(&self) -> Description {
        // Two verbs, two contracts: the prompt is a read, the purge is the write. Per-verb
        // ActionSpecs, so each verb carries its own scope — the prompt the read floor (it
        // counts a private collection, so a signed-out visitor must not see it), the purge the
        // write scope.
        Description::new(self.set.iri())
            .summary(
                "Purge the reviewed removal set from the source file (Sink executes, Source \
                 returns the confirm prompt). Backs the file up first, then writes through the \
                 kernel so the graph re-derives.",
            )
            .action(
                ikigai_core::ActionSpec::new(Verb::Source)
                    .summary("the confirm prompt: the set's size, with Confirm and Cancel")
                    .output(crate::native::HTML)
                    // The size of a private collection's dead set, read from the status cache.
                    .requires(crate::native::FS_READ),
            )
            .action(
                ikigai_core::ActionSpec::new(Verb::Sink)
                    .summary("execute the purge; takes no body — the set is the persisted status")
                    .output(crate::native::HTML)
                    // It writes the bookmarks file (and its backup) through the fs resource.
                    .requires(crate::native::FS_WRITE),
            )
    }
}

impl PurgeView {
    /// The confirm prompt (Source): the candidate count + a Confirm/Cancel pair, worded per set.
    fn confirm_html(&self) -> String {
        let cache = load_status(&self.status_path);
        let now = unix_now();
        let n = self.set.candidates(&cache, now).len();
        if n == 0 {
            return "<div class=\"cms-purge\"><h2 class=\"cms-view-title\">Purge dead links</h2><p>Nothing to purge.</p>\
                <button hx-get=\"/r/urn:cms:review\">back</button></div>"
                .to_string();
        }
        let what = match self.set {
            RemovalSet::NxDomain => format!(
                "<b>{}</b> links whose <b>domain no longer resolves</b> (NXDOMAIN, confirmed by two \
                 sightings at least 4h apart — the name is gone from DNS, not just the page)",
                group(n)
            ),
            // Deliberately narrow: this button used to claim NXDOMAIN too, which made it the
            // single big red button for two quite different kinds of evidence.
            RemovalSet::Gone => format!(
                "<b>{}</b> links the server <b>answered 404/410</b> for (GET-confirmed — the host \
                 is up and says the page is not there)",
                group(n)
            ),
            RemovalSet::DurableUnreachable => format!(
                "<b>{}</b> durably-unreachable links (repeatedly couldn't connect across ≥3 checks \
                 over ≥7 days — almost all dead domains, but a rare persistently-slow site could \
                 still be alive)",
                group(n)
            ),
        };
        format!(
            "<div class=\"cms-purge\"><h2 class=\"cms-view-title\">Purge dead links</h2><p>Remove {what} from the bookmarks file? A backup is saved \
             first — this can't be undone from the room.</p>\
             <button class=\"cms-purge-go\" hx-post=\"{}\">Confirm purge</button> \
             <button hx-get=\"/r/urn:cms:review\">Cancel</button></div>",
            self.set.route()
        )
    }

    /// Execute (Sink): back up, strike, write through the kernel (→ live refresh), and drop the
    /// purged URLs from the status cache too.
    async fn execute(&self, inv: &Invocation<'_>) -> Result<Representation> {
        let status_path = self.status_path.clone();
        let now = unix_now();
        let cache = load_status(&status_path);
        // Owned URLs, so the cache borrow is released before we rewrite the cache below. The
        // candidate set is exactly this instance's reviewed set — `gone`, or durably-`unreachable`.
        let removable: HashSet<String> = self.set.candidates(&cache, now);
        if removable.is_empty() {
            return Ok(fragment(
                "<div class=\"cms-purge\"><h2 class=\"cms-view-title\">Purge dead links</h2><p>Nothing to purge.</p></div>".to_string(),
            ));
        }
        let refs: HashSet<&str> = removable.iter().map(String::as_str).collect();
        let removed = strike_bookmarks(inv, &self.bookmarks_iri, &self.bak_iri, &refs).await?;
        // The review view + indicator read the status cache (not the graph), so drop the purged
        // URLs from it too — otherwise they'd keep showing as candidates until the next pass prunes
        // them. A locked merge onto the cache as it is now (a pass may be writing it), which also
        // regenerates the dead-links.org worksheet so it doesn't lag the room.
        update_status(&status_path, now, |cache| {
            cache.retain(|url, _| !removable.contains(url))
        })
        .map_err(|e| Error::Endpoint(format!("write the link status cache: {e}")))?;
        Ok(fragment(format!(
            "<div class=\"cms-purge\"><h2 class=\"cms-view-title\">Purge dead links</h2><p>Removed <b>{}</b> dead links · backup saved. The room has \
             refreshed.</p><button hx-get=\"/r/urn:cms:tags\">back to the room</button></div>",
            group(removed)
        )))
    }
}

// ---- the per-card decisions ---------------------------------------------------------------------

/// Which single-link decision a [`LinkAction`] applies. These exist because classification can only
/// ever get the *classes* right, and a collection accumulates one-offs — a link the checker cannot
/// verify but a human can settle in two seconds by opening it.
#[derive(Clone, Copy)]
pub enum LinkDecision {
    /// Strike this one URL from the bookmarks file — same backup-first, write-through-the-kernel
    /// path the bulk purges use, just with a candidate set of exactly one.
    Remove,
    /// Reviewed and kept: never offer this URL again. Persisted as `kept_at` in the status cache
    /// so it survives every later pass (see [`Status::kept_at`] and `merge`).
    Keep,
}

/// `urn:cms:link-remove` / `urn:cms:link-keep` (Sink, arg `url`) — the per-card actions on the
/// review. Both are single-URL, both idempotent: doing it twice is not an error, it is a no-op with
/// the same answer, which is what a button on a page the user may double-click has to be.
pub struct LinkAction {
    pub decision: LinkDecision,
    /// The `urn:cms:src:{subpath}` IRI of the bookmarks file (what `BookmarkGraph` reads).
    pub bookmarks_iri: String,
    /// The `urn:cms:src:{subpath}.bak` IRI this action backs up to — its own file, so a one-off
    /// removal never clobbers a bulk purge's backup (each set keeps its own).
    pub bak_iri: String,
    /// The status file the link-check pass writes (threaded from the same config).
    pub status_path: PathBuf,
}

/// The URL a link action acts on: the named `url`, else the piped value / sink body `content`
/// (`… | urn:cms:link-remove`) — the pipeline convention, both spellings declared. Neither
/// present is `MissingArgument("url")`, the named spelling.
fn url_arg<'a>(inv: &'a Invocation<'_>) -> Result<&'a str> {
    match inv.inline_str("url") {
        Err(Error::MissingArgument(_)) => inv
            .inline_str("content")
            .map_err(|_| Error::MissingArgument("url".to_string())),
        other => other,
    }
}

#[async_trait]
impl Endpoint for LinkAction {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        crate::native::serves(inv, &self.describe())?;
        let url = url_arg(inv)?.to_string();
        match self.decision {
            LinkDecision::Remove => self.remove(inv, &url).await,
            LinkDecision::Keep => self.keep(&url),
        }
    }

    fn name(&self) -> &str {
        match self.decision {
            LinkDecision::Remove => "cms-link-remove",
            LinkDecision::Keep => "cms-link-keep",
        }
    }

    fn describe(&self) -> Description {
        let d = match self.decision {
            LinkDecision::Remove => Description::new("urn:cms:link-remove").summary(
                "Strike one reviewed URL from the bookmarks file (Sink executes). Backs the \
                 file up first, then writes through the kernel so the graph re-derives.",
            ),
            LinkDecision::Keep => Description::new("urn:cms:link-keep").summary(
                "Mark one URL reviewed-and-kept (Sink executes): it leaves every review bucket \
                 and every removal set, permanently, and drops to a weekly background re-check.",
            ),
        };
        // Both write a file: Remove rewrites the bookmarks source (and its backup) through the
        // fs resource, Keep rewrites the status cache and the dead-links worksheet on disk. The
        // scope is enforced by the kernel's pre-dispatch floor — which is exactly what an
        // undeclared Keep was missing: it used to declare nothing on the theory that a
        // declaration it "doesn't enforce" would lie, but declared IS enforced, at dispatch.
        d.verb(Verb::Sink)
            .input(
                ikigai_core::ArgSpec::new("url")
                    .summary(
                        "the bookmark URL to act on; falls back to piped `content` — one of the \
                         two must be present",
                    )
                    .class(crate::native::XSD_STRING)
                    .optional(),
            )
            .input(
                ikigai_core::ArgSpec::new("content")
                    .summary("the bookmark URL as piped content — the `… | urn:cms:link-*` form")
                    .class(crate::native::XSD_STRING)
                    .optional(),
            )
            .output(crate::native::HTML)
            .requires(crate::native::FS_WRITE)
    }
}

impl LinkAction {
    /// Remove one URL: back up, strike, write through the kernel (→ live refresh), drop it from the
    /// status cache, regenerate the worksheet. A URL that isn't in the file strikes nothing and
    /// writes nothing — an identical rewrite would cut the golden thread for no reason — but still
    /// reports success, because from the caller's side the link is gone either way.
    async fn remove(&self, inv: &Invocation<'_>, url: &str) -> Result<Representation> {
        let one: HashSet<&str> = std::iter::once(url).collect();
        strike_bookmarks(inv, &self.bookmarks_iri, &self.bak_iri, &one).await?;
        update_status(&self.status_path, unix_now(), |cache| {
            cache.remove(url);
        })
        .map_err(|e| Error::Endpoint(format!("write the link status cache: {e}")))?;
        Ok(fragment(
            "<span class=\"cms-card-done removed\">removed</span>".to_string(),
        ))
    }

    /// Keep one URL: stamp `kept_at` in the status cache and regenerate the worksheet. A URL with no
    /// cache entry is already invisible to the review, so there is nothing to stamp and nothing to
    /// fail about — the answer is the same either way.
    fn keep(&self, url: &str) -> Result<Representation> {
        let now = unix_now();
        update_status(&self.status_path, now, |cache| {
            if let Some(s) = cache.get_mut(url) {
                s.kept_at = now;
            }
        })
        .map_err(|e| Error::Endpoint(format!("write the link status cache: {e}")))?;
        Ok(fragment(
            "<span class=\"cms-card-done kept\">kept</span>".to_string(),
        ))
    }
}

/// How many times [`strike_bookmarks`] re-reads a file that changed under it before refusing.
const STRIKE_ATTEMPTS: usize = 3;

/// The lock [`strike_bookmarks`] holds for `bookmarks_iri`, one per file for the process's life.
/// An async lock, because it is held across the kernel reads and writes the strike awaits. It
/// covers this process only (the page server's tasks and its maintenance kernel); a writer outside
/// it is the case the re-read below exists for.
fn strike_lock(bookmarks_iri: &str) -> std::sync::Arc<futures::lock::Mutex<()>> {
    type Locks = std::sync::Mutex<HashMap<String, std::sync::Arc<futures::lock::Mutex<()>>>>;
    static LOCKS: std::sync::OnceLock<Locks> = std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Locks::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::sync::Arc::clone(locks.entry(bookmarks_iri.to_string()).or_default())
}

/// Strike `urls` from the bookmarks file AS IT IS NOW and write the result back through the
/// kernel, backing up exactly the text that was struck. Returns how many entries were struck; zero
/// writes nothing (an identical rewrite would cut the golden thread for no reason).
///
/// The bookmarks file has writers outside the room — org-capture, a Dropbox sync — so this never
/// strikes a copy read earlier: the jail is uncached (see `cms_spaces_with`), every read here is of
/// the disk, and the file is read AGAIN immediately before the write. If the two reads differ, an
/// edit landed in between, and writing the strike of the first would erase it; the strike is
/// recomputed on the newer text instead (striking is by URL, so recomputing IS the merge). After
/// [`STRIKE_ATTEMPTS`] changes in a row it refuses and writes nothing.
///
/// What remains is the window between the second read and the write itself — microseconds, not the
/// unbounded window of a cached copy. An external editor holds no lock this process could share, so
/// no protocol here can close it.
async fn strike_bookmarks(
    inv: &Invocation<'_>,
    bookmarks_iri: &str,
    bak_iri: &str,
    urls: &HashSet<&str>,
) -> Result<usize> {
    let iri = Iri::parse(bookmarks_iri)
        .map_err(|e| Error::Endpoint(format!("bad bookmarks iri: {e}")))?;
    let bak = Iri::parse(bak_iri).map_err(|e| Error::Endpoint(format!("bad backup iri: {e}")))?;
    // One strike at a time per file in this process: the page server runs each click on its own
    // task, and two strikes interleaved write the backup and the file over each other (see
    // `concurrent_per_card_removals_all_land`). Held across the reads and both writes.
    let lock = strike_lock(bookmarks_iri);
    let _held = lock.lock().await;
    for _ in 0..STRIKE_ATTEMPTS {
        let text = inv.source(&iri).await?.bytes;
        let (new_text, removed) = strike(&String::from_utf8_lossy(&text), urls);
        if removed == 0 {
            return Ok(0);
        }
        if inv.source(&iri).await?.bytes != text {
            continue; // edited between the two reads: strike the newer text
        }
        // Back up the old content, then write the new — the write cuts the bookmarks golden thread
        // (BookmarkGraph depends on it), so the graph re-derives and the room refreshes live.
        inv.issue(Request::new(Verb::Sink, bak).with_arg("content", ArgRef::Inline(text)))
            .await?;
        inv.issue(
            Request::new(Verb::Sink, iri)
                .with_arg("content", ArgRef::Inline(new_text.into_bytes())),
        )
        .await?;
        return Ok(removed);
    }
    Err(Error::Endpoint(format!(
        "the bookmarks file changed {STRIKE_ATTEMPTS} times while it was being edited; nothing was \
         written — try again"
    )))
}

/// Remove the org entries whose bookmark URL is in `removable`: drop each matching `*`-heading and
/// the non-heading lines under it (its property drawer/body), keeping everything else verbatim.
/// Returns the new content and how many entries were struck.
///
/// Which URL a heading carries is ikigai-cms's answer, not a second parser's (ledger #882): the
/// URLs a removal names come from the graph's `dc:identifier`, which ikigai-cms derives with org's
/// link escapes removed and a wrapped URL joined, and it alone decides which headings are
/// bookmarks (a TODO keyword and indentation are tolerated; prose before the link is not one). So
/// each record is transrepted on its own through [`ikigai_cms::bookmarks_to_turtle`] and struck
/// when the identifiers it yields are all removable.
///
/// A record runs from a line whose first non-blank character is `*` to the next such line. That
/// is a superset of ikigai-cms's headings (it also cuts at `*bold*` prose), so the error it can
/// make is the safe one: a record cut short yields no bookmark and is kept, never struck.
fn strike(content: &str, removable: &HashSet<&str>) -> (String, usize) {
    let lines: Vec<&str> = content.lines().collect();
    let mut out = String::with_capacity(content.len());
    let mut removed = 0;
    let mut i = 0;
    while i < lines.len() {
        let end = (i + 1..lines.len())
            .find(|&j| starts_record(lines[j]))
            .unwrap_or(lines.len());
        let record = &lines[i..end];
        let urls = if starts_record(lines[i]) {
            record_urls(record)
        } else {
            Vec::new()
        };
        if !urls.is_empty() && urls.iter().all(|u| removable.contains(u.as_str())) {
            removed += 1;
        } else {
            for line in record {
                out.push_str(line);
                out.push('\n');
            }
        }
        i = end;
    }
    (out, removed)
}

/// Whether a line opens a record for [`strike`]: its first character past a byte-order mark and
/// indentation is `*`.
fn starts_record(line: &str) -> bool {
    line.trim_start_matches('\u{FEFF}')
        .trim_start()
        .starts_with('*')
}

/// The bookmark URLs ikigai-cms reads from one record: the `dc:identifier` literals of its Turtle.
fn record_urls(record: &[&str]) -> Vec<String> {
    if !record.iter().any(|line| line.contains("[[")) {
        return Vec::new(); // no link, no bookmark: spare the transreption
    }
    let ttl = ikigai_cms::bookmarks_to_turtle(&record.join("\n"));
    oxttl::TurtleParser::new()
        .for_slice(ttl.as_bytes())
        .filter_map(std::result::Result::ok)
        .filter(|t| t.predicate.as_str() == DC_IDENTIFIER)
        .filter_map(|t| match t.object {
            oxrdf::Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        })
        .collect()
}

/// The predicate ikigai-cms carries a bookmark's URL on.
const DC_IDENTIFIER: &str = "http://purl.org/dc/elements/1.1/identifier";

/// Wrap an HTML string as an uncacheable text/html representation.
fn fragment(html: String) -> Representation {
    Representation::new(
        ReprType::new("text/html").with_param("charset", "utf-8"),
        html.into_bytes(),
    )
}

/// A short "time ago" for the last check.
fn ago(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    if secs < 90 {
        "just now".to_string()
    } else if secs < 5400 {
        format!("{}m ago", secs / 60)
    } else if secs < 172_800 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Thousands-separate a count for display (`5373` → `5,373`).
fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    let bytes = s.as_bytes();
    for (i, c) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*c as char);
    }
    out
}

// ---- S2: OpenLibrary tag suggestion ------------------------------------------------------------

/// Polite spacing between OpenLibrary lookups — one book at a time, a beat apart, so a batch of
/// suggestions never looks like a scrape (Conan the Librarian stays calm).
const OL_SPACING: Duration = Duration::from_secs(2);

/// `urn:cms:tag-suggest` — suggest tags for untagged books. Sourcing it queries the graph for books
/// with no tag (and no pending suggestion), looks each up in OpenLibrary (ISBN-first, then title),
/// turns the subjects into clean candidate tags, and writes them to the suggestions overlay for
/// your `+`/`x` review. Capped per run (`limit`, default 5) and paced — gentle by design. The LLM
/// residual that maps these onto your vocabulary (and coins better ones) is S3.
pub struct TagSuggestPass {
    /// The `urn:llm:{provider}:*` backend the pass asks and probes — a name from the
    /// registry (`~/.config/ikigai/llm.json`), resolved by [`resolve_llm_provider`].
    provider: String,
    /// The overlay store the pass reads (curated vocabulary) and writes (suggestions).
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for TagSuggestPass {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        // A malformed bound is refused before anything is sent, the probe included.
        let limit = limit_arg(inv, 5)?;
        // GATE (Brian's requirement): only run if the local LLM is up — otherwise no OpenLibrary
        // calls, nothing written. `urn:llm:{provider}:up` is a cheap liveness probe.
        if !llm_up(inv, &self.provider).await {
            return Ok(Representation::new(
                ReprType::new("text/plain"),
                b"tag-suggest: skipped \xe2\x80\x94 local LLM unavailable".to_vec(),
            ));
        }
        // Two vocabularies for the prompt: the human-CURATED tags (the approved overlay — always fed
        // as "strongly prefer", so an accepted tag steers suggestions from its first acceptance) and
        // the COMMON existing tags (top-200 by frequency, minus the curated ones already listed).
        let curated = self.tags.approved_tags();
        let common: Vec<String> = tag_vocabulary(inv)
            .await
            .into_iter()
            .filter(|t| !curated.contains(t))
            .collect();
        let books = list_untagged_books(inv, limit).await?;
        eprintln!(
            "[tag-suggest] local LLM is up; {} untagged book(s) to check, {} curated + {} common tags in vocab",
            books.len(),
            curated.len(),
            common.len()
        );
        let (mut tagged, mut added, mut via_llm, mut via_fallback) =
            (0usize, 0usize, 0usize, 0usize);
        for (i, b) in books.iter().enumerate() {
            if i > 0 {
                futures_timer::Delay::new(OL_SPACING).await;
            }
            let subjects = openlibrary_subjects(inv, &b.isbn, &b.title).await;
            // The LLM maps the noisy OpenLibrary subjects + the book's description onto the user's
            // vocabulary (coining a new tag when warranted); if the ask fails or yields nothing,
            // fall back to the deterministic S2 filter so the book still gets *something*.
            let (tags, source) =
                match llm_tags(inv, &self.provider, b, &subjects, &curated, &common).await {
                    Some(t) => (t, "llm"),
                    None => (filter_subjects(&subjects), "openlibrary-fallback"),
                };
            // Say where each book's tags come from, and what the LLM was working from — so a run is
            // legible: LLM-refined vs the deterministic fallback, and the raw OpenLibrary input.
            let ol = if subjects.is_empty() {
                "(no OpenLibrary match)".to_string()
            } else {
                subjects.join(", ")
            };
            let out = if tags.is_empty() {
                "(no suggestion)".to_string()
            } else {
                tags.join(", ")
            };
            eprintln!("[tag-suggest] [{source}] \"{}\"", b.title);
            eprintln!("    OpenLibrary: {ol}");
            eprintln!("    → {out}");
            if !tags.is_empty() {
                tagged += 1;
                if source == "llm" {
                    via_llm += 1;
                } else {
                    via_fallback += 1;
                }
            }
            for t in &tags {
                self.tags.add_suggestion(&b.id, t);
                added += 1;
            }
        }
        let line = format!(
            "tag-suggest: {added} suggestions across {tagged}/{} books \
             ({via_llm} via LLM, {via_fallback} via OpenLibrary fallback)",
            books.len()
        );
        Ok(Representation::new(
            ReprType::new("text/plain"),
            line.into_bytes(),
        ))
    }

    fn name(&self) -> &str {
        "cms-tag-suggest"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:tag-suggest")
            .summary(
                "Suggest tags for untagged books: OpenLibrary subjects + the book's description, \
                 refined by the local LLM onto your tag vocabulary, written to the suggestions \
                 overlay for review. Runs only if the LLM is up. ISBN-first, capped + paced.",
            )
            .verb(Verb::Source)
            .input(
                ikigai_core::ArgSpec::new("limit")
                    .summary("check at most N untagged books this run")
                    .class(crate::native::XSD_INTEGER)
                    .default_value("5"),
            )
            .output("text/plain")
            .requires("urn:cap:net:*")
    }
}

/// An untagged book and the context the LLM tags it from.
struct UntaggedBook {
    id: String,
    title: String,
    isbn: String,
    author: String,
    description: String,
}

/// Whether the local LLM answers a liveness probe. Never errors — unreachable = down = skip.
async fn llm_up(inv: &Invocation<'_>, provider: &str) -> bool {
    let Ok(iri) = Iri::parse(format!("urn:llm:{provider}:up")) else {
        return false;
    };
    let request = Request::new(Verb::Source, iri);
    matches!(inv.issue(request).await, Ok(r) if r.bytes == b"true")
}

/// The user's existing tag vocabulary — the top-200 tags by use, so the LLM prefers established
/// tags over inventing near-duplicates. Best-effort (empty on error).
async fn tag_vocabulary(inv: &Invocation<'_>) -> Vec<String> {
    let query = "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
         SELECT ?tag (COUNT(?s) AS ?n) WHERE { ?s dc:subject ?tag } \
         GROUP BY ?tag ORDER BY DESC(?n) LIMIT 200";
    let request = Request::new(
        Verb::Source,
        Iri::parse("urn:sparql:select").expect("valid IRI"),
    )
    .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec()))
    .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()));
    let Ok(repr) = inv.issue(request).await else {
        return Vec::new();
    };
    let json: serde_json::Value =
        serde_json::from_slice(&repr.bytes).unwrap_or(serde_json::Value::Null);
    json["results"]["bindings"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r["tag"]["value"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Ask the LLM for clean tags. `None` on any failure (→ the caller falls back to the S2 filter) or
/// when the model returns nothing usable.
async fn llm_tags(
    inv: &Invocation<'_>,
    provider: &str,
    book: &UntaggedBook,
    subjects: &[String],
    curated: &[String],
    common: &[String],
) -> Option<Vec<String>> {
    let system =
        "You tag books for a personal knowledge base. Reply with ONLY 2-4 short lowercase \
         topical tags separated by commas — no sentences, no explanation. STRONGLY prefer the \
         user's curated tags when one fits; otherwise a common existing tag; coin a new concise \
         tag only when nothing existing fits or a clear topic is missing. Never output publisher \
         names, classification codes, or generic words like \"general\".";
    let mut prompt = format!("Book: \"{}\"", book.title);
    if !book.author.is_empty() {
        prompt.push_str(&format!(" by {}", book.author));
    }
    prompt.push('.');
    if !book.description.is_empty() {
        let d: String = book.description.chars().take(400).collect();
        prompt.push_str(&format!("\nDescription: {d}"));
    }
    if !subjects.is_empty() {
        prompt.push_str(&format!("\nOpenLibrary subjects: {}", subjects.join(", ")));
    }
    if !curated.is_empty() {
        prompt.push_str(&format!(
            "\nYour curated tags (strongly prefer these): {}",
            curated.join(", ")
        ));
    }
    if !common.is_empty() {
        prompt.push_str(&format!("\nOther existing tags: {}", common.join(", ")));
    }
    prompt.push_str("\nTags:");
    // Route to the pass's provider explicitly (not the `urn:llm:ask` facade) so the
    // configured choice — not the registry's default — answers.
    let request = Request::new(
        Verb::Source,
        Iri::parse(format!("urn:llm:{provider}:ask")).ok()?,
    )
    .with_arg("system", ArgRef::Inline(system.as_bytes().to_vec()))
    .with_arg("prompt", ArgRef::Inline(prompt.into_bytes()))
    .with_arg("temperature", ArgRef::Inline(b"0.2".to_vec()))
    .with_arg("max_tokens", ArgRef::Inline(b"64".to_vec()));
    let repr = inv.issue(request).await.ok()?;
    let tags = parse_llm_tags(&String::from_utf8_lossy(&repr.bytes));
    (!tags.is_empty()).then_some(tags)
}

/// Parse the model's reply (comma/newline-separated) into clean slug tags: slugify, drop empties /
/// over-verbose phrases, dedupe, cap at 4.
fn parse_llm_tags(reply: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in reply.split([',', '\n', ';']) {
        let slug = slug_tag(part);
        if slug.len() < 2 || !slug.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        if slug.matches('-').count() > 3 {
            continue;
        }
        if !out.contains(&slug) {
            out.push(slug);
        }
        if out.len() >= 4 {
            break;
        }
    }
    out
}

/// Untagged books (no tag, no pending suggestion) with the context the LLM needs — title-ordered
/// (stable), capped at `limit`. Skipping already-suggested books makes re-runs advance, not repeat.
async fn list_untagged_books(inv: &Invocation<'_>, limit: usize) -> Result<Vec<UntaggedBook>> {
    // ONE ROW PER BOOK. Without the grouping a book came back once per author (and per ISBN or
    // description variant), so a two-author book was looked up and asked about twice, got up to
    // twice the per-book cap of suggestions, and `limit` — a count of books — was spent on rows.
    let query = format!(
        "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
         PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
         SELECT ?id (SAMPLE(?t) AS ?title) (SAMPLE(?i) AS ?isbn) \
           (GROUP_CONCAT(DISTINCT ?a; separator=\"; \") AS ?author) \
           (SAMPLE(?d) AS ?description) WHERE {{ \
           ?id a cms:Book ; dc:title ?t . \
           OPTIONAL {{ ?id cms:isbn ?i }} OPTIONAL {{ ?id dc:creator ?a }} \
           OPTIONAL {{ ?id dc:description ?d }} \
           FILTER NOT EXISTS {{ ?id dc:subject ?sub }} \
           FILTER NOT EXISTS {{ ?id cms:suggestedTag ?sg }} \
           FILTER NOT EXISTS {{ ?id cms:dismissedTag ?dt }} }} \
         GROUP BY ?id ORDER BY ?title LIMIT {limit}"
    );
    let request = Request::new(
        Verb::Source,
        Iri::parse("urn:sparql:select").expect("valid IRI"),
    )
    .with_arg("query", ArgRef::Inline(query.into_bytes()))
    .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()));
    let repr = inv.issue(request).await?;
    let json: serde_json::Value =
        serde_json::from_slice(&repr.bytes).unwrap_or(serde_json::Value::Null);
    let field = |r: &serde_json::Value, k: &str| r[k]["value"].as_str().unwrap_or("").to_string();
    let mut out = Vec::new();
    if let Some(rows) = json["results"]["bindings"].as_array() {
        for r in rows {
            let (Some(id), Some(title)) = (r["id"]["value"].as_str(), r["title"]["value"].as_str())
            else {
                continue;
            };
            out.push(UntaggedBook {
                id: id.to_string(),
                title: title.to_string(),
                isbn: field(r, "isbn"),
                author: field(r, "author"),
                description: field(r, "description"),
            });
        }
    }
    Ok(out)
}

/// The response shape of the two OpenLibrary endpoints we read.
enum OlShape {
    /// `/api/books?...jscmd=data` → `{ "ISBN:x": { subjects: [{name}] } }`.
    Books,
    /// `/search.json?...` → `{ docs: [ { subject: [..] } ] }`.
    Search,
}

/// OpenLibrary subjects for a book: ISBN-first (exact edition), then a title search. Best-effort —
/// any error or miss yields an empty list (the book simply gets no suggestion this run).
///
/// The `cms:isbn` field is never sent as-is. It is the Zotero export's subject IRI verbatim, and
/// **454 of the library's 1,362 ISBN-bearing books have several ISBNs pasted into one field**. That
/// whole string is not an ISBN and matched nothing: every one of those 454 fell through to the
/// title search and took the weaker suggestions, with no error anywhere to say so. Splitting the
/// field ([`crate::isbn::keys`]) takes those 454 from 0 to 438 matched, and the library's
/// subject-bearing hit rate from 32.7% to 57.0% (measured over all 1,362, 2026-08-13).
///
/// Two things that field-guide instinct says to do here, measured and NOT done:
/// - **Stripping hyphens is not what fixes this.** OpenLibrary's `bibkeys` accepts a hyphenated
///   ISBN-13 fine — all 908 single-ISBN books scored identically before and after. Hyphens still
///   come off because [`crate::isbn::keys`] validates and canonicalizes, not because they hurt.
/// - **Sending the ISBN-10 spelling alongside the 13 buys nothing.** It rescued 0 of 1,362 books;
///   OpenLibrary resolves the two forms itself (1,416 of the 1,781 ISBN-10 keys tried did return a
///   record — always the same record the 13 already found). It only doubles the query string.
///
/// A book's editions all go in one `bibkeys` request: asking for N keys costs the same round trip
/// as asking for one, and the OL rate limit is per request, not per key.
async fn openlibrary_subjects(inv: &Invocation<'_>, isbn: &str, title: &str) -> Vec<String> {
    if let Some(url) = ol_bibkeys_url(isbn) {
        let subs = ol_fetch(inv, &url, OlShape::Books).await;
        if !subs.is_empty() {
            return subs;
        }
    }
    if !title.is_empty() {
        let url = format!(
            "https://{OPENLIBRARY_HOST}/search.json?title={}&fields=subject&limit=1",
            url_segment(title)
        );
        return ol_fetch(inv, &url, OlShape::Search).await;
    }
    Vec::new()
}

/// The `bibkeys` lookup for one raw `cms:isbn` field, or `None` when the field holds no ISBN at all
/// (`"n/a"`, empty) — there is nothing to ask, so the caller goes straight to the title search
/// rather than spending a round trip on a key that cannot match.
///
/// Split out from [`openlibrary_subjects`] so the part that is pure — which keys leave the house —
/// is testable without a network.
fn ol_bibkeys_url(isbn: &str) -> Option<String> {
    let keys = crate::isbn::keys(isbn);
    if keys.is_empty() {
        return None;
    }
    let bibkeys = keys
        .iter()
        .map(|k| format!("ISBN:{k}"))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!(
        "https://{OPENLIBRARY_HOST}/api/books?bibkeys={bibkeys}&format=json&jscmd=data"
    ))
}

/// One `urn:http:get` to OpenLibrary (cacheable a week — its subject data is stable), parsed for the
/// subject list per `shape`.
async fn ol_fetch(inv: &Invocation<'_>, url: &str, shape: OlShape) -> Vec<String> {
    let request = Request::new(Verb::Source, Iri::parse("urn:http:get").expect("valid IRI"))
        .with_arg("url", ArgRef::Inline(url.as_bytes().to_vec()))
        .with_arg(
            "max_age",
            ArgRef::Inline(WEEK_SECS.to_string().into_bytes()),
        );
    let Ok(repr) = inv.issue(request).await else {
        return Vec::new();
    };
    let json: serde_json::Value =
        serde_json::from_slice(&repr.bytes).unwrap_or(serde_json::Value::Null);
    match shape {
        // One request can carry several keys for one book — the editions in a multi-ISBN field are
        // usually the hardback/paperback/ebook of the same title — so several records can answer
        // and repeat each other's subjects. Dedupe: a subject listed three times is not three
        // subjects, and this list is verbatim what the LLM is asked to work from.
        OlShape::Books => {
            let mut out: Vec<String> = Vec::new();
            for name in json
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(_, v)| v["subjects"].as_array().cloned().unwrap_or_default())
                .filter_map(|s| s["name"].as_str().map(String::from))
            {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            out
        }
        OlShape::Search => json["docs"]
            .as_array()
            .and_then(|d| d.first())
            .and_then(|d| d["subject"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Raw OpenLibrary subjects → clean candidate tags: drop classification/BISAC codes and all-caps
/// category headers, slugify, drop over-verbose phrases, dedupe, cap at 4. Deliberately
/// deterministic — the LLM residual (map to your vocabulary, coin better tags) is S3.
fn filter_subjects(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in raw {
        if is_subject_junk(s) {
            continue;
        }
        let slug = slug_tag(s);
        if slug.len() < 2 || !slug.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        if slug.matches('-').count() > 3 {
            continue; // > 4 words — too verbose to be a good tag
        }
        if !out.contains(&slug) {
            out.push(slug);
        }
        if out.len() >= 4 {
            break;
        }
    }
    out
}

/// Whether a raw OpenLibrary subject is code/noise rather than a topic: a classification code
/// (`cs.cmp_sc.app_sw`), a BISAC code (`Com051260`), or an ALL-CAPS category header
/// (`BUSINESS & ECONOMICS`).
fn is_subject_junk(raw: &str) -> bool {
    let t = raw.trim();
    if t.contains('.') {
        return true;
    }
    if t.len() >= 6
        && t.is_char_boundary(3)
        && t[..3].chars().all(|c| c.is_ascii_alphabetic())
        && t[3..].chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    let letters: String = t.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    letters.len() > 4 && letters.chars().all(|c| c.is_ascii_uppercase())
}

/// Lowercase-hyphen slug (matching the book graph's tag slugs).
fn slug_tag(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

// ---- kernel assembly ---------------------------------------------------------------------------

/// The maintenance kernel caches no failure: every failure recomputes on its next read, as before
/// negative caching existed. ikigai-http (0.5.1 on, reached by the core 0.5 cascade) states a
/// failure expiry for a failing origin, a 5xx, a 429 or no answer at all (its `Retry-After`, else
/// 60 s), and core would serve that failure until then. A pass reads each URL once, so the only
/// repeat it makes is [`check`]'s backoff retry of a transient failure, [`RETRY_BACKOFF`] later:
/// served from the cache, that retry never reached the origin, and a link one 503 away from `ok`
/// stayed `unreachable` (`a_get_that_answers_429_or_500_after_a_head_404_is_alive` pins three
/// sends). A ceiling of zero keeps the retry a real second knock. Successes still cache as before.
pub(crate) const PASS_FAILURE_CEILING: Duration = Duration::ZERO;

/// A maintenance kernel: the CMS graph spaces (bookmarks + `zotero` books) + the `ikigai-http`
/// outbound endpoints over `transport` + the `urn:cms:linkcheck`, `urn:cms:tag-suggest` and
/// `urn:cms:zotero-links` passes, with a system clock so cacheable reads honor their deadlines.
/// `transport` and `secrets` are injectable so a test can supply a canned transport and a tempdir
/// keystore instead of the machine's real one.
// Flat by design: each arg mirrors one resolved config value, and a test injects its own
// transport/registry — bundling them would just add an intermediate struct nobody else uses.
#[allow(clippy::too_many_arguments)]
pub fn maintenance_kernel(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    bookmarks: Option<String>,
    status_path: PathBuf,
    tags: crate::tagstore::TagPaths,
    transport: std::sync::Arc<dyn HttpTransport>,
    secrets: std::sync::Arc<dyn ikigai_secret::Backend>,
    registry: ikigai_llm::Registry,
    llm_provider: &str,
) -> Kernel {
    Kernel::new(std::sync::Arc::new(maintenance_space(
        src_dir,
        zotero,
        bookmarks,
        status_path,
        tags,
        transport,
        secrets,
        registry,
        llm_provider,
    )))
    .with_clock(std::sync::Arc::new(SystemClock))
    .with_failure_ceiling(PASS_FAILURE_CEILING)
}

/// The space composed by [`maintenance_kernel`], exposed so conformance probes can invoke
/// the same endpoints directly while their sub-requests use the kernel.
#[allow(clippy::too_many_arguments)]
pub fn maintenance_space(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    bookmarks: Option<String>,
    status_path: PathBuf,
    tags: crate::tagstore::TagPaths,
    transport: std::sync::Arc<dyn HttpTransport>,
    secrets: std::sync::Arc<dyn ikigai_secret::Backend>,
    registry: ikigai_llm::Registry,
    llm_provider: &str,
) -> Fallback {
    let zotero_links = tags.zotero_links.clone();
    let mut spaces = crate::cms_spaces_with(
        src_dir,
        zotero,
        None,
        bookmarks,
        tags.clone(),
        Some(status_path.clone()),
    );
    spaces.push(
        std::sync::Arc::new(ikigai_http::space(transport.clone())) as std::sync::Arc<dyn Space>
    );
    // The LLM backends over the SAME transport, every registry provider bound at
    // `urn:llm:{provider}:*`; the tag-suggest pass asks and probes `llm_provider`'s.
    spaces
        .push(std::sync::Arc::new(ikigai_llm::space(transport, registry))
            as std::sync::Arc<dyn Space>);
    // `urn:secret:*` over the injected keystore. The Zotero pass reads its API key AS A RESOURCE
    // through this space, which is the whole point: `ikigai-secret`'s capability gate lives in the
    // endpoint, so a consumer holding the backend directly would bypass it.
    spaces.push(std::sync::Arc::new(ikigai_secret::space(secrets)) as std::sync::Arc<dyn Space>);
    spaces.push(std::sync::Arc::new(
        EndpointSpace::new()
            .bind(
                Exact::new("urn:cms:linkcheck"),
                LinkCheckPass { status_path },
            )
            .bind(
                Exact::new("urn:cms:tag-suggest"),
                TagSuggestPass {
                    provider: llm_provider.to_string(),
                    tags,
                },
            )
            .bind(
                Exact::new("urn:cms:zotero-links"),
                crate::zotero::ZoteroLinkPass { path: zotero_links },
            ),
    ) as std::sync::Arc<dyn Space>);
    Fallback::new(spaces)
}

/// The compiled-in registry when no `llm.json` exists: a local Ollama, small model.
pub fn default_llm_registry() -> ikigai_llm::Registry {
    ikigai_llm::Registry::single(ikigai_llm::OpenAiConfig::ollama("llama3.2"))
}

/// The LLM registry from the config home (`llm.json`) when present — a malformed file fails
/// loud — else [`default_llm_registry`]. The config home is `ikigai_core::config`'s, the same
/// one `cms.toml` is read from; this used to join `~/.config/ikigai` itself and so was the one
/// reader in the crate that could disagree with the other about which directory that is.
///
/// No config home at all (neither `XDG_CONFIG_HOME` nor `HOME`) keeps the compiled-in default,
/// as it always has: an absent registry is not an error, only an unreadable one is.
pub fn llm_registry() -> std::result::Result<ikigai_llm::Registry, String> {
    match ikigai_core::config::config_home() {
        Some(dir) => llm_registry_at(&dir.join("llm.json")),
        None => Ok(default_llm_registry()),
    }
}

fn llm_registry_at(path: &std::path::Path) -> std::result::Result<ikigai_llm::Registry, String> {
    if !path.is_file() {
        return Ok(default_llm_registry());
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    ikigai_llm::Registry::from_json(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Resolve which provider the passes use: an explicit choice (cms.toml `llm_provider`)
/// must name a registry provider — fail loud, never silently fall back; unset means the
/// registry's own default.
pub fn resolve_llm_provider(
    registry: &ikigai_llm::Registry,
    explicit: Option<&str>,
) -> std::result::Result<String, String> {
    match explicit {
        Some(p) if registry.providers.iter().any(|c| c.provider == p) => Ok(p.to_string()),
        Some(p) => Err(format!(
            "llm_provider {p}: not in the registry (have: {})",
            registry
                .providers
                .iter()
                .map(|c| c.provider.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        None => Ok(registry.default.clone()),
    }
}

/// [`default_status_file`], creating the ikigai data directory (kept out of your synced
/// content dirs) — the writer-side default; `dead-links.org` is written beside it. The
/// config `linkstatus` key overrides it. `None` for the reason [`default_status_file`] gives.
///
/// The `create_dir_all` lives here, not in `ikigai_core::config`: core is path algebra and
/// performs no filesystem I/O, which is what lets the rule compile for the wasm face.
pub fn default_status_path() -> Option<PathBuf> {
    let file = default_status_file()?;
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    Some(file)
}

/// The authority each maintenance pass runs under when the server SCHEDULES it (ledger #889):
/// a scheduled job fires under the capability it was scheduled with, clamped to the registry's
/// ceiling (ikigai-time's rule since ledger #79), so this is what a daily pass may do, every day,
/// for the life of the process. Both used to be root. A one-shot bin runs its pass under the
/// same authority, so the operator's run and the scheduled one cannot diverge.
#[derive(Clone, Debug)]
pub struct PassAuthority {
    /// `urn:cms:linkcheck`: **root**, and on purpose. The pass HEAD-checks every bookmark, so the
    /// hosts it must reach are whatever the bookmarks name, today and after the next edit, and the
    /// net ACL has no grant for "any host" short of root: ikigai-http's `urn:cap:net:<host>` rules
    /// are granted host by host and "there is no wildcard-allow rule". A narrowed link-check is
    /// worse than a broad one, not merely weaker: a host its grants miss is refused with a
    /// non-transient `Denied`, which the pass reads as an answered request, so every dead link on
    /// that host would be recorded `ok` (`a_link_check_without_its_hosts_reads_a_dead_link_as_alive`).
    pub link_check: Capability,
    /// `urn:cms:tag-suggest`: exactly what the pass reaches. A read of the CMS jail (the graph's
    /// file reads bottom out there, and every overlay and the Zotero library sit behind the same
    /// `urn:cap:fs:read:*` floor), OpenLibrary, and the configured LLM provider's host AND port.
    /// Not the keystore, not a file write (the suggestions overlay is written by the pass itself,
    /// not through the kernel), and no other host or port: a local LLM's host is usually
    /// `localhost`, where every other service on the machine also lives.
    pub tag_suggest: Capability,
    /// `urn:cms:zotero-links`: a read of the CMS jail (the graph's books), the Zotero API host,
    /// and the one keystore entry the pass reads, its API key. Not any other secret, not
    /// OpenLibrary or the LLM, and no file write (the overlay is written by the pass itself). Not
    /// scheduled by the server today; `cms-zotero-links` runs under it.
    pub zotero_links: Capability,
}

impl PassAuthority {
    /// The authority for passes over the CMS jail at `src_dir` that ask `llm`. Refused for a
    /// provider whose `base_url` names no host or no port this crate can tell (a scheme without a
    /// known default): the pass could not reach it under any grant, and saying so here beats a
    /// pass that silently never runs.
    pub fn new(
        src_dir: &std::path::Path,
        llm: &ikigai_llm::OpenAiConfig,
    ) -> std::result::Result<Self, String> {
        // The URL itself is never quoted back: a `base_url` may carry credentials in its userinfo.
        let unusable = |why: &str| format!("llm provider {}: base_url {why}", llm.provider);
        let base = url::Url::parse(&llm.base_url).map_err(|_| unusable("does not parse"))?;
        let host = base.host_str().ok_or_else(|| unusable("names no host"))?;
        let port = base
            .port_or_known_default()
            .ok_or_else(|| unusable("names no port and its scheme has no default"))?;
        Ok(PassAuthority {
            link_check: Capability::root(),
            tag_suggest: Capability::scoped([
                format!("urn:cap:fs:read:{}", src_dir.display()),
                format!("urn:cap:net:{OPENLIBRARY_HOST}"),
                format!("urn:cap:net:{host}:{port}"),
            ]),
            zotero_links: Capability::scoped([
                format!("urn:cap:fs:read:{}", src_dir.display()),
                format!("urn:cap:net:{}", crate::zotero::API_HOST),
                format!("urn:cap:secret:read:{}", crate::zotero::API_KEY_SECRET),
            ]),
        })
    }
}

/// The one host the tag-suggest pass asks for subjects ([`openlibrary_subjects`]): every URL it
/// builds names this, so the grant in [`PassAuthority::tag_suggest`] cannot drift from it.
const OPENLIBRARY_HOST: &str = "openlibrary.org";

/// The maintenance kernel and the authority its scheduled passes run under, from one read of
/// the configuration, so the two cannot disagree about which LLM provider the passes reach.
pub struct Maintenance {
    /// The kernel the passes resolve on.
    pub kernel: Kernel,
    /// What each pass may do when scheduled.
    pub authority: PassAuthority,
}

/// [`maintenance_kernel`] over the real reqwest transport and the config-home LLM
/// registry. Must be built inside a tokio runtime. Errors (fail loud) on a malformed
/// `llm.json` or an `llm_provider` the registry doesn't know. `secrets` is the keystore the
/// `urn:secret:*` space reads: a host passes [`crate::config::CmsConfig::keystore`].
pub fn build_maintenance_kernel(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    bookmarks: Option<String>,
    status_path: PathBuf,
    tags: crate::tagstore::TagPaths,
    llm_provider: Option<String>,
    secrets: std::sync::Arc<dyn ikigai_secret::Backend>,
) -> std::result::Result<Kernel, String> {
    build_maintenance(
        src_dir,
        zotero,
        bookmarks,
        status_path,
        tags,
        llm_provider,
        secrets,
    )
    .map(|m| m.kernel)
}

/// [`build_maintenance_kernel`], with the [`PassAuthority`] a host schedules the passes under.
pub fn build_maintenance(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    bookmarks: Option<String>,
    status_path: PathBuf,
    tags: crate::tagstore::TagPaths,
    llm_provider: Option<String>,
    secrets: std::sync::Arc<dyn ikigai_secret::Backend>,
) -> std::result::Result<Maintenance, String> {
    let registry = llm_registry()?;
    let provider = resolve_llm_provider(&registry, llm_provider.as_deref())?;
    let llm = registry
        .providers
        .iter()
        .find(|c| c.provider == provider)
        .ok_or_else(|| format!("llm_provider {provider}: not in the registry"))?;
    let authority = PassAuthority::new(&src_dir, llm)?;
    let kernel = maintenance_kernel(
        src_dir,
        zotero,
        bookmarks,
        status_path,
        tags,
        std::sync::Arc::new(ReqwestTransport::new()),
        // The configured keystore: the machine's (macOS Keychain) unless `keystore_dir` names a
        // directory (ledger #1684). Constructing the Keychain one touches nothing — only a
        // `urn:secret:*` read does, so the passes that never read one never prompt.
        secrets,
        registry,
        &provider,
    );
    Ok(Maintenance { kernel, authority })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikigai_core::{Capability, Clock, Time};
    use std::sync::atomic::{AtomicU32, AtomicU64};
    use std::sync::Arc;

    /// The reqwest transport returns once the headers are in, with the body still unread (ikigai-http
    /// 0.4 counts and bounds the bytes as it collects them), and the reads that follow run on the
    /// transport's runtime even when the caller is a bare `block_on` off it, the timer thread's
    /// shape. The origin holds the rest of the body until `send` has returned, so a transport that
    /// buffered the whole body first would never return here.
    #[test]
    fn the_reqwest_transport_streams_the_body_from_off_the_runtime() {
        use std::io::{BufRead, BufReader, Write};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let transport = {
            let _guard = rt.enter();
            ReqwestTransport::new()
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let origin = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            while reader.read_line(&mut line).expect("request") > 2 {
                line.clear();
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello ")
                .expect("head");
            stream.flush().expect("flush");
            released.recv().expect("release");
            stream.write_all(b"world").expect("tail");
        });
        let (sent, response) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let reply = futures::executor::block_on(transport.send(HttpRequest {
                method: ikigai_http::Method::Get,
                url: format!("http://{addr}/"),
                headers: Vec::new(),
                body: Vec::new(),
            }));
            sent.send(reply).expect("send the reply back");
        });
        let reply = response
            .recv_timeout(Duration::from_secs(20))
            .expect("send returns before the body is complete")
            .expect("a response");
        assert_eq!(reply.status, 200);
        release.send(()).expect("release the tail");
        let body = futures::executor::block_on(reply.body.collect(1024)).expect("the body");
        assert_eq!(body, b"hello world");
        origin.join().expect("origin");
    }

    /// A scratch HTTP/1.1 origin on its own loopback port. Every connection gets one reply,
    /// `reply(request_head)`, and then the connection closes; each request head it read goes down
    /// the returned channel, so a test can see what reached it (and with which headers). The
    /// accept loop never ends on its own: the test process reaps it.
    fn scratch_origin(
        reply: impl Fn(&str) -> String + Send + 'static,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (seen, heads) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let _ = stream.write_all(reply(&head).as_bytes());
                let _ = stream.flush();
                let _ = seen.send(head);
            }
        });
        (port, heads)
    }

    /// The path on a request head's request line.
    fn request_path(head: &str) -> &str {
        head.split_whitespace().nth(1).unwrap_or("")
    }

    fn redirect_reply(status: u16, location: &str) -> String {
        format!(
            "HTTP/1.1 {status} Moved\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    }

    fn status_reply(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// A transport built inside a fresh runtime, which is returned to keep it alive.
    fn reqwest_transport() -> (tokio::runtime::Runtime, ReqwestTransport) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let transport = {
            let _guard = rt.enter();
            ReqwestTransport::new()
        };
        (rt, transport)
    }

    /// ikigai-http's host-transport contract (its crate doc, "Redirects"): a transport returns a
    /// 3xx as-is and never follows it, because only the endpoint can re-run the capability ACL
    /// against the redirect target (ledger #3466). Two scratch origins on two ports: the first
    /// 302s to the second. The transport hands back the 302, and the second origin never hears
    /// from it, so neither the request nor its `Zotero-API-Key` header gets there.
    #[test]
    fn the_reqwest_transport_returns_a_redirect_as_is() {
        let (_rt, transport) = reqwest_transport();
        let (second, second_seen) = scratch_origin(|_| status_reply(200, "second"));
        let target = format!("http://127.0.0.1:{second}/landed");
        let (first, first_seen) = {
            let target = target.clone();
            scratch_origin(move |_| redirect_reply(302, &target))
        };
        let reply = futures::executor::block_on(transport.send(HttpRequest {
            method: ikigai_http::Method::Get,
            url: format!("http://127.0.0.1:{first}/items"),
            headers: vec![("Zotero-API-Key".into(), "scratch-key-3466".into())],
            body: Vec::new(),
        }))
        .expect("a response");
        let head = first_seen
            .recv_timeout(Duration::from_secs(5))
            .expect("the first origin was asked");
        assert!(
            head.contains("scratch-key-3466"),
            "the first origin got the key: {head}"
        );
        if let Ok(head) = second_seen.recv_timeout(Duration::from_millis(500)) {
            panic!("the transport followed the redirect itself; the second origin got:\n{head}");
        }
        assert_eq!(reply.status, 302);
        assert_eq!(reply.header("location"), Some(target.as_str()));
    }

    /// The same two origins, through `urn:http:get` under a capability granting only the first:
    /// the endpoint follows the 302, re-runs the ACL against the second origin's port, and
    /// refuses it with a typed `Denied`. The second origin never sees the request or the key.
    #[test]
    fn a_redirect_to_an_ungranted_port_is_denied_and_never_sent() {
        let (_rt, transport) = reqwest_transport();
        let kernel = Kernel::new(Arc::new(ikigai_http::space(Arc::new(transport))));
        let (second, second_seen) = scratch_origin(|_| status_reply(200, "second"));
        let (first, _) =
            scratch_origin(move |_| redirect_reply(302, &format!("http://127.0.0.1:{second}/")));
        let cap = Capability::scoped([format!("urn:cap:net:127.0.0.1:{first}")]);
        let request = Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
            .with_arg(
                "url",
                ArgRef::Inline(format!("http://127.0.0.1:{first}/items").into_bytes()),
            )
            .with_arg(
                "headers",
                ArgRef::Inline(b"Zotero-API-Key: scratch-key-3466".to_vec()),
            );
        let result = futures::executor::block_on(kernel.issue(request, &cap));
        if let Ok(head) = second_seen.recv_timeout(Duration::from_millis(500)) {
            panic!("the request reached an ungranted origin:\n{head}");
        }
        match result {
            Err(Error::Denied(why)) => assert!(why.contains("redirect target"), "{why}"),
            other => panic!("expected a Denied redirect target, got {other:?}"),
        }
    }

    /// The link check still follows redirects, now in ikigai-http's endpoint rather than in the
    /// transport: a bookmark that redirects to a live page is `ok`, one that redirects to a page
    /// that 404s on HEAD and GET is `gone`, and one that redirects forever is `refused`, as the
    /// review has always said of a redirect loop.
    #[test]
    fn the_link_check_follows_redirects_through_the_endpoint() {
        let (_rt, transport) = reqwest_transport();
        let (second, _) = scratch_origin(|head| match request_path(head) {
            "/alive" => status_reply(200, "alive"),
            _ => status_reply(404, "missing"),
        });
        let (first, _) = scratch_origin(move |head| match request_path(head) {
            "/to-alive" => redirect_reply(301, &format!("http://127.0.0.1:{second}/alive")),
            "/to-missing" => redirect_reply(302, &format!("http://127.0.0.1:{second}/missing")),
            _ => redirect_reply(302, "/loop"),
        });
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        let link =
            |path: &str, title: &str| format!("** [[http://127.0.0.1:{first}/{path}][{title}]]\n");
        std::fs::write(
            &bm,
            format!(
                "* Bookmarks\n{}{}{}",
                link("to-alive", "Alive"),
                link("to-missing", "Missing"),
                link("loop", "Loop")
            ),
        )
        .unwrap();
        let status_path = dir.path().join("st.json");
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            None,
            None,
            status_path.clone(),
            crate::tagstore::TagPaths::in_dir(dir.path()),
            Arc::new(transport),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
        futures::executor::block_on(kernel.issue(req, &Capability::root())).expect("pass runs");
        let status: HashMap<String, String> = load_status(&status_path)
            .into_values()
            .map(|s| (s.url, s.status))
            .collect();
        let of = |path: &str| status[&format!("http://127.0.0.1:{first}/{path}")].as_str();
        assert_eq!(of("to-alive"), "ok", "{status:?}");
        assert_eq!(of("to-missing"), "gone", "{status:?}");
        assert_eq!(of("loop"), "refused", "{status:?}");
    }

    /// The status cache sits in the ikigai data home under the given home — and a home that
    /// names nothing yields NO path rather than a working-directory-relative `.ikigai/`, which
    /// is the failure that reads as an empty cache. `dead-links.org` and the meta file are
    /// derived from this path, so they follow it. Injected, not `set_var`: the process
    /// environment is global and would race the harness's own threads.
    #[test]
    fn the_status_file_follows_the_home_and_refuses_an_empty_one() {
        let home = tempfile::tempdir().expect("tempdir");
        let file = status_file_in(home.path()).expect("a real home has a data home");
        assert_eq!(file, home.path().join(".ikigai/cms-linkstatus.json"));
        assert_eq!(
            meta_path(&file),
            home.path().join(".ikigai/cms-linkcheck-meta.json")
        );

        assert!(status_file_in(std::path::Path::new("")).is_none());
    }

    /// More evidence never lowers a verdict: a domain already CONFIRMED dead (`nxdomain`) stays
    /// confirmed on the next sighting, even one under 4h later (a restart's pass, a manual run).
    /// It used to re-run the gap test and drop back under observation, out of the purge set.
    #[test]
    fn a_confirmed_dead_domain_stays_confirmed_on_the_next_sighting() {
        let now = 2_000_000_000;
        let prev = Status {
            url: "https://gone-domain.example/".into(),
            subject: "urn:x".into(),
            title: "t".into(),
            status: "nxdomain".into(),
            reason: "domain no longer resolves (NXDOMAIN, confirmed across runs)".into(),
            checked_at: now - 3600,
            first_broken_at: now - 10 * 86_400,
            broken_count: 3,
            kept_at: 0,
        };
        let url = "https://gone-domain.example/";
        let next = merge(Some(&prev), "urn:x", url, "t", &Outcome::NxDomain, now);
        assert_eq!(next.status, "nxdomain", "{}", next.reason);
        assert_eq!(next.first_broken_at, prev.first_broken_at);
        // Control: a FIRST sighting is still not trusted on its own.
        let first = merge(None, "urn:x", url, "t", &Outcome::NxDomain, now);
        assert_eq!(first.status, "unreachable");
    }

    /// A throwaway keystore for the maintenance kernel under test. A file backend in a fresh
    /// tempdir, deliberately NOT [`ikigai_secret::default_backend`] — a test must never reach for
    /// the developer's real Keychain, which on macOS would put a system prompt in the middle of a
    /// CI-shaped run.
    fn test_secrets() -> Arc<dyn ikigai_secret::Backend> {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = ikigai_secret::FileBackend::new(dir.path());
        // The directory must outlive the backend; a test process is short and the OS reclaims it.
        std::mem::forget(dir);
        Arc::new(backend)
    }

    /// A canned transport returning a fixed status, counting sends.
    struct Canned {
        status: u16,
        sends: Arc<AtomicU32>,
    }
    #[async_trait]
    impl HttpTransport for Canned {
        async fn send(&self, _req: HttpRequest) -> std::result::Result<HttpResponse, String> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: Vec::new().into(),
            })
        }
    }

    /// A canned transport that routes by URL: the OpenLibrary lookup, the LLM chat completion, and
    /// the LLM liveness probe (`/models`) each get their own 200 body — so one transport can drive
    /// the whole tag-suggest pass (probe → OpenLibrary → ask).
    struct RoutedCanned;
    #[async_trait]
    impl HttpTransport for RoutedCanned {
        async fn send(&self, req: HttpRequest) -> std::result::Result<HttpResponse, String> {
            let body: &[u8] = if req.url.contains("openlibrary") {
                br#"{"ISBN:9781617294556":{"subjects":[{"name":"Rust (Computer program language)"},{"name":"Com051260"}]}}"#
            } else if req.url.contains("chat/completions") {
                // The model maps the noisy subjects onto clean tags.
                br#"{"choices":[{"message":{"content":"rust, systems-programming"}}]}"#
            } else {
                b"{}" // the /models liveness probe → 200 → up
            };
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: body.to_vec().into(),
            })
        }
    }

    /// The Zotero API as three canned pages: whose key it is, one book, and that book's two
    /// attachments (a `linked_url` decoy that claims to be a PDF, and the real stored EPUB).
    struct CannedZotero;
    #[async_trait]
    impl HttpTransport for CannedZotero {
        async fn send(&self, req: HttpRequest) -> std::result::Result<HttpResponse, String> {
            // The credential must travel in a header, never in the URL — assert it here so a
            // refactor that "simplifies" it into a `?key=` query param fails loudly.
            assert!(
                !req.url.contains("key="),
                "the API key must not ride in the URL: {}",
                req.url
            );
            assert!(
                req.headers
                    .iter()
                    .any(|(n, v)| n == "Zotero-API-Key" && v == "s3cret"),
                "the key rides in the Zotero-API-Key header"
            );
            let body: &[u8] = if req.url.contains("/keys/current") {
                br#"{"userID":14060365,"username":"bsletten","access":{"user":{"library":true,"files":true}}}"#
            } else if req.url.contains("itemType=book") {
                br#"[{"key":"BOOKKEY1","data":{"title":"Rust in Action","ISBN":"978-1-61729-455-6","creators":[{"lastName":"McNamara","firstName":"Tim"}]}}]"#
            } else if req.url.contains("itemType=attachment") {
                br#"[{"key":"DECOYPDF","links":{"alternate":{"href":"https://www.zotero.org/bsletten/items/DECOYPDF"}},"data":{"parentItem":"BOOKKEY1","linkMode":"linked_url","contentType":"application/pdf"}},
                     {"key":"REALEPUB","links":{"alternate":{"href":"https://www.zotero.org/bsletten/items/REALEPUB"}},"data":{"parentItem":"BOOKKEY1","linkMode":"imported_file","contentType":"application/epub+zip"}}]"#
            } else {
                b"[]"
            };
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: body.to_vec().into(),
            })
        }
    }

    /// End to end, the thing Brian actually asked for: run the pass, then render the room and find
    /// the card pointing at the readable copy instead of an Open Library search.
    ///
    /// Also pins the two rules that are easy to lose: the key is read as a RESOURCE (an empty
    /// keystore makes the pass fail, not silently skip), and the `linked_url` PDF decoy loses to
    /// the stored EPUB.
    #[test]
    fn the_pass_links_a_book_card_to_its_readable_copy() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let secrets: Arc<dyn ikigai_secret::Backend> =
            Arc::new(ikigai_secret::FileBackend::new(dir.path()));
        let kernel = || {
            maintenance_kernel(
                dir.path().to_path_buf(),
                Some(z.clone()),
                None,
                dir.path().join("st.json"),
                tags.clone(),
                Arc::new(CannedZotero),
                Arc::clone(&secrets),
                default_llm_registry(),
                "ollama",
            )
        };
        let pass = || {
            futures::executor::block_on(kernel().issue(
                Request::new(Verb::Source, Iri::parse("urn:cms:zotero-links").unwrap()),
                &Capability::root(),
            ))
        };

        // No key in the keystore → the pass fails loudly. A missing credential is a broken
        // configuration, not a reason to quietly write an empty overlay.
        assert!(pass().is_err(), "no key must fail, not no-op");

        secrets.set("zotero-api-key", b"s3cret").unwrap();
        let summary = String::from_utf8(pass().expect("pass runs").bytes).unwrap();
        assert!(summary.contains("1 by ISBN"), "summary: {summary}");

        // The overlay carries the durable identity AND the reader link — and points at the stored
        // EPUB, not the linked_url decoy that advertised a PDF.
        let overlay = std::fs::read_to_string(&tags.zotero_links).unwrap();
        assert!(
            overlay.contains("<urn:zotero:item:BOOKKEY1>"),
            "durable identity: {overlay}"
        );
        assert!(
            overlay.contains("https://www.zotero.org/bsletten/items/REALEPUB"),
            "the stored EPUB wins: {overlay}"
        );
        assert!(!overlay.contains("DECOYPDF"), "decoy linked: {overlay}");

        // And the room renders it: the card's href is the reader, not an Open Library search.
        let view = Request::new(Verb::Source, Iri::parse("urn:cms:type:book").unwrap());
        let html = String::from_utf8(
            futures::executor::block_on(kernel().issue(view, &Capability::root()))
                .expect("renders")
                .bytes,
        )
        .unwrap();
        assert!(
            html.contains("https://www.zotero.org/bsletten/items/REALEPUB"),
            "the card opens the book: {html}"
        );
        assert!(
            !html.contains("openlibrary.org/search"),
            "a linked book no longer falls back: {html}"
        );
    }

    /// The Zotero link pass under the authority `cms-zotero-links` runs it with (ledger #889): its
    /// three grants carry the whole pass (the same link lands as under root), and the same
    /// capability is refused the keystore's other entries, other hosts (OpenLibrary included) and a
    /// file write. Fails with root in its place: every refusal below would be granted.
    #[test]
    fn zotero_links_runs_under_its_authority_and_is_refused_outside_it() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let secrets: Arc<dyn ikigai_secret::Backend> =
            Arc::new(ikigai_secret::FileBackend::new(dir.path()));
        secrets.set("zotero-api-key", b"s3cret").unwrap();
        secrets.set("another-key", b"not yours").unwrap();
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            dir.path().join("st.json"),
            tags.clone(),
            Arc::new(CannedZotero),
            Arc::clone(&secrets),
            default_llm_registry(),
            "ollama",
        );
        let llm = &default_llm_registry().providers[0];
        let cap = PassAuthority::new(dir.path(), llm)
            .expect("an authority")
            .zotero_links;
        let issue = |req: Request| futures::executor::block_on(kernel.issue(req, &cap));

        let pass = Request::new(Verb::Source, Iri::parse("urn:cms:zotero-links").unwrap());
        let summary = String::from_utf8(issue(pass).expect("zotero-links runs").bytes).unwrap();
        assert!(summary.contains("1 by ISBN"), "summary: {summary}");
        let overlay = std::fs::read_to_string(&tags.zotero_links).unwrap();
        assert!(overlay.contains("REALEPUB"), "the link landed: {overlay}");

        let refused = |req: Request, what: &str| match issue(req) {
            Err(Error::Denied(_)) => {}
            other => panic!("{what}: expected Denied, got {other:?}"),
        };
        refused(
            Request::new(Verb::Source, Iri::parse("urn:secret:another-key").unwrap()),
            "another keystore entry",
        );
        refused(
            Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://example.com/".to_vec())),
            "a host that is not the Zotero API",
        );
        refused(
            Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://openlibrary.org/".to_vec())),
            "OpenLibrary, which only tag-suggest asks",
        );
        refused(
            Request::new(Verb::Sink, Iri::parse("urn:cms:link-keep").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://x.example/".to_vec())),
            "a file write",
        );
    }

    #[test]
    fn parse_llm_tags_slugs_splits_dedupes_and_caps() {
        let tags = parse_llm_tags("Rust, systems programming; rust\ndistributed systems, networking, extra one two three four five");
        assert_eq!(
            tags,
            vec![
                "rust".to_string(),
                "systems-programming".to_string(),
                "distributed-systems".to_string(),
                "networking".to_string()
            ]
        );
    }

    #[test]
    fn the_multi_isbn_field_becomes_one_request_asking_for_every_edition() {
        // THE BUG THIS FIXES. 454 of the library's 1,362 ISBN-bearing books carry a field like
        // this, and it used to go out whole: `bibkeys=ISBN:978-1-119-00120-1%20978-...`, which is
        // not an ISBN and matched nothing. Best-effort lookup meant no error — the book just fell
        // through to the title search and got weaker tags.
        let url = ol_bibkeys_url("978-1-119-00120-1%20978-1-119-00119-5%20978-1-119-00121-8")
            .expect("a field with ISBNs yields a lookup");
        assert_eq!(
            url,
            "https://openlibrary.org/api/books?bibkeys=ISBN:9781119001201,ISBN:9781119001195,\
             ISBN:9781119001218&format=json&jscmd=data",
            "every edition, one round trip"
        );
        // The pasted field must not survive anywhere in the query.
        assert!(!url.contains("%20"), "{url}");
        assert!(!url.contains('-'), "{url}");
    }

    #[test]
    fn a_field_with_no_isbn_is_not_worth_a_round_trip() {
        // No key can match, so there is nothing to ask: the caller goes straight to the title
        // search instead of spending a request to learn that.
        assert_eq!(ol_bibkeys_url(""), None);
        assert_eq!(ol_bibkeys_url("n/a"), None);
        // And a single ordinary ISBN still asks for exactly itself.
        assert_eq!(
            ol_bibkeys_url("978-3-319-23093-1").as_deref(),
            Some(
                "https://openlibrary.org/api/books?bibkeys=ISBN:9783319230931&format=json&jscmd=data"
            )
        );
    }

    #[test]
    fn filter_subjects_drops_codes_headers_and_verbose_slugs_and_caps() {
        let raw: Vec<String> = [
            "Rust (Computer program language)",
            "Com051260",            // BISAC code
            "cs.cmp_sc.app_sw",     // classification code (has '.')
            "BUSINESS & ECONOMICS", // all-caps header
            "Systems programming",
            "General computing extra words here now", // too verbose (>4 words)
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let tags = filter_subjects(&raw);
        assert!(
            tags.contains(&"rust-computer-program-language".to_string()),
            "{tags:?}"
        );
        assert!(
            tags.contains(&"systems-programming".to_string()),
            "{tags:?}"
        );
        assert!(
            !tags.iter().any(|t| t.contains("com051260")),
            "BISAC dropped: {tags:?}"
        );
        assert!(
            !tags.iter().any(|t| t.contains('.')),
            "codes dropped: {tags:?}"
        );
        assert!(
            !tags.contains(&"business-economics".to_string()),
            "header dropped: {tags:?}"
        );
        assert!(
            !tags.iter().any(|t| t.matches('-').count() > 3),
            "verbose dropped: {tags:?}"
        );
        assert!(tags.len() <= 4);
    }

    /// A tempdir with a near-empty bookmarks file (so the graph assembles) and an untagged book
    /// whose subject IRI carries its ISBN. Returns (dir, zotero path).
    fn untagged_book_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(&bm, "* Bookmarks\n").unwrap();
        let z = dir.path().join("z.rdf");
        std::fs::write(
            &z,
            r##"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:bib="http://purl.org/net/biblio#" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:z="http://www.zotero.org/namespaces/export#">
  <bib:Book rdf:about="urn:isbn:9781617294556"><z:itemType>book</z:itemType><dc:title>Rust in Action</dc:title></bib:Book>
</rdf:RDF>"##,
        )
        .unwrap();
        (dir, z)
    }

    #[test]
    fn tag_suggest_writes_the_llms_refined_tags_for_an_untagged_book() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        // RoutedCanned: /models probe → up, OpenLibrary → noisy subjects, chat → "rust, systems-programming".
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            dir.path().join("st.json"),
            tags.clone(),
            Arc::new(RoutedCanned),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:tag-suggest").unwrap());
        let repr = futures::executor::block_on(kernel.issue(req, &Capability::root()))
            .expect("tag-suggest runs");
        let summary = String::from_utf8(repr.bytes).unwrap();
        assert!(summary.contains("2 suggestions"), "summary: {summary}");
        assert!(
            summary.contains("1 via LLM"),
            "source differentiated: {summary}"
        );
        // The LLM's tags landed (not the raw/deterministic ones), keyed on the book IRI.
        let sug = crate::tagstore::entries(&tags.suggestions);
        let landed: Vec<&str> = sug.iter().map(|e| e.tag.as_str()).collect();
        assert!(landed.contains(&"rust"), "{landed:?}");
        assert!(landed.contains(&"systems-programming"), "{landed:?}");
        assert_eq!(sug.len(), 2, "{landed:?}");
        assert!(
            sug.iter().all(|e| e.iri.starts_with("urn:cms:book:")),
            "{sug:?}"
        );
    }

    /// The tag-suggest pass under the authority the server SCHEDULES it with (ledger #889): its
    /// three grants are enough for the whole pass (the same two LLM tags land as under root), and
    /// the kernel refuses the same capability everything else the room's maintenance kernel can do.
    #[test]
    fn tag_suggest_runs_under_its_scheduled_authority_and_is_refused_outside_it() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            dir.path().join("st.json"),
            tags.clone(),
            Arc::new(RoutedCanned),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let llm = &default_llm_registry().providers[0];
        let cap = PassAuthority::new(dir.path(), llm)
            .expect("an authority")
            .tag_suggest;
        let issue = |req: Request| futures::executor::block_on(kernel.issue(req, &cap));

        let pass = Request::new(Verb::Source, Iri::parse("urn:cms:tag-suggest").unwrap());
        let summary = String::from_utf8(issue(pass).expect("tag-suggest runs").bytes).unwrap();
        assert!(summary.contains("2 suggestions"), "summary: {summary}");
        assert!(
            summary.contains("1 via LLM"),
            "the LLM was reached: {summary}"
        );
        assert_eq!(crate::tagstore::entries(&tags.suggestions).len(), 2);

        let refused = |req: Request, what: &str| match issue(req) {
            Err(Error::Denied(_)) => {}
            other => panic!("{what}: expected Denied, got {other:?}"),
        };
        refused(
            Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://example.com/".to_vec())),
            "a host that is not OpenLibrary or the LLM",
        );
        refused(
            Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
                .with_arg("url", ArgRef::Inline(b"http://localhost:1062/".to_vec())),
            "another port on the LLM's host",
        );
        refused(
            Request::new(
                Verb::Source,
                Iri::parse("urn:secret:zotero-api-key").unwrap(),
            ),
            "the keystore",
        );
        refused(
            Request::new(Verb::Source, Iri::parse("urn:cms:zotero-links").unwrap()),
            "the Zotero link pass, which reads a credential",
        );
        refused(
            Request::new(Verb::Sink, Iri::parse("urn:cms:link-keep").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://x.example/".to_vec())),
            "a file write",
        );
    }

    /// Why the link-check pass keeps ROOT when it is scheduled (ledger #889): its hosts are
    /// whatever the bookmarks name, the net ACL grants hosts one by one, and a host its grants miss
    /// is refused with a non-transient `Denied` that the pass reads as an answered request. So a
    /// narrowed link-check does not fail loudly: it records a DEAD link as `ok`. Under root the
    /// same link is `gone`.
    #[test]
    fn a_link_check_without_its_hosts_reads_a_dead_link_as_alive() {
        let run = |cap: &Capability| {
            let dir = tempfile::tempdir().unwrap();
            let bm = dir.path().join("old-org/pinboard-bookmarks.org");
            std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
            std::fs::write(&bm, "* Bookmarks\n** [[https://dead.example/page][Dead]]\n").unwrap();
            let status_path = dir.path().join("st.json");
            let kernel = maintenance_kernel(
                dir.path().to_path_buf(),
                None,
                None,
                status_path.clone(),
                crate::tagstore::TagPaths::in_dir(dir.path()),
                Arc::new(Canned {
                    status: 404,
                    sends: Arc::new(AtomicU32::new(0)),
                }),
                test_secrets(),
                default_llm_registry(),
                "ollama",
            );
            let cap = match cap.scopes() {
                // The jail read this fixture needs, beside whatever net grant `cap` holds.
                Some(scopes) => Capability::scoped(
                    scopes
                        .iter()
                        .cloned()
                        .chain([format!("urn:cap:fs:read:{}", dir.path().display())]),
                ),
                None => Capability::root(),
            };
            let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
            futures::executor::block_on(kernel.issue(req, &cap)).expect("pass runs");
            load_status(&status_path)
                .into_values()
                .next()
                .expect("one entry")
                .status
        };
        assert_eq!(run(&Capability::root()), "gone");
        // Any net grant at all passes the pass's own `urn:cap:net:*` floor; just not this host's.
        assert_eq!(
            run(&Capability::scoped([format!(
                "urn:cap:net:{OPENLIBRARY_HOST}"
            )])),
            "ok"
        );
    }

    #[test]
    fn a_dismissed_book_drops_out_of_the_candidate_set() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            dir.path().join("st.json"),
            tags.clone(),
            Arc::new(RoutedCanned),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        // Find the book IRI and dismiss a tag on it (as the `x` button does).
        let sel = Request::new(Verb::Source, Iri::parse("urn:sparql:select").unwrap())
            .with_arg(
                "query",
                ArgRef::Inline(b"PREFIX cms: <https://ikigai-rs.dev/ns/cms#> SELECT ?id WHERE { ?id a cms:Book } LIMIT 1".to_vec()),
            )
            .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()));
        let repr = futures::executor::block_on(kernel.issue(sel, &Capability::root())).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&repr.bytes).unwrap();
        let id = v["results"]["bindings"][0]["id"]["value"]
            .as_str()
            .unwrap()
            .to_string();
        tags.reject(&id, "not-a-fit");

        // Now the pass finds no candidate (the sole book is dismissed) — no OpenLibrary/LLM churn.
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:tag-suggest").unwrap());
        let repr = futures::executor::block_on(kernel.issue(req, &Capability::root()))
            .expect("tag-suggest runs");
        let summary = String::from_utf8(repr.bytes).unwrap();
        assert!(summary.contains("across 0/0"), "book excluded: {summary}");
        assert!(crate::tagstore::entries(&tags.suggestions).is_empty());
    }

    #[test]
    fn tag_suggest_skips_when_the_llm_is_down() {
        let (dir, z) = untagged_book_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        // Every request 503s → the liveness probe reads `false` → the pass no-ops.
        let sends = Arc::new(AtomicU32::new(0));
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            dir.path().join("st.json"),
            tags.clone(),
            Arc::new(Canned {
                status: 503,
                sends: Arc::clone(&sends),
            }),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:tag-suggest").unwrap());
        let repr = futures::executor::block_on(kernel.issue(req, &Capability::root()))
            .expect("tag-suggest runs");
        assert!(
            String::from_utf8_lossy(&repr.bytes).contains("skipped"),
            "should skip when LLM down"
        );
        // Nothing written, and no OpenLibrary call was made (only the one liveness probe).
        assert!(crate::tagstore::entries(&tags.suggestions).is_empty());
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "only the liveness probe ran"
        );
    }

    #[derive(Clone)]
    struct TestClock(Arc<AtomicU64>);
    impl Clock for TestClock {
        fn now(&self) -> Time {
            Time::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    fn kernel_over(
        status: u16,
        sends: Arc<AtomicU32>,
        clock: TestClock,
        status_path: PathBuf,
    ) -> Kernel {
        kernel_through(Arc::new(Canned { status, sends }), clock, status_path)
    }

    /// [`kernel_over`] with the transport supplied: one fixture bookmark (`https://sci.example`),
    /// the link-check pass, and the status file at `status_path`.
    fn kernel_through(
        transport: Arc<dyn HttpTransport>,
        clock: TestClock,
        status_path: PathBuf,
    ) -> Kernel {
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://sci.example][Science]]\n   :PROPERTIES:\n   :TAGS: science\n   :END:\n",
        )
        .unwrap();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let src = dir.keep();
        let mut spaces =
            crate::cms_spaces_with(src, None, None, None, tags, Some(status_path.clone()));
        spaces.push(Arc::new(ikigai_http::space(transport)) as Arc<dyn Space>);
        spaces.push(Arc::new(EndpointSpace::new().bind(
            Exact::new("urn:cms:linkcheck"),
            LinkCheckPass { status_path },
        )) as Arc<dyn Space>);
        Kernel::new(Arc::new(Fallback::new(spaces)))
            .with_clock(Arc::new(clock))
            .with_failure_ceiling(PASS_FAILURE_CEILING)
    }

    /// A HEAD-hostile origin: every HEAD is answered `head`, every GET `get`, and the sends are
    /// counted so a test can say how many times the pass knocked.
    struct HeadThenGet {
        head: u16,
        get: u16,
        sends: Arc<AtomicU32>,
    }
    #[async_trait]
    impl HttpTransport for HeadThenGet {
        async fn send(&self, req: HttpRequest) -> std::result::Result<HttpResponse, String> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                status: if req.method == ikigai_http::Method::Head {
                    self.head
                } else {
                    self.get
                },
                headers: Vec::new(),
                body: Vec::new().into(),
            })
        }
    }

    /// A HEAD 404 is confirmed with a GET, and the GET's answer is read through ikigai-http 0.3.0's
    /// status table (ledger #1546): a 429 is `RetryAfter` and a 500 is `Endpoint`, neither
    /// transient, so the origin ANSWERED and the link is `ok`, in two sends and with no backoff
    /// retry. Under ikigai-http 0.2.0 both were the transient `Unavailable`, the link went
    /// `unreachable`, and the pass knocked a third time after the backoff. A 401 was `Denied` and
    /// is `Refused`: `ok` both before and after, pinned so the arm stays shared. A 503 with no
    /// `Retry-After` is still `Unavailable`, so it is still `unreachable`, still retried.
    #[test]
    fn a_get_that_answers_429_or_500_after_a_head_404_is_alive() {
        for (get, status, sends_expected) in [
            (429, "ok", 2),
            (500, "ok", 2),
            (401, "ok", 2),
            (503, "unreachable", 3),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let status_path = dir.path().join("status.json");
            let sends = Arc::new(AtomicU32::new(0));
            let kernel = kernel_through(
                Arc::new(HeadThenGet {
                    head: 404,
                    get,
                    sends: Arc::clone(&sends),
                }),
                TestClock(Arc::new(AtomicU64::new(0))),
                status_path.clone(),
            );
            run_pass(&kernel);
            let entry = load_status(&status_path)
                .remove("https://sci.example")
                .unwrap_or_else(|| panic!("GET {get}: the fixture link was checked"));
            assert_eq!(entry.status, status, "GET {get}: {}", entry.reason);
            assert_eq!(
                sends.load(Ordering::SeqCst),
                sends_expected,
                "GET {get}: HEAD, GET, and a backoff retry only for a transient failure"
            );
        }
    }

    /// The kernel every pass runs in ([`maintenance_kernel`]) caches no failure, so a second read
    /// of a failing origin knocks again ([`PASS_FAILURE_CEILING`]). ikigai-http states a 60 s
    /// failure expiry for a 503 with no `Retry-After`; under core's default five-minute ceiling the
    /// second GET below was served from the cache and the origin saw one send, which is what made
    /// the link checker's backoff retry a no-op after the core 0.5 cascade.
    #[test]
    fn the_maintenance_kernel_rereads_a_failing_origin() {
        let dir = tempfile::tempdir().unwrap();
        let sends = Arc::new(AtomicU32::new(0));
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            None,
            None,
            dir.path().join("st.json"),
            crate::tagstore::TagPaths::in_dir(dir.path()),
            Arc::new(HeadThenGet {
                head: 503,
                get: 503,
                sends: Arc::clone(&sends),
            }),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let get = || {
            Request::new(Verb::Source, Iri::parse("urn:http:get").unwrap())
                .with_arg("url", ArgRef::Inline(b"https://sci.example/".to_vec()))
                .with_arg(
                    "max_age",
                    ArgRef::Inline(WEEK_SECS.to_string().into_bytes()),
                )
        };
        for n in 1..=2 {
            match futures::executor::block_on(kernel.issue(get(), &Capability::root())) {
                Err(e) => assert!(e.is_transient(), "read {n}: a 503 is transient: {e}"),
                Ok(_) => panic!("read {n}: a 503 is a failure"),
            }
            assert_eq!(
                sends.load(Ordering::SeqCst),
                n,
                "read {n} reached the origin"
            );
        }
    }

    /// A transport whose every send fails with the given error string, counting the attempts (so a
    /// test can assert what the pass DIDN'T check, not just what it recorded).
    struct Failing {
        text: &'static str,
        sends: Arc<AtomicU32>,
    }

    impl Failing {
        fn new(text: &'static str) -> Self {
            Failing {
                text,
                sends: Arc::new(AtomicU32::new(0)),
            }
        }

        fn counted(text: &'static str, sends: Arc<AtomicU32>) -> Self {
            Failing { text, sends }
        }
    }

    #[async_trait]
    impl HttpTransport for Failing {
        async fn send(&self, _req: HttpRequest) -> std::result::Result<HttpResponse, String> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Err(self.text.to_string())
        }
    }

    /// A kernel over a fixture bookmarks file whose every fetch fails with `err`.
    fn failing_kernel(
        dir: &std::path::Path,
        bookmarks: &str,
        err: &'static str,
        sends: Arc<AtomicU32>,
    ) -> (Kernel, PathBuf) {
        let bm = dir.join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(&bm, bookmarks).unwrap();
        let status_path = dir.join("st.json");
        let kernel = maintenance_kernel(
            dir.to_path_buf(),
            None,
            None,
            status_path.clone(),
            crate::tagstore::TagPaths::in_dir(dir),
            Arc::new(Failing::counted(err, sends)),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        (kernel, status_path)
    }

    fn run_pass(kernel: &Kernel) {
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
        futures::executor::block_on(kernel.issue(req, &Capability::root())).expect("pass runs");
    }

    fn sink_url(kernel: &Kernel, iri: &str, url: &str) -> String {
        let req = Request::new(Verb::Sink, Iri::parse(iri).unwrap())
            .with_arg("url", ArgRef::Inline(url.as_bytes().to_vec()));
        let repr = futures::executor::block_on(kernel.issue(req, &Capability::root()))
            .unwrap_or_else(|e| panic!("{iri} resolves: {e}"));
        String::from_utf8_lossy(&repr.bytes).into_owned()
    }

    /// The transport tag a bot-walled edge produces: the connection was established, then nothing
    /// came back (measured against washingtonpost.com — see [`reached_a_server`]).
    const REFUSED_ERR: &str = "error sending request: [refused] operation timed out";

    #[test]
    fn a_refused_link_is_reported_as_unverified_and_never_offered_for_removal() {
        let dir = tempfile::tempdir().unwrap();
        let (kernel, status_path) = failing_kernel(
            dir.path(),
            "* Bookmarks\n** [[https://walled.example][Walled]]\n",
            REFUSED_ERR,
            Arc::new(AtomicU32::new(0)),
        );
        run_pass(&kernel);
        let entry = load_status(&status_path)
            .into_values()
            .next()
            .expect("one entry");
        assert_eq!(entry.status, "refused", "reason: {}", entry.reason);

        // The worksheet says what happened, and does NOT say dead.
        let org = std::fs::read_to_string(status_path.with_file_name("dead-links.org")).unwrap();
        assert!(org.contains("Refused at the edge"), "{org}");
        assert!(org.contains("refused at the edge for"), "{org}");
        assert!(
            !org.contains("· dead "),
            "a refused link must never be rendered as dead: {org}"
        );

        // The room renders it as a flagged card with per-card actions — and offers no purge at all,
        // since the only broken link here is one nothing can be concluded about.
        let rreq = Request::new(Verb::Source, Iri::parse("urn:cms:review").unwrap());
        let rrepr = futures::executor::block_on(kernel.issue(rreq, &Capability::root()))
            .expect("review resolves");
        let html = String::from_utf8_lossy(&rrepr.bytes);
        assert!(html.contains("https://walled.example"), "{html}");
        assert!(html.contains("refused at the edge for"), "{html}");
        assert!(
            !html.contains("/r/urn:cms:purge"),
            "no purge button anywhere: {html}"
        );
        assert!(html.contains("/link/remove?url="), "{html}");
        assert!(html.contains("/link/keep?url="), "{html}");
        // The classifier's internal marker is not something Brian should ever read on a card.
        assert!(!html.contains("[refused]"), "marker leaked: {html}");
        assert!(!entry.reason.contains("[refused]"), "{}", entry.reason);
    }

    #[test]
    fn a_kept_link_survives_the_next_full_pass() {
        // The escape hatch has to outlive the runs, or it is not an escape hatch: the WaPo case is
        // precisely a link that will keep failing the check forever while being perfectly alive.
        let dir = tempfile::tempdir().unwrap();
        let sends = Arc::new(AtomicU32::new(0));
        let (kernel, status_path) = failing_kernel(
            dir.path(),
            "* Bookmarks\n** [[https://walled.example][Walled]]\n** [[https://other.example][Other]]\n",
            REFUSED_ERR,
            Arc::clone(&sends),
        );
        run_pass(&kernel);
        assert_eq!(sends.load(Ordering::SeqCst), 2, "both checked on run 1");

        assert!(sink_url(&kernel, "urn:cms:link-keep", "https://walled.example").contains("kept"));
        let kept_stamp = load_status(&status_path)["https://walled.example"].kept_at;
        assert!(kept_stamp > 0, "keep is persisted");

        // Run 2 immediately: the kept link is demoted to the weekly background re-check, so it is
        // not even fetched — the point being that a kept bot-walled link stops costing a stall.
        sends.store(0, Ordering::SeqCst);
        run_pass(&kernel);
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "only the undecided link is re-checked"
        );

        // Age BOTH entries past the week so run 3 genuinely re-checks the kept one and folds a
        // fresh outcome over it — the path where the decision could actually be lost.
        let mut cache = load_status(&status_path);
        let stale = unix_now().saturating_sub(2 * WEEK_SECS);
        for s in cache.values_mut() {
            s.checked_at = stale;
        }
        save_status(&status_path, &cache).unwrap();
        sends.store(0, Ordering::SeqCst);
        run_pass(&kernel);
        assert_eq!(sends.load(Ordering::SeqCst), 2, "both re-checked on run 3");

        let after = load_status(&status_path);
        let kept = &after["https://walled.example"];
        assert_eq!(
            kept.kept_at, kept_stamp,
            "the keep survived a full re-check"
        );
        assert_eq!(kept.status, "refused", "and it is still checked honestly");

        // It stays out of the review and the worksheet; the undecided one stays in.
        let rreq = Request::new(Verb::Source, Iri::parse("urn:cms:review").unwrap());
        let html = String::from_utf8_lossy(
            &futures::executor::block_on(kernel.issue(rreq, &Capability::root()))
                .expect("review resolves")
                .bytes,
        )
        .into_owned();
        assert!(
            !html.contains("walled.example"),
            "kept link is gone: {html}"
        );
        assert!(html.contains("other.example"), "the other remains: {html}");
        let org = std::fs::read_to_string(status_path.with_file_name("dead-links.org")).unwrap();
        assert!(!org.contains("walled.example"), "{org}");
        assert!(org.contains("other.example"), "{org}");
    }

    /// Concurrent per-card removals must all land. The page server runs each request on its own
    /// task of a multi-threaded runtime, so `x` clicks in quick succession strike the bookmarks
    /// file at once, and each strike writes the shared backup and then the file. On c54bb72, 11 of
    /// 12 concurrent removals came back refused (`….one.bak changed on disk while the request was
    /// being served; retry`), shown in the room as a failed action. Strikes are serialized per
    /// file in this process now, so each one reads the file the previous one wrote.
    #[test]
    fn concurrent_per_card_removals_all_land() {
        const N: usize = 12;
        let mut org = String::from("* Bookmarks\n");
        for i in 0..N {
            org.push_str(&format!("** [[https://drop{i}.example][Drop {i}]]\n"));
        }
        org.push_str("** [[https://stay.example][Stay]]\n");
        for round in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let (kernel, _status) =
                failing_kernel(dir.path(), &org, REFUSED_ERR, Arc::new(AtomicU32::new(0)));
            let barrier = std::sync::Barrier::new(N);
            std::thread::scope(|s| {
                for i in 0..N {
                    let (kernel, barrier) = (&kernel, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        let url = format!("https://drop{i}.example");
                        assert!(sink_url(kernel, "urn:cms:link-remove", &url).contains("removed"));
                    });
                }
            });
            let text =
                std::fs::read_to_string(dir.path().join("old-org/pinboard-bookmarks.org")).unwrap();
            let survivors: Vec<usize> = (0..N)
                .filter(|i| text.contains(&format!("drop{i}.example")))
                .collect();
            assert!(
                survivors.is_empty(),
                "round {round}: removals reported done but resurrected by a concurrent one: \
                 {survivors:?}\n{text}"
            );
            assert!(text.contains("stay.example"), "{text}");
        }
    }

    #[test]
    fn per_card_remove_strikes_one_url_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let (kernel, status_path) = failing_kernel(
            dir.path(),
            "* Bookmarks\n** [[https://drop.example][Drop]]\n   :PROPERTIES:\n   :TAGS: x\n   :END:\n** [[https://stay.example][Stay]]\n",
            REFUSED_ERR,
            Arc::new(AtomicU32::new(0)),
        );
        run_pass(&kernel);
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");

        assert!(
            sink_url(&kernel, "urn:cms:link-remove", "https://drop.example").contains("removed")
        );
        let text = std::fs::read_to_string(&bm).unwrap();
        assert!(!text.contains("drop.example"), "struck: {text}");
        assert!(!text.contains(":TAGS: x"), "drawer went with it: {text}");
        assert!(text.contains("stay.example"), "the other survives: {text}");
        assert!(!load_status(&status_path).contains_key("https://drop.example"));
        // A backup of the pre-removal content exists, on its OWN file (a one-off removal must not
        // clobber a bulk purge's backup).
        let bak =
            std::fs::read_to_string(dir.path().join("old-org/pinboard-bookmarks.org.one.bak"))
                .expect("backup written");
        assert!(bak.contains("drop.example"), "{bak}");

        // Doing it again is a no-op with the same answer — a button the user may double-click.
        assert!(
            sink_url(&kernel, "urn:cms:link-remove", "https://drop.example").contains("removed")
        );
        assert_eq!(std::fs::read_to_string(&bm).unwrap(), text, "unchanged");
        // Keeping a URL that isn't in the cache at all is likewise not an error.
        assert!(
            sink_url(&kernel, "urn:cms:link-keep", "https://never-seen.example").contains("kept")
        );
    }

    #[test]
    fn a_confirmed_dead_domain_is_its_own_reviewed_set() {
        let dir = tempfile::tempdir().unwrap();
        let (kernel, status_path) = failing_kernel(
            dir.path(),
            "* Bookmarks\n** [[https://nx.example][NX]]\n",
            "error sending request: [nxdomain] nodename nor servname provided, or not known",
            Arc::new(AtomicU32::new(0)),
        );
        run_pass(&kernel);
        // Legacy shape: confirmed NXDOMAIN used to be persisted as `gone`. Reading it must
        // reclassify, or the 404 button would silently offer hundreds of dead domains.
        let mut cache = load_status(&status_path);
        let e = cache.get_mut("https://nx.example").unwrap();
        e.status = "gone".into();
        e.reason = "domain no longer resolves (NXDOMAIN, confirmed across runs)".into();
        save_status(&status_path, &cache).unwrap();
        let reloaded = load_status(&status_path);
        assert_eq!(reloaded["https://nx.example"].status, "nxdomain");

        let now = unix_now();
        assert!(RemovalSet::NxDomain
            .candidates(&reloaded, now)
            .contains("https://nx.example"));
        assert!(
            RemovalSet::Gone.candidates(&reloaded, now).is_empty(),
            "the 404 set must not claim a dead domain"
        );

        // Its confirm prompt is its own action on its own route, and the 404 prompt no longer
        // claims to cover NXDOMAIN.
        let dreq = Request::new(Verb::Source, Iri::parse("urn:cms:purge-domains").unwrap());
        let dhtml = String::from_utf8_lossy(
            &futures::executor::block_on(kernel.issue(dreq, &Capability::root()))
                .expect("dead-domain confirm resolves")
                .bytes,
        )
        .into_owned();
        assert!(dhtml.contains("hx-post=\"/purge-domains\""), "{dhtml}");
        assert!(dhtml.contains("domain no longer resolves"), "{dhtml}");
        let greq = Request::new(Verb::Source, Iri::parse("urn:cms:purge").unwrap());
        let ghtml = String::from_utf8_lossy(
            &futures::executor::block_on(kernel.issue(greq, &Capability::root()))
                .expect("gone confirm resolves")
                .bytes,
        )
        .into_owned();
        assert!(!ghtml.contains("NXDOMAIN"), "{ghtml}");

        // Executing it strikes the domain and backs up to its own file.
        let xreq = Request::new(Verb::Sink, Iri::parse("urn:cms:purge-domains").unwrap());
        futures::executor::block_on(kernel.issue(xreq, &Capability::root()))
            .expect("dead-domain purge executes");
        let text =
            std::fs::read_to_string(dir.path().join("old-org/pinboard-bookmarks.org")).unwrap();
        assert!(!text.contains("nx.example"), "{text}");
        assert!(dir
            .path()
            .join("old-org/pinboard-bookmarks.org.domains.bak")
            .is_file());
    }

    #[test]
    fn nxdomain_needs_a_gapped_second_sighting_before_gone() {
        // Run ONE through the whole pass: a tagged DNS failure parks as `unreachable`
        // with the NXDOMAIN reason — never straight to `gone` (a loaded resolver answers
        // EAI_NONAME for live names; seen flagging simonstl.com while it resolved fine).
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(&bm, "* Bookmarks\n** [[https://dead.example][Dead]]\n").unwrap();
        let status_path = dir.path().join("st.json");
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            None,
            None,
            status_path.clone(),
            crate::tagstore::TagPaths::in_dir(dir.path()),
            Arc::new(Failing::new(
                "error sending request: [nxdomain] failed to lookup address information: \
                 nodename nor servname provided, or not known",
            )),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
        futures::executor::block_on(kernel.issue(req, &Capability::root())).expect("pass runs");
        let entry = load_status(&status_path)
            .into_values()
            .next()
            .expect("one entry");
        assert_eq!(entry.status, "unreachable", "reason: {}", entry.reason);
        assert!(
            entry.reason.contains("NXDOMAIN"),
            "reason: {}",
            entry.reason
        );

        // A second sighting INSIDE the gap still doesn't confirm (one sick-resolver
        // episode can't confirm itself)…
        let now = entry.checked_at + NXDOMAIN_CONFIRM_GAP_SECS - 1;
        let soon = merge(Some(&entry), "s", "http://x", "X", &Outcome::NxDomain, now);
        assert_eq!(soon.status, "unreachable");

        // …but past the gap the second sighting confirms the domain is gone, and sustained-deadness
        // tracking carried through (count 2, first_broken preserved).
        let now = entry.checked_at + NXDOMAIN_CONFIRM_GAP_SECS;
        let confirmed = merge(Some(&entry), "s", "http://x", "X", &Outcome::NxDomain, now);
        assert_eq!(confirmed.status, "nxdomain", "reason: {}", confirmed.reason);
        assert!(
            confirmed.reason.contains("confirmed"),
            "{}",
            confirmed.reason
        );
        assert_eq!(confirmed.broken_count, 2);
        assert_eq!(confirmed.first_broken_at, entry.first_broken_at);

        // A prior NON-dns failure never fast-paths: NXDOMAIN after plain unreachable
        // restarts the confirmation, and a plain failure stays on the observation path.
        let plain = st("unreachable", 0, 3);
        let after_plain = merge(Some(&plain), "s", "http://x", "X", &Outcome::NxDomain, now);
        assert_eq!(after_plain.status, "unreachable");
        assert!(matches!(
            transport_outcome("error sending request: connection refused".into()),
            Outcome::Unreachable(_)
        ));
    }

    #[test]
    fn the_pass_never_checks_a_books_synthetic_identifier() {
        let (dir, z) = untagged_book_fixture();
        // One real bookmark beside the book — the only URL the pass may touch. The book's
        // graph entry carries a synthetic OpenLibrary-search dc:identifier; checking it is
        // pointless and hammers one host per book (seen live: OL dropped the connections).
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::write(&bm, "* Bookmarks\n** [[https://sci.example][Science]]\n").unwrap();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let status_path = dir.path().join("st.json");
        let sends = Arc::new(AtomicU32::new(0));
        let kernel = maintenance_kernel(
            dir.path().to_path_buf(),
            Some(z),
            None,
            status_path.clone(),
            tags,
            Arc::new(Canned {
                status: 200,
                sends: Arc::clone(&sends),
            }),
            test_secrets(),
            default_llm_registry(),
            "ollama",
        );
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
        futures::executor::block_on(kernel.issue(req, &Capability::root())).expect("pass runs");
        // A 200 HEAD needs no confirming GET, so one checkable URL = exactly one send.
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "only the bookmark URL is fetched — never the book's OpenLibrary link"
        );
        let cache = load_status(&status_path);
        assert!(
            cache.keys().all(|u| !u.contains("openlibrary")),
            "no OL entry in the status cache: {:?}",
            cache.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn sourcing_the_pass_checks_bookmarks_and_persists_status() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("status.json");
        let clock = TestClock(Arc::new(AtomicU64::new(0)));
        // The one fixture bookmark returns 404 → gone.
        let kernel = kernel_over(404, Arc::new(AtomicU32::new(0)), clock, status_path.clone());
        let req = Request::new(Verb::Source, Iri::parse("urn:cms:linkcheck").unwrap());
        let repr =
            futures::executor::block_on(kernel.issue(req, &Capability::root())).expect("pass runs");
        let summary = String::from_utf8(repr.bytes).unwrap();
        assert!(summary.contains("1 gone"), "summary: {summary}");
        // Status was persisted, and the bookmark is recorded gone.
        let cache = load_status(&status_path);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.values().next().unwrap().status, "gone");

        // The status indicator resource is mounted in the same kernel and resolves (the views
        // read the SAME threaded status path the pass writes — the point of the threading).
        let sreq = Request::new(Verb::Source, Iri::parse("urn:cms:linkstatus").unwrap());
        assert!(
            futures::executor::block_on(kernel.issue(sreq, &Capability::root())).is_ok(),
            "urn:cms:linkstatus resolves"
        );

        // Add to the same controlled cache the pass wrote a durably-unreachable entry (old +
        // many runs) and an observing one (too few runs) so the review exercises BOTH the gone
        // section AND the durable-unreachable section + the note.
        let mut cache = load_status(&status_path);
        let mut durable = st("unreachable", 0, 4); // first_broken at epoch (>7d ago), 4 runs
        durable.url = "http://durable.example".into();
        cache.insert(durable.url.clone(), durable);
        let mut observing = st("unreachable", 0, 1); // only 1 run → still under observation
        observing.url = "http://observing.example".into();
        cache.insert(observing.url.clone(), observing);
        save_status(&status_path, &cache).unwrap();

        // The review view resolves through the review stylesheet (xrust) — this exercises the
        // whole pipeline (endpoint → build XML → urn:xslt:transform → urn:cms:style:review).
        let rreq = Request::new(Verb::Source, Iri::parse("urn:cms:review").unwrap());
        let rrepr = futures::executor::block_on(kernel.issue(rreq, &Capability::root()))
            .expect("review resolves");
        let html = String::from_utf8_lossy(&rrepr.bytes);
        // Both sections render, each wired to its own purge action, plus the observation note.
        assert!(
            html.contains("/r/urn:cms:purge"),
            "gone purge button: {html}"
        );
        assert!(
            html.contains("/r/urn:cms:purge-unreachable"),
            "unreachable purge button: {html}"
        );
        assert!(
            html.contains("http://durable.example"),
            "durable card renders: {html}"
        );
        assert!(
            html.contains("under observation"),
            "observation note renders: {html}"
        );

        // Both purge confirm prompts (Source — safe, no mutation) resolve and render, each wording
        // its own set and posting to its own route.
        let preq = Request::new(Verb::Source, Iri::parse("urn:cms:purge").unwrap());
        let prepr = futures::executor::block_on(kernel.issue(preq, &Capability::root()))
            .expect("purge confirm resolves");
        assert!(
            String::from_utf8_lossy(&prepr.bytes).contains("hx-post=\"/purge\""),
            "gone purge confirm posts to /purge"
        );
        let ureq = Request::new(
            Verb::Source,
            Iri::parse("urn:cms:purge-unreachable").unwrap(),
        );
        let urepr = futures::executor::block_on(kernel.issue(ureq, &Capability::root()))
            .expect("unreachable purge confirm resolves");
        let uhtml = String::from_utf8_lossy(&urepr.bytes);
        assert!(
            uhtml.contains("hx-post=\"/purge-unreachable\"")
                && uhtml.contains("durably-unreachable"),
            "unreachable purge confirm posts to /purge-unreachable: {uhtml}"
        );

        // Execute the gone purge (Sink): strikes the gone bookmark from the file, prunes the cache,
        // and REGENERATES dead-links.org from the pruned cache — so the worksheet doesn't lag.
        let xreq = Request::new(Verb::Sink, Iri::parse("urn:cms:purge").unwrap());
        let xrepr = futures::executor::block_on(kernel.issue(xreq, &Capability::root()))
            .expect("gone purge executes");
        assert!(
            String::from_utf8_lossy(&xrepr.bytes).contains("Removed"),
            "purge reports removal"
        );
        let org = std::fs::read_to_string(status_path.with_file_name("dead-links.org")).unwrap();
        // The purged gone link is gone from the worksheet; the un-purged unreachables remain, each
        // in its own (now split) section.
        assert!(!org.contains("sci.example"), "purged link dropped: {org}");
        assert!(
            org.contains("http://durable.example"),
            "durable listed: {org}"
        );
        assert!(
            org.contains("removal-eligible") && org.contains("under observation"),
            "worksheet split into durable + observation sections: {org}"
        );
    }

    fn st(status: &str, first: u64, count: u32) -> Status {
        Status {
            url: "http://x".into(),
            subject: "urn:cms:bookmark:x".into(),
            title: "X".into(),
            status: status.into(),
            reason: "r".into(),
            checked_at: first + (count as u64).saturating_sub(1) * 86_400,
            first_broken_at: first,
            broken_count: count,
            kept_at: 0,
        }
    }

    /// A cache keyed the way the real one is (by URL), from entries whose url is already set.
    fn cache_of(items: Vec<Status>) -> HashMap<String, Status> {
        items.into_iter().map(|s| (s.url.clone(), s)).collect()
    }

    /// `st` with a distinct URL, so several can share one cache.
    fn st_at(url: &str, status: &str, first: u64, count: u32) -> Status {
        let mut s = st(status, first, count);
        s.url = url.into();
        s
    }

    #[test]
    fn merge_tracks_sustained_deadness_and_resets_on_recovery() {
        let now0 = 1_000_000u64;
        let first = merge(
            None,
            "s",
            "http://x",
            "X",
            &Outcome::Unreachable("t".into()),
            now0,
        );
        assert_eq!(first.status, "unreachable");
        assert_eq!(first.broken_count, 1);
        let later = merge(
            Some(&first),
            "s",
            "http://x",
            "X",
            &Outcome::Unreachable("t".into()),
            now0 + 86_400,
        );
        assert_eq!(later.broken_count, 2);
        assert_eq!(later.first_broken_at, now0);
        let ok = merge(
            Some(&later),
            "s",
            "http://x",
            "X",
            &Outcome::Alive,
            now0 + 90_000,
        );
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.broken_count, 0);
    }

    #[test]
    fn only_gone_is_removable_never_unreachable() {
        // A definitive 404/410 (`gone`) is removable; `unreachable` never, no matter how many times
        // or how long it has failed (connection errors are too unreliable to delete on).
        assert!(removable(&st("gone", 0, 1)));
        assert!(!removable(&st("unreachable", 0, 9)));
        assert!(!removable(&st("ok", 0, 0)));
        // A confirmed dead domain is its own kind of removable, NOT part of the 404 set — the two
        // buttons must never offer each other's links.
        assert!(dead_domain(&st("nxdomain", 0, 2)));
        assert!(!removable(&st("nxdomain", 0, 2)));
        assert!(!dead_domain(&st("gone", 0, 1)));
    }

    #[test]
    fn refused_is_never_removable_at_any_age_or_by_any_set() {
        // The whole point of the third status: a host that answered the door and then refused the
        // request is evidence about the GATEKEEPER. No amount of repetition converts that into
        // evidence that the page is gone, so no set may ever offer it.
        let now = 400 * 86_400u64;
        let ancient = st("refused", 0, 400); // 400 failed checks over 400 days
        assert!(!removable(&ancient));
        assert!(!dead_domain(&ancient));
        assert!(!durably_unreachable(&ancient, now));
        let cache = cache_of(vec![ancient]);
        for set in [
            RemovalSet::NxDomain,
            RemovalSet::Gone,
            RemovalSet::DurableUnreachable,
        ] {
            assert!(
                set.candidates(&cache, now).is_empty(),
                "a refused link reached a removal set"
            );
        }
        // It IS surfaced, though — flagged, not hidden.
        assert_eq!(buckets(&cache, now).refused.len(), 1);
    }

    #[test]
    fn a_kept_link_is_out_of_every_bucket_and_every_removal_set() {
        let now = 400 * 86_400u64;
        let mut kept_gone = st_at("http://kept", "gone", 0, 9);
        kept_gone.kept_at = now - 86_400;
        let cache = cache_of(vec![kept_gone, st_at("http://open", "gone", 0, 9)]);
        // Kept is a decision about the LINK, so it outranks even a confirmed 404.
        assert_eq!(RemovalSet::Gone.candidates(&cache, now).len(), 1);
        assert!(RemovalSet::Gone
            .candidates(&cache, now)
            .contains("http://open"));
        let b = buckets(&cache, now);
        assert_eq!(b.gone.len(), 1, "the kept link left the review");
        assert_eq!(b.gone[0].url, "http://open");
    }

    #[test]
    fn duration_only_says_dead_when_the_evidence_does() {
        // The renderer must not upgrade repetition into a verdict — the bug that made the review
        // unusable was `unreachable` for 9 days rendering as "dead 9d".
        assert_eq!(age_phrase("gone", 9), "dead 9d");
        assert_eq!(age_phrase("nxdomain", 9), "domain gone 9d");
        for unverified in ["refused", "unreachable"] {
            let phrase = age_phrase(unverified, 9);
            assert!(phrase.contains("unverified"), "{phrase}");
            assert!(!phrase.contains("dead"), "{phrase}");
        }
        assert!(age_phrase("refused", 9).contains("refused at the edge for 9d"));
    }

    #[test]
    fn the_status_fragment_shows_progress_running_tally_idle_and_nothing_before_a_run() {
        let now = 3_000_000u64;
        // Running with a FRESH heartbeat → progress, thousands-grouped, with the `running` class.
        let running = status_fragment(
            &Meta {
                running: true,
                checked: 1_240,
                total: 5_373,
                heartbeat: now,
                finished_at: 0,
            },
            &HashMap::new(),
            now,
        );
        assert!(
            running.contains("checking links… 1,240 / 5,373"),
            "{running}"
        );
        assert!(running.contains("cms-linkcheck running"), "{running}");
        // Running but the heartbeat is STALE (killed pass, flag never cleared) → NOT shown as
        // running; with no cache it falls through to empty.
        let stale = status_fragment(
            &Meta {
                running: true,
                checked: 1_240,
                total: 5_373,
                heartbeat: now - STALE_META_SECS - 1,
                finished_at: 0,
            },
            &HashMap::new(),
            now,
        );
        assert!(
            stale.is_empty(),
            "stale running should not show progress: {stale}"
        );
        // Idle with a cache → the tally + "ago" (all entries checked in the same run, 2h ago).
        let mut cache = HashMap::new();
        let checked = |status: &str| {
            let mut s = st(status, now - 7_200, 1);
            s.checked_at = now - 7_200; // 2h ago
            s
        };
        cache.insert("g".into(), checked("gone"));
        cache.insert("u".into(), checked("unreachable"));
        cache.insert("r".into(), checked("refused"));
        // Two numbers, split on the evidence line: one confirmed dead, two that merely failed to
        // answer us. Summing them into a single "broken" count is what overstated the review.
        let idle = status_fragment(&Meta::default(), &cache, now);
        assert!(idle.contains("1 dead"), "{idle}");
        assert!(idle.contains("2 unverified"), "{idle}");
        assert!(idle.contains("2h ago"), "{idle}");
        // Never run → empty (the CSS hides an empty indicator).
        assert!(status_fragment(&Meta::default(), &HashMap::new(), now).is_empty());
    }

    #[test]
    fn durably_unreachable_needs_sustained_failure_never_gone_or_ok() {
        let now = 30 * 86_400u64;
        // 3 runs over ≥7 days → eligible.
        assert!(durably_unreachable(
            &st("unreachable", now - 7 * 86_400, 3),
            now
        ));
        // Enough runs but not enough elapsed time → not yet.
        assert!(!durably_unreachable(
            &st("unreachable", now - 3 * 86_400, 5),
            now
        ));
        // Old enough but too few runs → not yet.
        assert!(!durably_unreachable(
            &st("unreachable", now - 30 * 86_400, 2),
            now
        ));
        // gone / ok are never in the unreachable set.
        assert!(!durably_unreachable(&st("gone", now - 30 * 86_400, 9), now));
        assert!(!durably_unreachable(&st("ok", 0, 0), now));
        // …and gone is removable while a fresh unreachable is not (single-check).
        assert!(RemovalSet::Gone
            .candidates(&HashMap::from([("http://x".into(), st("gone", 0, 1))]), now)
            .contains("http://x"));
    }

    #[test]
    fn review_xml_emits_sections_per_set_escaped_or_an_empty_marker() {
        let now = 3_000_000u64;
        let mut g = st_at("https://x/?a=1&b=2", "gone", now - 172_800, 1); // 2 days
        g.title = "A \"quoted\" <title>".into();
        g.reason = "HTTP 404/410 (gone)".into();
        let cache = cache_of(vec![
            g,
            st_at("http://nx", "nxdomain", now - 172_800, 2),
            st_at("http://durable", "unreachable", now - 10 * 86_400, 4),
            st_at("http://observing", "unreachable", now - 86_400, 1),
            st_at("http://refused", "refused", now - 9 * 86_400, 9),
        ]);
        let xml = review_xml(&buckets(&cache, now), now);
        // Three removal sections, each with its OWN purge action — the dead-domain set is no
        // longer folded in behind the 404 button.
        assert!(xml.contains("action=\"urn:cms:purge-domains\""), "{xml}");
        assert!(xml.contains("action=\"urn:cms:purge\""), "{xml}");
        assert!(
            xml.contains("action=\"urn:cms:purge-unreachable\""),
            "{xml}"
        );
        // The refused class renders as a `flagged` block: same cards, NO bulk action anywhere in it.
        assert!(xml.contains("<flagged"), "{xml}");
        let flagged = xml.split("<flagged").nth(1).unwrap();
        let flagged = flagged.split("</flagged>").next().unwrap();
        assert!(
            !flagged.contains("action="),
            "the refused block must offer no purge: {flagged}"
        );
        assert!(flagged.contains("refused at the edge for 9d"), "{flagged}");
        // The observing count rides in a note; each card carries its pre-phrased age + encoded URL.
        assert!(xml.contains("<note>"), "{xml}");
        assert!(xml.contains("1 more unreachable"), "{xml}");
        assert!(xml.contains("status=\"gone\""), "{xml}");
        assert!(xml.contains("age=\"dead 2d\""), "{xml}");
        assert!(
            xml.contains("enc=\"https%3A%2F%2Fx%2F%3Fa%3D1%26b%3D2\""),
            "{xml}"
        );
        // Attribute values are XML-escaped.
        assert!(xml.contains("a=1&amp;b=2"), "{xml}");
        assert!(xml.contains("&quot;quoted&quot; &lt;title&gt;"), "{xml}");
        // No removal candidates at all → the empty marker (and no note when nothing observing) —
        // but a refused-only cache still renders its flagged block beside the empty marker, since
        // "nothing to remove" is not "nothing to look at".
        let empty = review_xml(&buckets(&HashMap::new(), now), now);
        assert!(empty.contains("<empty/>"), "{empty}");
        assert!(!empty.contains("<note>"), "{empty}");
        let only_refused = cache_of(vec![st_at("http://r", "refused", now - 86_400, 1)]);
        let xml = review_xml(&buckets(&only_refused, now), now);
        assert!(
            xml.contains("<empty/>") && xml.contains("<flagged"),
            "{xml}"
        );
    }

    /// Ledger #882: the URLs a removal names come from the graph, so they are ikigai-cms's
    /// `dc:identifier` — org's link escapes removed, a wrapped URL joined. `strike` must find a
    /// heading by THAT URL, and must agree with ikigai-cms about which headings are bookmarks:
    /// an indented link heading is one, a heading of prose ABOUT a link is not.
    #[test]
    fn strike_matches_the_url_the_graph_serves() {
        let content = [
            "* Bookmarks",
            r"** [[https://x.example/a\[1\]][Escaped]]",
            "   :TAGS: escaped",
            "** TODO [[https://todo.example][Todo]]",
            "   ** [[https://indented.example][Indented]]",
            "** [[https://wrap.example/very-long-",
            "   path][Wrapped]]",
            "** Notes on [[https://prose.example][a link]]",
            "   prose body",
            "** [[https://keep.example][Keep]]",
            "",
        ]
        .join("\n");
        // What the graph serves for this file is the contract: every URL below but the prose
        // heading's is a dc:identifier there.
        let ttl = ikigai_cms::bookmarks_to_turtle(&content);
        for url in [
            "https://x.example/a[1]",
            "https://todo.example",
            "https://indented.example",
            "https://wrap.example/very-long-path",
        ] {
            assert!(ttl.contains(&format!("\"{url}\"")), "{url} in {ttl}");
        }
        assert!(!ttl.contains("prose.example"), "{ttl}");

        let removable: HashSet<&str> = [
            "https://x.example/a[1]",
            "https://todo.example",
            "https://indented.example",
            "https://wrap.example/very-long-path",
            "https://prose.example",
        ]
        .into_iter()
        .collect();
        let (out, removed) = strike(&content, &removable);
        assert_eq!(removed, 4, "{out}");
        assert_eq!(
            out,
            [
                "* Bookmarks",
                "** Notes on [[https://prose.example][a link]]",
                "   prose body",
                "** [[https://keep.example][Keep]]",
                "",
            ]
            .join("\n"),
            "the four bookmarks and their bodies are struck; prose about a link is not a bookmark"
        );
    }

    #[test]
    fn strike_removes_matching_entries_and_their_drawers_keeping_the_rest() {
        let content = "* Bookmarks\n\
            ** [[https://dead.example][Dead]]\n   :PROPERTIES:\n   :ID: 1\n   :END:\n\
            ** [[https://live.example][Live]]\n   :PROPERTIES:\n   :ID: 2\n   :END:\n\
            ** [[https://gone.example]]\n";
        let mut removable = HashSet::new();
        removable.insert("https://dead.example");
        removable.insert("https://gone.example");
        let (out, removed) = strike(content, &removable);
        assert_eq!(removed, 2);
        assert!(!out.contains("dead.example"), "{out}");
        assert!(!out.contains("gone.example"), "{out}");
        assert!(
            !out.contains(":ID: 1"),
            "struck entry's drawer is gone: {out}"
        );
        assert!(out.contains("live.example"), "kept: {out}");
        assert!(out.contains(":ID: 2"), "kept entry's drawer stays: {out}");
        assert!(out.contains("* Bookmarks"), "parent heading stays: {out}");
    }

    #[test]
    fn llm_registry_loads_the_file_fails_loud_and_defaults_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        // Absent → the compiled default (ollama, small model).
        let reg = llm_registry_at(&dir.path().join("llm.json")).expect("default");
        assert_eq!(reg.default, "ollama");
        // Present + valid → the file's providers.
        let good = dir.path().join("good.json");
        std::fs::write(
            &good,
            r#"{ "default": "mlx", "providers": {
                 "mlx": { "base_url": "http://localhost:8080/v1", "model": "llama-70b" },
                 "ollama": { "base_url": "http://localhost:11434/v1", "model": "llama3.2:3b" } } }"#,
        )
        .unwrap();
        let reg = llm_registry_at(&good).expect("parses");
        assert_eq!(reg.default, "mlx");
        assert_eq!(reg.providers.len(), 2);
        // Present + malformed → fail loud, naming the file.
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{ nope").unwrap();
        let err = llm_registry_at(&bad).unwrap_err();
        assert!(err.contains("bad.json"), "names the file: {err}");
    }

    #[test]
    fn llm_provider_explicit_must_exist_unset_takes_the_default() {
        let reg = default_llm_registry();
        assert_eq!(resolve_llm_provider(&reg, None).expect("default"), "ollama");
        assert_eq!(
            resolve_llm_provider(&reg, Some("ollama")).expect("named"),
            "ollama"
        );
        let err = resolve_llm_provider(&reg, Some("mlx")).unwrap_err();
        assert!(err.contains("mlx") && err.contains("ollama"), "{err}");
    }
}
